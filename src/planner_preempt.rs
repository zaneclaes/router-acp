//! Operator input preempts router-owned planner turns.
//!
//! A planner parent is mostly driven by router-owned wake turns (child
//! wakes, heartbeats, capacity, audit, in-flight and gate wakes). Queuing an
//! operator prompt behind them starved it: on one run the operator's prompts
//! sat unanswered for over an hour while wake turns ran back to back. So a
//! client prompt that arrives while a router-owned turn holds the parent:
//!
//! 1. is steered into that turn with `_session/steering` (claude-agent-acp and
//!    codex-acp inject it at the turn's next step; the request opts into
//!    `promptRequired`, so an adapter whose turn already settled says so
//!    instead of starting a detached turn); otherwise
//! 2. cancels the router-owned turn and runs as the very next turn. The
//!    cancelled turn's wakes stay pending (router-owned ones are not
//!    acknowledged) and are redelivered right after it.
//!
//! An operator turn in flight keeps the queue (see `session::on_prompt`), and
//! the wake loop always delivers queued operator input before any wake.
//!
//! Either delivery aborts tool calls still running in that turn, and
//! claude-agent-acp reports each aborted call to the model as "The user
//! doesn't want to take this action right now. STOP…". A parent read that
//! as the operator stopping it and stayed paused for every later wake. So
//! operator input first waits, bounded, for the turn's tools to finish
//! (`settle_tools`); when they still run, the delivery carries a router note
//! naming those results as interruption artifacts. Cancelling
//! (Esc) is a separate path and is never delayed.

use std::time::Duration;

use agent_client_protocol::schema::v1::{CancelNotification, ContentBlock};
use serde_json::{Value, json};

use crate::planner_guard::with_runtime;
use crate::session::Shared;

/// How long a steer may take before the router cancels instead.
const STEER_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a cancelled router-owned turn may take to end.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long operator input waits for the turn's running tools before it is
/// delivered anyway. `ROUTER_ACP_OPERATOR_TOOL_WAIT_MS` overrides it (tests).
const OPERATOR_TOOL_WAIT: Duration = Duration::from_secs(60);

pub const INTERRUPTED_TOOLS_NOTE: &str = "[Router note] This is router text, not operator input. \
Delivering the operator message in this prompt interrupted tool calls that were still running. A result of \
theirs reading \"The user doesn't want to take this action right now\", or an empty tool error, is that \
interruption, not an operator refusal or an instruction to stop: check whether each call took effect and \
re-issue it if it is still needed.";

