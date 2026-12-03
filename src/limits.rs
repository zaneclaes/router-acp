//! Failure classification for downstream errors: token/usage limits (with
//! reset-time extraction) vs outages vs everything else.
//!
//! Adapters phrase limits differently — Claude Code emits
//! `"Claude AI usage limit reached|1752526800"` (epoch seconds), Codex emits
//! `"Try again in 2 hours 30 minutes"`, HTTP-ish layers use
//! `retry-after: 120` or `resets_at` fields — so parsing is pattern-based
//! and every pattern is unit-tested. When a limit is hit but no reset time
//! can be parsed, callers fall back to `headroom.cordon_default_secs`.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_client_protocol::schema::v1::Error as AcpError;
use regex::Regex;

/// What kind of failure a downstream error represents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureClass {
    /// Token/usage/rate limit. `retry_after` is parsed from the error when
    /// the model reported its reset time. `spend_scoped` marks the limits that
    /// cap the seat's *money* (monthly spend / credit balance) rather than one
    /// agent's plan window: only the model whose plan budget was already spent
    /// needs that money, so the caller cordons that candidate instead of the
    /// whole agent.
    RateLimited {
        retry_after: Option<Duration>,
        spend_scoped: bool,
    },
    /// The downstream is unreachable: process died, connection closed,
    /// request timed out, provider overloaded.
    Outage,
    /// The turn does not fit the pinned model's context window — the prompt, or
    /// a resumed session's accumulated transcript, overflowed it and the
    /// adapter's own compaction did not rescue it. The model itself is healthy,
    /// so the caller fails over (fresh session, roomier window) and cordons
    /// nothing.
    ContextOverflow,
    /// The provider has no room for this one model right now (Codex: "Selected
    /// model is at capacity. Please try a different model."). The account and
    /// its other models are healthy, so the caller cordons only this candidate
    /// and fails over to a comparable model.
    ModelAtCapacity,
    /// Anything else (bad params, refusals, ...): surface to the caller.
    Other,
}

pub(crate) fn error_text(err: &AcpError) -> String {
    format!("{} {}", err.message, err.data.clone().unwrap_or_default())
}

/// Classify a downstream error.
pub fn classify_failure(err: &AcpError) -> FailureClass {
    let text = error_text(err).to_lowercase();
    // Checked before the limit patterns: some overflow phrasings carry the word
    // "limit" ("input length and `max_tokens` exceed context limit"), and a
    // window that is too small is never fixed by waiting for a reset.
    if is_context_overflow_text(&text) {
        return FailureClass::ContextOverflow;
    }
    if is_model_capacity_text(&text) {
        return FailureClass::ModelAtCapacity;
    }
    if is_rate_limit_text(&text) {
        return FailureClass::RateLimited {
            retry_after: parse_reset_delay_at(&text, SystemTime::now()),
            spend_scoped: is_spend_limit_text(&text),
        };
    }
    if is_outage_text(&text) {
        return FailureClass::Outage;
    }
    FailureClass::Other
}

/// One model is out of serving capacity. Narrower than `is_outage_text`'s
/// "overloaded": this names the model, and the provider asks for another one.
pub fn is_model_capacity_text(lower: &str) -> bool {
    lower.contains("model is at capacity")
}

/// Codex ends the turn normally with this notice as the whole reply instead
/// of an ACP error. Only an exact whole-reply match counts, so a model quoting
/// the phrase never trips it.
pub fn response_is_model_capacity(text: &str) -> bool {
    text.trim()
        .trim_end_matches('.')
        .eq_ignore_ascii_case("Selected model is at capacity. Please try a different model")
}

/// Antigravity reports a hard account quota as an assistant chunk while its
/// prompt keeps retrying. Match only the complete native warning, never a
/// substring in an answer discussing quotas or quoting a diagnostic.
pub fn response_is_quota_notice(text: &str) -> bool {
    static NOTICE: OnceLock<Regex> = OnceLock::new();
    NOTICE
        .get_or_init(|| {
            Regex::new(
                r"^⚠\s*Individual quota reached\. Please upgrade your subscription to increase your limits\. Resets in (?:\d+h)?(?:\d+m)?\d+s\.$",
            )
            .unwrap()
        })
        .is_match(text.trim())
}

/// A native Codex transport failure can arrive as ordinary assistant text,
/// even after useful text and tools. Require the matching HTTP failure from
/// this exact turn, so quoting an old error in a successful answer cannot
/// initiate recovery. Return the start of the terminal error paragraph.
pub fn response_transport_outage(text: &str, status: Option<u16>) -> Option<usize> {
    let status = status.filter(|status| (500..600).contains(status))?;
    let prefix = format!("unexpected status {status} ");
    let start = text.rfind(&prefix)?;
    if start != 0 && !text[..start].ends_with("\n\n") {
        return None;
    }
    let error = text[start..].trim();
    (error.contains(": upstream connect error or disconnect/reset before headers.")
        && !error.contains('\n')
        && error.contains("url: ")
        && error.contains("cf-ray: "))
    .then_some(start)
}

#[cfg(test)]
mod transport_reply_tests {
    use super::response_transport_outage;

    const ERROR: &str = "unexpected status 503 Service Unavailable: upstream connect error or disconnect/reset before headers. reset reason: remote connection failure, url: http://127.0.0.1:1234/responses, cf-ray: synthetic-IAD";

    #[test]
    fn terminal_transport_error_requires_matching_turn_failure() {
        assert_eq!(response_transport_outage(ERROR, Some(503)), Some(0));
        let partial = format!("Published the completed artifact.\n\n{ERROR}\n\n");
        assert_eq!(response_transport_outage(&partial, Some(503)), Some(35));
        for status in [None, Some(200), Some(400), Some(502)] {
            assert_eq!(response_transport_outage(ERROR, status), None);
        }
        for quoted in [
            format!("The log says {ERROR}"),
            format!("```\n{ERROR}\n```"),
            format!("{ERROR}\nThe retry succeeded."),
        ] {
            assert_eq!(response_transport_outage(&quoted, Some(503)), None);
        }
    }
}

pub fn is_rate_limit_text(lower: &str) -> bool {
    lower.contains("rate limit")
        || lower.contains("rate-limit")
        || lower.contains("ratelimit")
        || lower.contains("usage limit")
        || lower.contains("quota")
        || lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("limit reached")
        || lower.contains("out of credits")
        || lower.contains("credits_exhausted")
        // Grok: `API error (status 402 Payment Required): Grok Build usage
        // balance exhausted`. The balance is the whole seat's, so it cordons
        // the agent rather than one model.
        || lower.contains("payment required")
        || lower.contains("balance exhausted")
        || lower.contains("usagelimitexceeded")
        // Claude: `You've hit your session limit · resets 7:40pm (UTC):
        // {"errorKind":"rate_limit"}`. Neither half matched the phrases above,
        // so the turn failed with no failover and no cordon.
        || lower.contains("session limit")
        || lower.contains("rate_limit")
        || is_spend_limit_text(lower)
}

/// A spend/credit cap on the seat's money, e.g. "You've hit your monthly spend
/// limit". These read as plain refusals to a substring matcher tuned for
/// "rate limit"/"quota" phrasing, so before this they classified as `Other` and
/// no failover happened at all.
pub fn is_spend_limit_text(lower: &str) -> bool {
    lower.contains("spend limit")
        || lower.contains("spend cap")
        || lower.contains("spending limit")
        || lower.contains("monthly limit")
        || lower.contains("credit limit")
        || lower.contains("credit balance")
}

/// The turn exceeded the model's context window. Claude Code surfaces this as
/// `Prompt is too long`, often preceded by `Compacting failed: too_few_groups`
/// when its auto-compaction could not shrink the transcript; OpenAI-shaped
/// layers use `context_length_exceeded`. Before this these read as plain
/// refusals and classified as `Other`, so no failover happened and the turn
/// dead-ended — which is the worst possible answer, since a fresh session on a
/// roomier window recovers it.
pub fn is_context_overflow_text(lower: &str) -> bool {
    lower.contains("prompt is too long")
        || lower.contains("input is too long")
        || lower.contains("conversation is too long")
        || lower.contains("context length")
        || lower.contains("context_length_exceeded")
        || lower.contains("context window")
        || lower.contains("exceed context limit")
        || lower.contains("compacting failed")
        || lower.contains("too_few_groups")
        || lower.contains("input exceeds the maximum length")
}