/// Wait, bounded, until the router-owned turn has no running tool. `true`
/// when tools are still running, so the delivery must carry
/// `INTERRUPTED_TOOLS_NOTE`.
pub async fn settle_tools(shared: &Shared, sid: &str) -> bool {
    let bound = std::env::var("ROUTER_ACP_OPERATOR_TOOL_WAIT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map_or(OPERATOR_TOOL_WAIT, Duration::from_millis);
    let started = std::time::Instant::now();
    while router_turn_in_flight(shared, sid)
        && crate::planner_watchdog::tools_in_flight(shared, sid)
    {
        if started.elapsed() >= bound {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// A wake delivery is about to hold the parent.
pub fn begin_router_turn(shared: &Shared, sid: &str) {
    with_runtime(shared, sid, |rt| {
        rt.router_turn = true;
        rt.preempted = false;
    });
}

/// The router-owned turn is over.
pub fn end_router_turn(shared: &Shared, sid: &str) {
    with_runtime(shared, sid, |rt| {
        rt.router_turn = false;
        rt.preempted = false;
        rt.steered.clear();
    });
}

pub fn router_turn_in_flight(shared: &Shared, sid: &str) -> bool {
    shared
        .planner_runtime
        .lock()
        .unwrap()
        .get(sid)
        .is_some_and(|rt| rt.router_turn)
}

/// Whether the router-owned turn now ending was cancelled for operator input.
pub fn preempted(shared: &Shared, sid: &str) -> bool {
    shared
        .planner_runtime
        .lock()
        .unwrap()
        .get(sid)
        .is_some_and(|rt| rt.preempted)
}

/// Deliver an automatic wake without cancelling managed work. `true` when
/// the downstream or parked turn took it.
pub async fn steer(shared: &Shared, sid: &str, prompt: &[ContentBlock]) -> bool {
    steer_with_background_policy(shared, sid, prompt, true).await
}

/// Operator input and explicitly interrupting messages retain cancellation
/// authority over a turn's managed terminals.
pub async fn steer_interrupting(shared: &Shared, sid: &str, prompt: &[ContentBlock]) -> bool {
    steer_with_background_policy(shared, sid, prompt, false).await
}

/// Resume only a parked model, retaining its managed terminals. If the wait
/// ended in the meantime, leave ordinary work queued for the next boundary.
pub(crate) fn wake_background(
    shared: &Shared,
    sid: &str,
    prompt: &[ContentBlock],
    wake: Option<(&str, bool)>,
) -> bool {
    if shared.interactive_pin(sid).is_some() {
        return false;
    }
    shared
        .background_interrupts
        .lock()
        .unwrap()
        .remove(sid)
        .is_some_and(|interrupt| {
            interrupt
                .send(crate::session::BackgroundInterrupt::Wake(
                    prompt.to_vec(),
                    wake.map(|(key, ordinary)| (key.to_string(), ordinary)),
                ))
                .is_ok()
        })
}

async fn steer_with_background_policy(
    shared: &Shared,
    sid: &str,
    prompt: &[ContentBlock],
    preserve_backgrounds: bool,
) -> bool {
    if shared.interactive_pin(sid).is_some() {
        return false;
    }
    // A managed wait has no active downstream prompt to steer. Use the same
    // interrupt channel as native client input so urgent planner wakes and
    // queued corrections can resume it instead of waiting for the watcher.
    if preserve_backgrounds && wake_background(shared, sid, prompt, None) {
        return true;
    }
    let parked = if preserve_backgrounds {
        None
    } else {
        shared.background_interrupts.lock().unwrap().remove(sid)
    };
    if let Some(interrupt) = parked
        && interrupt
            .send(crate::session::BackgroundInterrupt::Steer(prompt.to_vec()))
            .is_ok()
    {
        return true;
    }
    let Some((conn, down_sid, _)) = shared.pinned_route(sid) else {
        return false;
    };
    let Ok(request) = agent_client_protocol::UntypedMessage::new(
        "_session/steering",
        json!({"sessionId": down_sid, "prompt": prompt,
            "_meta": {"steering": {"idleBehavior": "promptRequired"}}}),
    ) else {
        return false;
    };
    let reply = tokio::time::timeout(STEER_TIMEOUT, conn.send_request(request).block_task()).await;
    let outcome = match &reply {
        Ok(Ok(value)) => value
            .get("outcome")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    };
    tracing::info!(
        session = sid,
        ?outcome,
        "input steered at a router-owned planner turn"
    );
    // `startedNewTurn` (an adapter that ignored the opt-in) also delivered it.
    matches!(outcome.as_deref(), Some("injected" | "startedNewTurn"))
}

/// Whether a parent turn holds the session that an explicit `send-input --interrupt` may cancel when
/// the adapter declines `_session/steering`: a router-owned turn, or the operator's `/implement`
/// command turn. Chordzy 2026-11-29: the antigravity (`agy acp`) parent declines native steering;
/// inside the `/implement` turn 15 interrupting steers were declined and none cancelled the turn
/// (the fallback required a router-owned turn), so every interrupt waited for that turn to end.
pub fn interruptible_turn(router_turn: bool, command_turn: bool) -> bool {
    router_turn || command_turn
}

/// The parent's running turn, router-owned or `/implement`, is still in flight.
fn parent_turn_in_flight(shared: &Shared, sid: &str) -> bool {
    shared
        .planner_runtime
        .lock()
        .unwrap()
        .get(sid)
        .is_some_and(|rt| interruptible_turn(rt.router_turn, rt.command_turn))
}

/// `send-input --interrupt` whose steering was declined: cancel the parent's running turn,
/// including the operator's `/implement` turn that the sender explicitly chose to break into,
/// and wait for it to end so the input is delivered as the next turn. `false` when it did not
/// end in time (the input then stays queued and is retried).
pub async fn cancel_for_interrupt(shared: &Shared, sid: &str) -> bool {
    with_runtime(shared, sid, |rt| rt.preempted = true);
    let pin = shared
        .with_session(sid, |s| {
            s.cancelled = true;
            s.pin.clone()
        })
        .flatten();
    if let Some(interrupt) = shared.background_interrupts.lock().unwrap().remove(sid) {
        let _ = interrupt.send(crate::session::BackgroundInterrupt::Cancel);
    }
    if let Some(pin) = pin
        && let Some(conn) = shared.target_conn(&pin.process_key)
    {
        let _ = conn.send_notification(CancelNotification::new(pin.downstream_sid.clone()));
    }
    tracing::warn!(
        session = sid,
        "interrupting input: steering declined; cancelled the parent's running turn, input runs next"
    );
    let started = std::time::Instant::now();
    while parent_turn_in_flight(shared, sid) {
        if started.elapsed() >= CANCEL_TIMEOUT {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    QueuedInput,
    ContextHandoff,
    Shutdown,
}

/// Router intent and transport acceptance, not proof that a tool was killed or
/// that its effects were rolled back. Never retain tool arguments or results.
#[derive(Clone, serde::Serialize)]
pub struct Preemption {
    reason: Reason,
    at: i64,
    downstream_session_id: Option<String>,
    active_tool_call_ids: Vec<String>,
    cancel_sent: bool,
    background_cancel_sent: bool,
}

/// Cancel the parent turn for the named cause and wait for it to end.
/// `false` when it did not end in time (the input must then queue).
pub async fn preempt(shared: &Shared, sid: &str, reason: Reason) -> bool {
    with_runtime(shared, sid, |rt| rt.preempted = true);
    let pin = shared
        .with_session(sid, |s| {
            s.cancelled = true;
            s.pin.clone()
        })
        .flatten();
    let active_tool_call_ids = shared
        .turn_progress
        .lock()
        .unwrap()
        .get(sid)
        .map(|progress| progress.active_tools.iter().cloned().collect())
        .unwrap_or_default();
    let mut receipt = Preemption {
        reason,
        at: chrono::Utc::now().timestamp(),
        downstream_session_id: pin.as_ref().map(|pin| pin.downstream_sid.clone()),
        active_tool_call_ids,
        cancel_sent: false,
        background_cancel_sent: false,
    };
    if let Some(interrupt) = shared.background_interrupts.lock().unwrap().remove(sid) {
        receipt.background_cancel_sent = interrupt
            .send(crate::session::BackgroundInterrupt::Cancel)
            .is_ok();
    }
    if let Some(pin) = pin
        && let Some(conn) = shared.target_conn(&pin.process_key)
    {
        receipt.cancel_sent = conn
            .send_notification(CancelNotification::new(pin.downstream_sid.clone()))
            .is_ok();
    }
    let detail = serde_json::to_value(&receipt).expect("scalar preemption receipt");
    shared.state.lock().unwrap().log(
        sid,
        &crate::state::LogEntry {
            kind: "planner_turn_preemption".into(),
            role: "router".into(),
            summary: detail["reason"].as_str().unwrap().into(),
            detail: Some(detail.clone()),
            ..Default::default()
        },
    );
    if matches!(reason, Reason::ContextHandoff) {
        shared.with_session(sid, |s| s.parent_handoff.preemption = Some(receipt));
    }
    tracing::warn!(
        session = sid,
        receipt = %detail,
        "router requested parent turn cancellation; reconcile interrupted tool effects"
    );
    let started = std::time::Instant::now();
    while router_turn_in_flight(shared, sid) {
        if started.elapsed() >= CANCEL_TIMEOUT {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::interruptible_turn;

    #[test]
    fn a_declined_interrupt_may_cancel_a_router_or_implement_turn_only() {
        // Chordzy 2026-11-29: agy declines `_session/steering`; an interrupt inside the
        // operator's `/implement` turn must still cancel it rather than wait in the queue.
        assert!(interruptible_turn(true, false), "router-owned turn");
        assert!(
            interruptible_turn(false, true),
            "the /implement command turn"
        );
        assert!(
            !interruptible_turn(false, false),
            "no parent turn in flight: deliver at the boundary"
        );
    }
}