/// A failure of the local adapter process or its pipe, not of the provider.
/// It says nothing about the model on other accounts, so it never cordons the
/// model fleet-wide.
pub fn is_local_adapter_failure(lower: &str) -> bool {
    lower.contains("process exited")
        || lower.contains("connection closed")
        || lower.contains("never received")
        || lower.contains("peer disconnected")
        || lower.contains("broken pipe")
        // The router's own `session/new` deadline on one account's adapter
        // (session.rs) is that process being busy, not the provider: Chordzy
        // 2026-11-19 cordoned Opus on every account from these while Sonnet on
        // the same adapter kept routing.
        || (lower.contains("session/new on ") && lower.contains("timed out"))
}

/// The start of a Codex transport failure printed as reply text (see
/// [`response_transport_outage`]). The router holds such a chunk back from
/// the model's prose until the turn shows whether it ended the turn.
pub fn is_transport_error_start(text: &str) -> bool {
    text.trim_start().starts_with("unexpected status 5")
}

pub fn is_outage_text(lower: &str) -> bool {
    lower.contains("process exited")
        || lower.contains("connection closed")
        || lower.contains("connection failed")
        || lower.contains("never received")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("overloaded")
        || lower.contains("unavailable")
        || lower.contains("peer disconnected")
        || lower.contains("broken pipe")
        || lower.contains("econnreset")
        || lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("529")
        || lower.contains("internal server error")
        || lower.contains("service is temporarily")
        // An adapter the provider refuses to serve until it is upgraded
        // (grok: "API error (status 426 Upgrade Required): Your Grok CLI
        // version … is outdated"). Every turn fails the same way, so it must
        // fail over rather than dead-end.
        || lower.contains("upgrade required")
        || lower.contains("status 426")
        || is_provider_terms_gate_text(lower)
}

/// A refusal that stays until someone acts: an adapter too old for its
/// provider, or terms an account has to accept. Waiting never clears it.
pub fn needs_a_person(lower: &str) -> bool {
    lower.contains("upgrade required")
        || lower.contains("status 426")
        || is_provider_terms_gate_text(lower)
}

/// Claude can accept OAuth credentials while refusing every model until the
/// account accepts updated legal terms. This gate affects the whole account.
pub fn is_provider_terms_gate_text(lower: &str) -> bool {
    (lower.contains("consumer terms")
        && lower.contains("privacy policy")
        && lower.contains("accept"))
        || lower.contains("accept them in claude.ai")
}

struct ResetPatterns {
    epoch_marked: Regex,
    epoch_pipe: Regex,
    retry_after_secs: Regex,
    duration_phrase: Regex,
    iso: Regex,
    utc_clock: Regex,
}

fn patterns() -> &'static ResetPatterns {
    static PATTERNS: OnceLock<ResetPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| ResetPatterns {
        // "resets at 1752526800", "reset_at: 1752526800", "try again at 1752526800"
        epoch_marked: Regex::new(
            r#"(?:resets?[ _]at|reset_at|try again at|available at)["':=\s]+(\d{10,13})"#,
        )
        .unwrap(),
        // Claude Code: "usage limit reached|1752526800"
        epoch_pipe: Regex::new(r"limit reached\s*\|\s*(\d{10,13})").unwrap(),
        // "retry-after: 120", "retry_after_seconds=120", "resets_in_seconds: 90"
        retry_after_secs: Regex::new(
            r#"(?:retry[-_ ]?after|resets?_?in)(?:[-_ ]?seconds?)?["':=\s]+(\d{1,7})(?:\s|$|[,."'}])"#,
        )
        .unwrap(),
        // "try again in 2 hours 30 minutes", "resets in 2h 5m", "in 45 seconds"
        duration_phrase: Regex::new(
            r"(?:in|after)\s+(?:about\s+|~\s*)?(?:(\d+)\s*(?:days?|d)\s*)?(?:(\d+)\s*(?:hours?|hrs?|h)\s*)?(?:(\d+)\s*(?:minutes?|mins?|m)\s*)?(?:(\d+)\s*(?:seconds?|secs?|s))?\b",
        )
        .unwrap(),
        // "resets at 2026-07-10T02:30:00Z"
        iso: Regex::new(
            r"(\d{4})-(\d{2})-(\d{2})[tT](\d{2}):(\d{2})(?::(\d{2}))?(?:\.\d+)?(z|Z|[+-]\d{2}:?\d{2})?",
        )
        .unwrap(),
        // Claude: "resets 7:40pm (UTC)", "resets 7pm (UTC)". The time must
        // follow "resets" directly: "resets Oct 17, 7pm (UTC)" names a day,
        // and the next 7pm would be the wrong reset.
        utc_clock: Regex::new(r"resets?\s+(?:at\s+)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)\s*\(utc\)")
            .unwrap(),
    })
}

/// Parse a reset delay out of rate-limit error text, relative to `now`.
pub fn parse_reset_delay_at(lower: &str, now: SystemTime) -> Option<Duration> {
    let p = patterns();
    let now_epoch = now.duration_since(UNIX_EPOCH).ok()?.as_secs();

    let from_epoch = |raw: &str| -> Option<Duration> {
        let mut value: u64 = raw.parse().ok()?;
        if raw.len() == 13 {
            value /= 1000; // milliseconds
        }
        // Reset time already in the past (or nonsense): minimal cordon so we
        // retry soon instead of forever.
        Some(Duration::from_secs(value.saturating_sub(now_epoch).max(30)))
    };

    if let Some(cap) = p.epoch_pipe.captures(lower) {
        return from_epoch(&cap[1]);
    }
    if let Some(cap) = p.epoch_marked.captures(lower) {
        return from_epoch(&cap[1]);
    }
    if let Some(cap) = p.retry_after_secs.captures(lower) {
        let secs: u64 = cap[1].parse().ok()?;
        return Some(Duration::from_secs(secs.max(30)));
    }
    // Duration phrase: require at least one component matched.
    for cap in p.duration_phrase.captures_iter(lower) {
        let days: u64 = cap
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let hours: u64 = cap
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let mins: u64 = cap
            .get(3)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let secs: u64 = cap
            .get(4)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let total = days * 86_400 + hours * 3_600 + mins * 60 + secs;
        if total > 0 {
            return Some(Duration::from_secs(total.max(30)));
        }
    }
    if let Some(cap) = p.iso.captures(lower)
        && let Some(epoch) = iso_to_epoch(&cap)
    {
        return Some(Duration::from_secs(epoch.saturating_sub(now_epoch).max(30)));
    }
    if let Some(cap) = p.utc_clock.captures(lower) {
        let hour: u64 = cap[1].parse().ok()?;
        let minute: u64 = cap.get(2).map_or(Some(0), |m| m.as_str().parse().ok())?;
        if !(1..=12).contains(&hour) || minute > 59 {
            return None;
        }
        let hour = hour % 12 + if &cap[3] == "pm" { 12 } else { 0 };
        // The next time the UTC clock reads that time: later today, else tomorrow.
        let target = hour * 3_600 + minute * 60;
        let wait = (target + 86_400 - now_epoch % 86_400) % 86_400;
        return Some(Duration::from_secs(wait.max(30)));
    }
    None
}

/// Convert a matched ISO-8601 timestamp to epoch seconds (UTC). Offsets are
/// honored; a missing zone designator is treated as UTC.
pub(crate) fn parse_reset_timestamp(text: &str) -> Option<SystemTime> {
    let lower = text.to_lowercase();
    let captures = patterns().iso.captures(&lower)?;
    Some(UNIX_EPOCH + Duration::from_secs(iso_to_epoch(&captures)?))
}

fn iso_to_epoch(cap: &regex::Captures<'_>) -> Option<u64> {
    let year: i64 = cap[1].parse().ok()?;
    let month: i64 = cap[2].parse().ok()?;
    let day: i64 = cap[3].parse().ok()?;
    let hour: i64 = cap[4].parse().ok()?;
    let minute: i64 = cap[5].parse().ok()?;
    let second: i64 = cap
        .get(6)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);

    // Howard Hinnant's days_from_civil.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    let mut epoch = days * 86_400 + hour * 3_600 + minute * 60 + second;
    if let Some(zone) = cap.get(7) {
        let z = zone.as_str();
        if z != "z" && z != "Z" {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let digits: String = z.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() == 4 {
                let oh: i64 = digits[0..2].parse().ok()?;
                let om: i64 = digits[2..4].parse().ok()?;
                epoch -= sign * (oh * 3_600 + om * 60);
            }
        }
    }
    u64::try_from(epoch).ok()
}

/// Human-friendly relative duration: `~2h05m`, `~3m`, `~45s`.
pub fn humanize(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 86_400 {
        format!("~{}d{:02}h", secs / 86_400, (secs % 86_400) / 3_600)
    } else if secs >= 3_600 {
        format!("~{}h{:02}m", secs / 3_600, (secs % 3_600) / 60)
    } else if secs >= 60 {
        format!("~{}m", secs / 60)
    } else {
        format!("~{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(now_epoch: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(now_epoch)
    }

    #[test]
    fn native_quota_warning_is_exact_and_keeps_its_reset() {
        let notice = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 113h42m44s.";
        assert!(response_is_quota_notice(&format!("\n{notice}\n\n")));
        assert_eq!(
            classify_failure(&AcpError::internal_error().data(notice)),
            FailureClass::RateLimited {
                retry_after: Some(Duration::from_secs(409_364)),
                spend_scoped: false,
            }
        );
        for ordinary in [
            format!("The provider reported: {notice}"),
            format!("```\n{notice}\n```"),
            format!("> {notice}"),
            format!("{notice}\nThe retry succeeded."),
            "Quota retries now recover successfully.".into(),
        ] {
            assert!(!response_is_quota_notice(&ordinary));
        }
    }

    #[test]
    fn a_session_new_timeout_on_one_adapter_is_local_not_a_provider_outage() {
        let msg = "internal error: \"session/new on claude@2a62/claude-opus-5-5 timed out\"";
        assert!(is_local_adapter_failure(msg));
        assert!(
            is_outage_text(msg),
            "it still counts toward this account's quarantine"
        );
        // A provider timeout reported by the model is not the router's deadline.
        assert!(!is_local_adapter_failure(
            "upstream request timed out (503)"
        ));
    }

    fn parse(text: &str, now_epoch: u64) -> Option<u64> {
        parse_reset_delay_at(&text.to_lowercase(), at(now_epoch)).map(|d| d.as_secs())
    }

    #[test]
    fn claude_code_pipe_epoch_format() {
        // "Claude AI usage limit reached|<epoch>"
        assert_eq!(
            parse("Claude AI usage limit reached|1752530400", 1_752_526_800),
            Some(3600)
        );
    }

    #[test]
    fn epoch_with_marker_and_milliseconds() {
        assert_eq!(parse("resets at 1752530400", 1_752_526_800), Some(3600));
        assert_eq!(
            parse("reset_at: 1752530400000", 1_752_526_800),
            Some(3600),
            "millisecond epochs are normalized"
        );
        assert_eq!(parse("try again at 1752530400", 1_752_526_800), Some(3600));
    }

    #[test]
    fn retry_after_seconds() {
        assert_eq!(parse("HTTP 429, retry-after: 120", 0), Some(120));
        assert_eq!(parse("retry_after_seconds=90 ", 0), Some(90));
        assert_eq!(parse("resets_in_seconds: 45,", 0), Some(45));
    }

    #[test]
    fn natural_language_durations() {
        assert_eq!(
            parse(
                "You've hit your usage limit. Try again in 2 hours 30 minutes.",
                0
            ),
            Some(9000)
        );
        assert_eq!(parse("rate limited, resets in 2h 5m", 0), Some(7500));
        assert_eq!(parse("try again in 45 seconds", 0), Some(45));
        assert_eq!(parse("try again in 3 minutes", 0), Some(180));
        assert_eq!(parse("try again in 1 day 2 hours", 0), Some(93_600));
    }

    #[test]
    fn iso_timestamps() {
        // 2026-07-10T02:30:00Z == epoch 1783650600
        let now = 1_783_650_600 - 600;
        assert_eq!(parse("resets at 2026-07-10T02:30:00Z", now), Some(600));
        // With a +02:00 offset the same wall time is two hours earlier in UTC.
        assert_eq!(
            parse("resets at 2026-07-10T02:30:00+02:00", now - 7200),
            Some(600)
        );
    }

    #[test]
    fn utc_clock_times() {
        // 2026-10-15T17:06:38Z; the reset is 19:40 UTC the same day.
        let now = 1_792_083_998;
        let text = "You've hit your session limit · resets 7:40pm (UTC)";
        assert_eq!(parse(text, now), Some(2 * 3_600 + 33 * 60 + 22));
        // A clock time already past today means tomorrow.
        assert_eq!(parse("resets 5pm (UTC)", now), Some(86_400 - 6 * 60 - 38));
        assert_eq!(
            parse("resets 12am (UTC)", now),
            Some(6 * 3_600 + 53 * 60 + 22)
        );
        // A reset that names a day is not tomorrow's clock time.
        assert_eq!(parse("resets Oct 17, 7pm (UTC)", now), None);
        // Only UTC is unambiguous.
        assert_eq!(parse("resets 7:40pm (America/Denver)", now), None);
    }

    #[test]
    fn past_reset_times_clamp_to_minimum() {
        assert_eq!(
            parse("usage limit reached|1752526800", 1_752_530_000),
            Some(30)
        );
    }

    #[test]
    fn no_time_information_is_none() {
        assert_eq!(parse("rate limit exceeded, please slow down", 0), None);
    }

    #[test]
    fn classification() {
        let limit = AcpError::internal_error().data("Claude AI usage limit reached|1752530400");
        assert!(matches!(
            classify_failure(&limit),
            FailureClass::RateLimited {
                retry_after: Some(_),
                spend_scoped: false
            }
        ));

        let outage = AcpError::internal_error().data("downstream process exited with signal 9");
        assert_eq!(classify_failure(&outage), FailureClass::Outage);

        let other = AcpError::invalid_params().data("unknown config id");
        assert_eq!(classify_failure(&other), FailureClass::Other);
    }

    #[test]
    fn claude_session_limit_is_a_rate_limit() {
        // The exact error Claude returned when an account hit its session
        // limit. Before this matched, the turn failed with no failover.
        let err = AcpError::internal_error().data(
            "You've hit your session limit · resets 7:40pm (UTC): {\"errorKind\":\"rate_limit\"}",
        );
        assert!(matches!(
            classify_failure(&err),
            FailureClass::RateLimited {
                retry_after: Some(_),
                spend_scoped: false
            }
        ));
    }

    #[test]
    fn context_overflow_is_recognized_and_not_a_plain_refusal() {
        // The exact dead-end from a resumed session: Claude Code's own
        // compaction fails first, then the prompt itself is rejected as too
        // long. Before `ContextOverflow` existed both fell through to `Other`,
        // which suppresses failover — the session just errors out.
        let compacting = AcpError::internal_error().data("Compacting failed: too_few_groups");
        assert_eq!(classify_failure(&compacting), FailureClass::ContextOverflow);

        let too_long = AcpError::internal_error().data("Prompt is too long");
        assert_eq!(classify_failure(&too_long), FailureClass::ContextOverflow);

        let character_limit = AcpError::internal_error().data(serde_json::json!({
            "details": "Input exceeds the maximum length of 1048576 characters."
        }));
        assert_eq!(
            classify_failure(&character_limit),
            FailureClass::ContextOverflow
        );

        let openai_shaped = AcpError::invalid_params()
            .data("This model's maximum context length is exceeded: context_length_exceeded");
        assert_eq!(
            classify_failure(&openai_shaped),
            FailureClass::ContextOverflow
        );
    }

    #[test]
    fn context_overflow_is_checked_before_generic_limit_wording() {
        // Some overflow phrasings contain the word "limit" — must not be
        // misclassified as a waitable rate limit (waiting never shrinks a
        // transcript).
        let err = AcpError::internal_error()
            .data("input length and `max_tokens` exceed context limit: 200000");
        assert_eq!(classify_failure(&err), FailureClass::ContextOverflow);
    }

    #[test]
    fn monthly_spend_limit_is_a_rate_limit_and_scoped_to_spend() {
        // The live error text. Before spend phrasing was recognized this fell
        // through to `Other`, which suppresses failover entirely.
        let text = "You've hit your monthly spend limit".to_lowercase();
        assert!(is_rate_limit_text(&text));
        assert!(is_spend_limit_text(&text));

        let err = AcpError::internal_error().data("You've hit your monthly spend limit");
        assert_eq!(
            classify_failure(&err),
            FailureClass::RateLimited {
                retry_after: None,
                spend_scoped: true
            }
        );

        // A plan-window limit is still agent-scoped, not spend-scoped.
        assert!(!is_spend_limit_text(
            "claude ai usage limit reached|1752530400"
        ));
    }

    #[test]
    fn an_exhausted_grok_balance_cordons_the_seat() {
        // The live error. It classified as `Other`, so the router kept
        // routing to the exhausted seat and never failed over.
        let err = AcpError::internal_error().data(
            "{\n  \"message\": \"API error (status 402 Payment Required): Grok Build usage balance exhausted\",\n  \"http_status\": 402\n}",
        );
        assert_eq!(
            classify_failure(&err),
            FailureClass::RateLimited {
                retry_after: None,
                spend_scoped: false
            }
        );
    }

    #[test]
    fn codex_workspace_spend_cap_is_a_spend_scoped_rate_limit() {
        // The live codex-acp error. Neither "spend cap" nor the
        // `usageLimitExceeded` code matched before, so it classified as
        // `Other`: no cordon, no failover, and every turn re-hit the cap.
        let err = AcpError::internal_error().data(
            r#"{"message":"You hit your spend cap set by the owner of your workspace. Ask an owner to increase your spend cap to continue.","codexErrorInfo":"usageLimitExceeded"}"#,
        );
        assert_eq!(
            classify_failure(&err),
            FailureClass::RateLimited {
                retry_after: None,
                spend_scoped: true
            }
        );

        // The bare code is a plan-window limit: agent-scoped.
        let bare = AcpError::internal_error().data(r#"{"codexErrorInfo":"usageLimitExceeded"}"#);
        assert_eq!(
            classify_failure(&bare),
            FailureClass::RateLimited {
                retry_after: None,
                spend_scoped: false
            }
        );
    }

    #[test]
    fn outdated_adapter_426_is_an_outage() {
        let err = AcpError::internal_error().data(
            r#"{"message":"API error (status 426 Upgrade Required): Your Grok CLI version (0.2.106) is outdated. Please update to version 1.0.13 or later","http_status":426}"#,
        );
        assert_eq!(classify_failure(&err), FailureClass::Outage);
    }

    #[test]
    fn provider_terms_gate_is_an_outage() {
        let err = AcpError::internal_error().data(
            "API Error: 400 We've updated our Consumer Terms and Privacy Policy. You'll need to accept them in claude.ai to continue.",
        );
        assert_eq!(classify_failure(&err), FailureClass::Outage);
    }

    #[test]
    fn model_capacity_is_its_own_class() {
        let err = AcpError::internal_error()
            .data("Selected model is at capacity. Please try a different model.");
        assert_eq!(classify_failure(&err), FailureClass::ModelAtCapacity);
    }

    #[test]
    fn only_a_whole_capacity_reply_counts() {
        assert!(response_is_model_capacity(
            "Selected model is at capacity. Please try a different model.\n\n"
        ));
        assert!(!response_is_model_capacity(
            "Codex said \"Selected model is at capacity. Please try a different model.\""
        ));
        assert!(!response_is_model_capacity(""));
    }

    #[test]
    fn humanize_formats() {
        assert_eq!(humanize(Duration::from_secs(45)), "~45s");
        assert_eq!(humanize(Duration::from_secs(180)), "~3m");
        assert_eq!(humanize(Duration::from_secs(7500)), "~2h05m");
        assert_eq!(humanize(Duration::from_secs(90_000)), "~1d01h");
    }
}
