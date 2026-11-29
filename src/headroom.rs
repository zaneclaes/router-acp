//! Per-agent sliding-window headroom estimation and candidate quarantine.
//!
//! Headroom is an estimate because ACP adapters do not expose subscription
//! seat meters: we count prompts forwarded, sessions opened, and rate-limit
//! failures over a sliding window, normalized against per-agent budgets.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant, SystemTime};

use crate::candidate::CandidateId;
use crate::config::HeadroomConfig;

/// A proactive per-candidate cordon derived from a provider usage API: the
/// candidate is unroutable until `resets_at`. Unlike the reactive per-agent
/// cordons (which use monotonic `Instant`), these carry an absolute wall-clock
/// reset (the provider reports it) so they self-lift correctly and can be
/// advertised to the client with a real timestamp.
#[derive(Debug, Clone)]
pub struct UsageCordon {
    pub reason: String,
    pub resets_at: SystemTime,
    /// The provider's reset timestamp, verbatim (RFC 3339), for advertising.
    pub resets_at_rfc3339: String,
    /// A reserve-capacity cordon: the seat crossed its configured reserve but
    /// still has plan or overage headroom. Both soft and hard cordons trigger
    /// hot failover, including active parent and delegate turns; `soft` labels
    /// the reason, not permission to spend the reserve. Every other cordon
    /// (true exhaustion, a member limit, a provider error) is hard.
    pub soft: bool,
}

/// Graded seat availability for one candidate — the input to dynamic
/// preference scaling. Unlike a [`UsageCordon`] (binary: unroutable), this
/// describes how much *free* plan budget the candidate's seat still has and
/// whether the seat has tipped into paid overage. Produced by the usage
/// poller and by client `availability_hint` extension notifications.
#[derive(Debug, Clone, PartialEq)]
pub struct SeatAvailability {
    /// Fraction of the seat's plan budget still free for this candidate, in
    /// [0, 1] (min across the plan windows that cover it). Drives the binary
    /// gates (`plan_exhausted`, cordons) and is the ranking fallback when no
    /// dollar figure is obtainable.
    pub plan_headroom: f64,
    /// Estimated real dollars left in the binding plan window (min across the
    /// windows that cover this candidate), derived from the router's own
    /// metered spend vs the window's reported percent. `None` when the
    /// estimate has too little signal — ranking falls back to the fraction.
    pub plan_remaining_dollars: Option<f64>,
    /// The plan cap is exhausted and overage/credits are absorbing usage:
    /// still routable, but every turn now spends real money.
    pub on_overage: bool,
    /// Fraction of the overage/credit pool still free, in [0, 1], when the
    /// provider meters that pool (Anthropic extra-usage utilization, Codex
    /// per-member spend limit). `None` = pool unmetered or size unknown.
    /// Fallback + disclosure only — fractions of differently-sized caps are
    /// not comparable across seats (a $9k cap at 3% free has 3x the money of
    /// a $3k cap at 3% free), so ranking prefers the dollar figure below.
    pub overage_headroom: Option<f64>,
    /// Real dollars left in the overage/credit pool, straight from the
    /// provider's usage API (Anthropic `spend`/`extra_usage`, Codex
    /// `individual_limit`/credit balance). The cross-seat-comparable form.
    pub overage_remaining_dollars: Option<f64>,
    /// Who reported it: `"poll"` (the router's own usage poller) or `"hint"`
    /// (a client availability hint).
    pub source: &'static str,
}

impl SeatAvailability {
    /// The seat has nothing left to spend on this candidate: its plan budget is
    /// gone and no overage/credit pool is absorbing the excess. Semantically
    /// identical to a [`UsageCordon`] — the candidate is unroutable — but
    /// derived from graded availability, so it also holds in the window before
    /// the poller installs cordons (or when a client hint is the only signal).
    /// Preference scaling alone is not enough there: it leaves the candidate at
    /// preference 0, which a quality edge can still win.
    pub fn plan_exhausted(&self) -> bool {
        self.plan_headroom <= PLAN_HEADROOM_EPSILON && !self.on_overage
    }

    /// The seat's usable budget for ranking, as a fraction in [0, 1].
    ///
    /// **Formula A — cheap plan always dominates expensive overage:**
    ///
    /// ```text
    /// plan_signal    = plan_headroom          # weekly / included fraction
    /// overage_signal = overage $ / scale      # absolute dollars (or fraction fallback)
    ///
    /// while plan remains:
    ///   budget = plan_signal + overage_weight × overage_signal   # clamp 1.0
    /// when plan is empty (paying):
    ///   budget = overage_signal                # full dollar grading among payers
    /// ```
    ///
    /// Plan FRACTION is the cheap signal — not `plan_remaining_dollars`. Plan
    /// dollars are an estimate that saturates at `scale_dollars` (default $200)
    /// and made a seat at 6% weekly look fully free next to another at 100%
    /// weekly (live: `rtr-ed57c6a2…`). Plan dollars remain on the struct for
    /// disclosure only.
    ///
    /// Overage still ranks in **absolute dollars** across differently-sized
    /// caps (f1517c0 lesson: $9k@3% vs $3k@3% must not tie). While free plan
    /// remains, overage only contributes a weighted tie-break
    /// (`overage_weight`, default 0.2) so it cannot overturn a real weekly gap.
    /// Once the plan is gone, overage is the sole budget at full scale so
    /// two paying seats still separate by remaining dollars.
    ///
    /// Unmetered seats (Grok) never call this with a synthetic full plan —
    /// they have no availability row and are clipped by
    /// `cap_unmetered_headroom` to the best free metered plan. Quality weight
    /// (0.75) still keeps Opus/Fable ahead of Grok on non-trivial work.
    pub fn seat_budget(&self, scale_dollars: f64) -> f64 {
        self.seat_budget_with_overage_weight(scale_dollars, DEFAULT_OVERAGE_BUDGET_WEIGHT)
    }

    /// Like [`Self::seat_budget`] with an explicit overage weight in [0, 1].
    /// Fleet config passes `availability_preference.overage_budget_weight`.
    pub fn seat_budget_with_overage_weight(&self, scale_dollars: f64, overage_weight: f64) -> f64 {
        let scale = scale_dollars.max(f64::MIN_POSITIVE);
        let plan = self.plan_headroom.clamp(0.0, 1.0);
        let overage_signal = self
            .overage_remaining_dollars
            .map(|d| (d.max(0.0) / scale).min(1.0))
            .or(self.overage_headroom)
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        if plan > PLAN_HEADROOM_EPSILON {
            let w = overage_weight.clamp(0.0, 1.0);
            (plan + w * overage_signal).min(1.0)
        } else {
            // Plan empty: overage is the only pool — full [0, 1] dollar grading.
            overage_signal
        }
    }
}

/// Default weight on the expensive (overage) term while free plan remains.
/// Full overage contribution (0.2) is smaller than a meaningful weekly gap,
/// so free plan always outranks pure-overage when comparing across seats.
pub const DEFAULT_OVERAGE_BUDGET_WEIGHT: f64 = 0.2;

/// `plan_headroom` is a ratio of reported percentages, so "zero" is a
/// tolerance, not an equality.
const PLAN_HEADROOM_EPSILON: f64 = 1e-9;

#[derive(Debug, Default)]
struct AgentWindow {
    prompts: VecDeque<Instant>,
    sessions: VecDeque<Instant>,
    rate_limit_failures: VecDeque<Instant>,
    /// Set when a downstream reported rate-limit/quota exhaustion; cleared
    /// when the window slides past it.
    exhausted_at: Option<Instant>,
}

#[derive(Debug, Default)]
struct CandidateFailures {
    pre_prompt_failures: VecDeque<Instant>,
    quarantined_until: Option<Instant>,
}

/// Sliding-window counters over a configurable window (default 5 hours).
#[derive(Debug)]
pub struct HeadroomTracker {
    window: Duration,
    quarantine_failures: u32,
    quarantine_cooloff: Duration,
    cordon_default: Duration,
    budgets: HashMap<String, u32>,
    agents: HashMap<String, AgentWindow>,
    candidates: HashMap<CandidateId, CandidateFailures>,
    /// Hard per-agent cordons (token/usage limits): the agent is excluded
    /// from routing until the stored instant, with a human-readable reason.
    cordons: HashMap<String, (Instant, String)>,
    /// Proactive per-candidate cordons from provider usage APIs. Usable account
    /// readings replace their entries; unknown readings preserve confirmed
    /// entries until their absolute `resets_at`.
    usage_cordons: HashMap<CandidateId, UsageCordon>,
    /// Reactive per-candidate cordons from failures the candidate itself hit
    /// (a spend cap denies the model with no plan budget left, while the
    /// agent's other models still have theirs). Held apart from
    /// `usage_cordons` so the poller's wholesale refresh cannot erase them.
    candidate_cordons: HashMap<CandidateId, UsageCordon>,
    /// Provider outages, per `(lineage, model)`: the model is down on every
    /// account of that provider until `resets_at`.
    model_outages: HashMap<(String, String), UsageCordon>,
    /// Seat availability from the router's own usage poller. Recomputed
    /// wholesale each poll cycle.
    availability_poll: HashMap<CandidateId, SeatAvailability>,
    /// Seat availability hinted by the client, per agent, with an absolute
    /// expiry — a fresh hint wins over the poll for that agent's candidates;
    /// an expired one is ignored (the poll remains the floor).
    availability_hints: HashMap<String, (HashMap<CandidateId, SeatAvailability>, SystemTime)>,
    /// Client paid-usage consent, independent of provider quota readings.
    /// None denies overage; a deadline grants it until that instant.
    overage_permissions: HashMap<String, Option<SystemTime>>,
    /// Each agent's provider login (`accounts::login_key`). Agents with one
    /// login are one account: a reactive cordon on any of them holds them all.
    logins: HashMap<String, String>,
}

impl HeadroomTracker {
    pub fn new(cfg: &HeadroomConfig, budgets: HashMap<String, u32>) -> Self {
        Self {
            window: Duration::from_secs(cfg.window_secs),
            quarantine_failures: cfg.quarantine_failures,
            quarantine_cooloff: Duration::from_secs(cfg.quarantine_cooloff_secs),
            cordon_default: Duration::from_secs(cfg.cordon_default_secs),
            budgets,
            agents: HashMap::new(),
            candidates: HashMap::new(),
            cordons: HashMap::new(),
            usage_cordons: HashMap::new(),
            candidate_cordons: HashMap::new(),
            model_outages: HashMap::new(),
            availability_poll: HashMap::new(),
            availability_hints: HashMap::new(),
            overage_permissions: HashMap::new(),
            logins: HashMap::new(),
        }
    }

    /// Record (or forget, with `None`) the provider login `agent` is signed in as.
    pub fn set_login(&mut self, agent: &str, login: Option<String>) {
        match login {
            Some(login) => self.logins.insert(agent.to_string(), login),
            None => self.logins.remove(agent),
        };
    }

    /// `agent` and every other agent signed in as the same login, sorted.
    pub fn same_login(&self, agent: &str) -> Vec<String> {
        let mut agents: Vec<String> = match self.logins.get(agent) {
            Some(login) => self
                .logins
                .iter()
                .filter(|(_, l)| *l == login)
                .map(|(a, _)| a.clone())
                .collect(),
            None => Vec::new(),
        };
        if !agents.iter().any(|a| a == agent) {
            agents.push(agent.to_string());
        }
        agents.sort();
        agents
    }

    /// Replace proactive per-candidate usage cordons wholesale. Tests and
    /// callers with a complete authoritative snapshot use this directly.
    pub fn set_usage_cordons(&mut self, cordons: HashMap<CandidateId, UsageCordon>) {
        self.usage_cordons = cordons;
    }

    pub fn register_agent(&mut self, agent: &str, budget: u32) {
        self.budgets.insert(agent.to_string(), budget);
    }

    /// Apply a partial provider-usage refresh. Accounts with a usable reading
    /// replace their prior cordons; an unknown reading retains the last
    /// confirmed cordon until its reset instead of failing open after a race.
    pub fn reconcile_usage_cordons(
        &mut self,
        cordons: HashMap<CandidateId, UsageCordon>,
        observed_agents: &HashSet<String>,
    ) {
        let now = SystemTime::now();
        self.usage_cordons
            .retain(|id, cordon| cordon.resets_at > now && !observed_agents.contains(&id.agent));
        self.usage_cordons.extend(cordons);
    }

    /// Reactively cordon ONE candidate until `resets_at`, for a failure that
    /// implicates only that candidate's budget rather than its agent's — a
    /// monthly/spend cap denies the model whose plan window is already spent
    /// while the agent's other models still have plan budget of their own.
    /// Never shortens an existing cordon. The same model on every account of
    /// the same login is cordoned with it: it is the same budget.
    pub fn cordon_candidate(
        &mut self,
        id: &CandidateId,
        reason: impl Into<String>,
        resets_at: SystemTime,
    ) {
        let reason = reason.into();
        let epoch = resets_at
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        for agent in self.same_login(&id.agent) {
            let id = CandidateId::new(&agent, &id.model);
            if self
                .candidate_cordons
                .get(&id)
                .is_some_and(|c| c.resets_at >= resets_at)
            {
                continue;
            }
            self.candidate_cordons.insert(
                id,
                UsageCordon {
                    reason: reason.clone(),
                    resets_at,
                    resets_at_rfc3339: crate::usage::epoch_to_rfc3339(epoch),
                    soft: false,
                },
            );
        }
    }

    /// Cordon `model` on every account of `lineage` until `resets_at`. A
    /// later outage only ever extends the cordon.
    pub fn cordon_model_outage(
        &mut self,
        lineage: &str,
        model: &str,
        reason: impl Into<String>,
        resets_at: SystemTime,
    ) {
        let key = (lineage.to_string(), model.to_string());
        if self
            .model_outages
            .get(&key)
            .is_some_and(|c| c.resets_at >= resets_at)
        {
            return;
        }
        let epoch = resets_at
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.model_outages.insert(
            key,
            UsageCordon {
                reason: reason.into(),
                resets_at,
                resets_at_rfc3339: crate::usage::epoch_to_rfc3339(epoch),
                soft: false,
            },
        );
    }

    /// The network was gone for `lost_for`: outage cordons and quarantine
    /// strikes recorded in that time describe the network, not the models.
    /// `outage` is how long an outage cordon lasts, which dates each one.
    pub fn forgive_outages(&mut self, lost_for: Duration, outage: Duration) {
        let cutoff = SystemTime::now()
            .checked_sub(lost_for)
            .and_then(|at| at.checked_add(outage));
        if let Some(cutoff) = cutoff {
            self.model_outages.retain(|_, c| c.resets_at < cutoff);
        }
        let since = Instant::now().checked_sub(lost_for);
        for failures in self.candidates.values_mut() {
            let before = failures.pre_prompt_failures.len();
            failures
                .pre_prompt_failures
                .retain(|at| since.is_some_and(|since| *at < since));
            if failures.pre_prompt_failures.len() != before {
                failures.quarantined_until = None;
            }
        }
    }

    /// The active provider outage for `model` under `lineage`, if any.
    pub fn model_outage(&self, lineage: &str, model: &str) -> Option<&UsageCordon> {
        self.model_outages
            .get(&(lineage.to_string(), model.to_string()))
            .filter(|c| c.resets_at > SystemTime::now())
    }

    /// The active usage cordon for a candidate, if any (i.e. `now < resets_at`).
    pub fn usage_cordon(&self, id: &CandidateId) -> Option<&UsageCordon> {
        self.usage_cordon_at(id, SystemTime::now())
    }

    /// The polled and reactive cordons are independent sources; whichever
    /// resets later governs, so a candidate hit by both stays out until the
    /// last one clears. A hard cordon always outranks a soft one: the seat
    /// cannot serve, whatever the reserve says.
    pub fn usage_cordon_at(&self, id: &CandidateId, now: SystemTime) -> Option<&UsageCordon> {
        let polled = self.usage_cordons.get(id).filter(|c| c.resets_at > now);
        let reactive = self.candidate_cordons.get(id).filter(|c| c.resets_at > now);
        match (polled, reactive) {
            (Some(polled), Some(reactive)) if polled.soft != reactive.soft => {
                Some(if polled.soft { reactive } else { polled })
            }
            (Some(polled), Some(reactive)) => Some(if reactive.resets_at > polled.resets_at {
                reactive
            } else {
                polled
            }),
            (polled, reactive) => polled.or(reactive),
        }
    }

    /// All candidates currently usage-cordoned, for availability disclosures.
    pub fn active_usage_cordons(&self) -> Vec<(CandidateId, UsageCordon)> {
        let now = SystemTime::now();
        let mut ids: Vec<CandidateId> = self
            .usage_cordons
            .keys()
            .chain(self.candidate_cordons.keys())
            .cloned()
            .collect();
        ids.sort();
        ids.dedup();
        ids.into_iter()
            .filter_map(|id| {
                self.usage_cordon_at(&id, now)
                    .map(|c| (id.clone(), c.clone()))
            })
            .collect()
    }

    /// Replace the poller's seat-availability snapshot wholesale (like
    /// `set_usage_cordons`, the poller computes an authoritative set each
    /// cycle).
    pub fn set_polled_availability(
        &mut self,
        availability: HashMap<CandidateId, SeatAvailability>,
    ) {
        self.availability_poll = availability;
    }

    /// Install a client availability hint for one agent's candidates, valid
    /// until `expires_at`. Replaces any previous hint for that agent.
    pub fn set_hinted_availability(
        &mut self,
        agent: &str,
        availability: HashMap<CandidateId, SeatAvailability>,
        expires_at: SystemTime,
    ) {
        self.availability_hints
            .insert(agent.to_string(), (availability, expires_at));
    }

    pub fn set_overage_permission(&mut self, agent: &str, expires_at: Option<SystemTime>) {
        self.overage_permissions
            .insert(agent.to_string(), expires_at);
    }

    pub fn clear_overage_permission(&mut self, agent: &str) {
        self.overage_permissions.remove(agent);
    }

    /// Seat availability for a candidate: the client hint while fresh (the
    /// client's view is typically newer than the poll), else the poller's.
    /// `None` means no source has data — the candidate's static preference
    /// applies unscaled.
    pub fn availability(&self, id: &CandidateId) -> Option<SeatAvailability> {
        self.availability_at(id, SystemTime::now())
    }

    pub fn availability_at(&self, id: &CandidateId, now: SystemTime) -> Option<SeatAvailability> {
        let hinted = if let Some((map, expires_at)) = self.availability_hints.get(&id.agent)
            && *expires_at > now
            && let Some(a) = map.get(id)
        {
            Some(a)
        } else {
            None
        };
        let mut availability = hinted.or_else(|| self.availability_poll.get(id)).cloned()?;
        if self
            .overage_permissions
            .get(&id.agent)
            .is_some_and(|deadline| deadline.is_none_or(|expires_at| expires_at <= now))
        {
            availability.on_overage = false;
            availability.overage_headroom = None;
            availability.overage_remaining_dollars = None;
        }
        Some(availability)
    }

    /// True when the freshest availability report says this candidate's seat is
    /// spent (see [`SeatAvailability::plan_exhausted`]) — the candidate is
    /// unroutable. Unknown availability is *not* exhaustion: a poll that never
    /// ran or failed must fail open, so `None` keeps the candidate routeable.
    pub fn seat_exhausted(&self, id: &CandidateId) -> bool {
        self.seat_exhausted_at(id, SystemTime::now())
    }

    pub fn seat_exhausted_at(&self, id: &CandidateId, now: SystemTime) -> bool {
        self.availability_at(id, now)
            .is_some_and(|a| a.plan_exhausted())
    }

    /// All candidates with known seat availability (hint-fresh over poll),
    /// for the routing disclosure.
    pub fn availabilities(&self) -> Vec<(CandidateId, SeatAvailability)> {
        let now = SystemTime::now();
        let mut out: HashMap<CandidateId, SeatAvailability> = self.availability_poll.clone();
        for (map, expires_at) in self.availability_hints.values() {
            if *expires_at > now {
                out.extend(map.iter().map(|(id, a)| (id.clone(), a.clone())));
            }
        }
        let mut list: Vec<_> = out
            .into_keys()
            .filter_map(|id| {
                self.availability_at(&id, now)
                    .map(|availability| (id, availability))
            })
            .collect();
        list.sort_by_key(|(id, _)| id.to_string());
        list
    }

    /// Cordon an agent off from routing for `duration` (the parsed
    /// token-limit reset delay, or the configured default when the model
    /// did not report one). Returns the effective duration.
    pub fn cordon(
        &mut self,
        agent: &str,
        duration: Option<Duration>,
        reason: impl Into<String>,
    ) -> Duration {
        self.cordon_at(agent, duration, reason, Instant::now())
    }

    pub fn cordon_at(
        &mut self,
        agent: &str,
        duration: Option<Duration>,
        reason: impl Into<String>,
        now: Instant,
    ) -> Duration {
        let duration = duration.unwrap_or(self.cordon_default);
        let until = now + duration;
        let reason = reason.into();
        // One login is one account: its siblings hit the same limit.
        for agent in self.same_login(agent) {
            // Never shorten an existing cordon.
            let entry = self.cordons.entry(agent).or_insert((until, reason.clone()));
            if until > entry.0 {
                *entry = (until, reason.clone());
            }
        }
        duration
    }

    /// Remaining cordon and reason for an agent, if one is active. Expired
    /// cordons are cleared.
    pub fn cordon_active(&mut self, agent: &str) -> Option<(Duration, String)> {
        self.cordon_active_at(agent, Instant::now())
    }

    pub fn cordon_active_at(&mut self, agent: &str, now: Instant) -> Option<(Duration, String)> {
        match self.cordons.get(agent) {
            Some((until, reason)) if *until > now => {
                Some((until.duration_since(now), reason.clone()))
            }
            Some(_) => {
                self.cordons.remove(agent);
                None
            }
            None => None,
        }
    }

    /// All active cordons: `(agent, remaining, reason)`.
    pub fn active_cordons(&mut self) -> Vec<(String, Duration, String)> {
        let now = Instant::now();
        self.cordons.retain(|_, (until, _)| *until > now);
        self.cordons
            .iter()
            .map(|(agent, (until, reason))| {
                (agent.clone(), until.duration_since(now), reason.clone())
            })
            .collect()
    }

    fn trim(window: Duration, now: Instant, events: &mut VecDeque<Instant>) {
        while let Some(front) = events.front() {
            if now.duration_since(*front) > window {
                events.pop_front();
            } else {
                break;
            }
        }
    }

    fn agent_mut(&mut self, agent: &str) -> &mut AgentWindow {
        self.agents.entry(agent.to_string()).or_default()
    }

    pub fn record_prompt(&mut self, agent: &str) {
        self.record_prompt_at(agent, Instant::now());
    }

    pub fn record_prompt_at(&mut self, agent: &str, now: Instant) {
        self.agent_mut(agent).prompts.push_back(now);
    }

    pub fn record_session(&mut self, agent: &str) {
        self.agent_mut(agent).sessions.push_back(Instant::now());
    }

    /// A rate-limit/auth/quota error before first prompt forwarding: headroom
    /// drops to 0 for the rest of the window slice.
    pub fn record_exhausted(&mut self, agent: &str) {
        self.record_exhausted_at(agent, Instant::now());
    }

    pub fn record_exhausted_at(&mut self, agent: &str, now: Instant) {
        let w = self.agent_mut(agent);
        w.rate_limit_failures.push_back(now);
        w.exhausted_at = Some(now);
    }

    /// Headroom estimate in [0, 1]: 1 = fresh budget, 0 = exhausted.
    pub fn headroom(&mut self, agent: &str) -> f64 {
        self.headroom_at(agent, Instant::now())
    }

    pub fn headroom_at(&mut self, agent: &str, now: Instant) -> f64 {
        let window = self.window;
        let budget = self.budgets.get(agent).copied().unwrap_or(400).max(1);
        if self.cordon_active_at(agent, now).is_some() {
            return 0.0;
        }
        let w = self.agent_mut(agent);
        Self::trim(window, now, &mut w.prompts);
        Self::trim(window, now, &mut w.rate_limit_failures);
        if let Some(at) = w.exhausted_at {
            if now.duration_since(at) <= window {
                return 0.0;
            }
            w.exhausted_at = None;
        }
        let used = w.prompts.len() as f64 / budget as f64;
        (1.0 - used).clamp(0.0, 1.0)
    }

    /// Snapshot per-agent headroom for a deterministic ranking pass.
    pub fn snapshot(&mut self, agents: impl IntoIterator<Item = String>) -> HashMap<String, f64> {
        let now = Instant::now();
        agents
            .into_iter()
            .map(|a| {
                let h = self.headroom_at(&a, now);
                (a, h)
            })
            .collect()
    }

    /// Record a pre-prompt failure (spawn/session/model-selection) for a
    /// candidate; quarantine it after N failures in the window.
    pub fn record_pre_prompt_failure(&mut self, candidate: &CandidateId) {
        self.record_pre_prompt_failure_at(candidate, Instant::now());
    }

    pub fn record_pre_prompt_failure_at(&mut self, candidate: &CandidateId, now: Instant) {
        let window = self.window;
        let threshold = self.quarantine_failures;
        let cooloff = self.quarantine_cooloff;
        let c = self.candidates.entry(candidate.clone()).or_default();
        c.pre_prompt_failures.push_back(now);
        Self::trim(window, now, &mut c.pre_prompt_failures);
        if c.pre_prompt_failures.len() as u32 >= threshold {
            c.quarantined_until = Some(now + cooloff);
            tracing::warn!(
                candidate = %candidate,
                failures = c.pre_prompt_failures.len(),
                cooloff_secs = cooloff.as_secs(),
                "candidate quarantined after repeated pre-prompt failures"
            );
        }
    }

    pub fn is_quarantined(&mut self, candidate: &CandidateId) -> bool {
        self.is_quarantined_at(candidate, Instant::now())
    }

    pub fn is_quarantined_at(&mut self, candidate: &CandidateId, now: Instant) -> bool {
        let Some(c) = self.candidates.get_mut(candidate) else {
            return false;
        };
        match c.quarantined_until {
            Some(until) if now < until => true,
            Some(_) => {
                // Cool-off elapsed: clear the strike record so the candidate
                // gets a fresh chance instead of instantly re-quarantining.
                c.quarantined_until = None;
                c.pre_prompt_failures.clear();
                false
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker(budget: u32) -> HeadroomTracker {
        HeadroomTracker::new(
            &HeadroomConfig::default(),
            HashMap::from([("claude".to_string(), budget)]),
        )
    }

    #[test]
    fn headroom_declines_with_prompts() {
        let mut t = tracker(10);
        let now = Instant::now();
        assert_eq!(t.headroom_at("claude", now), 1.0);
        for _ in 0..5 {
            t.record_prompt_at("claude", now);
        }
        assert!((t.headroom_at("claude", now) - 0.5).abs() < 1e-9);
        for _ in 0..10 {
            t.record_prompt_at("claude", now);
        }
        assert_eq!(t.headroom_at("claude", now), 0.0);
    }

    #[test]
    fn window_slides() {
        let mut t = tracker(10);
        let start = Instant::now();
        for _ in 0..10 {
            t.record_prompt_at("claude", start);
        }
        assert_eq!(t.headroom_at("claude", start), 0.0);
        let later = start + Duration::from_secs(5 * 60 * 60 + 1);
        assert_eq!(t.headroom_at("claude", later), 1.0);
    }

    #[test]
    fn exhaustion_zeroes_headroom() {
        let mut t = tracker(100);
        let now = Instant::now();
        t.record_exhausted_at("claude", now);
        assert_eq!(t.headroom_at("claude", now), 0.0);
        let later = now + Duration::from_secs(5 * 60 * 60 + 1);
        assert!(t.headroom_at("claude", later) > 0.9);
    }

    #[test]
    fn quarantine_after_n_failures_and_cooloff() {
        let mut t = tracker(100);
        let id = CandidateId::new("claude", "sonnet");
        let now = Instant::now();
        assert!(!t.is_quarantined_at(&id, now));
        t.record_pre_prompt_failure_at(&id, now);
        t.record_pre_prompt_failure_at(&id, now);
        assert!(!t.is_quarantined_at(&id, now));
        t.record_pre_prompt_failure_at(&id, now);
        assert!(t.is_quarantined_at(&id, now));
        // Cool-off elapses; strikes reset.
        let later = now + Duration::from_secs(10 * 60 + 1);
        assert!(!t.is_quarantined_at(&id, later));
        t.record_pre_prompt_failure_at(&id, later);
        assert!(!t.is_quarantined_at(&id, later));
    }

    #[test]
    fn cordon_excludes_agent_until_reset() {
        let mut t = tracker(100);
        let now = Instant::now();
        assert!(t.cordon_active_at("claude", now).is_none());
        let effective = t.cordon_at(
            "claude",
            Some(Duration::from_secs(3600)),
            "usage limit (resets ~1h)",
            now,
        );
        assert_eq!(effective, Duration::from_secs(3600));
        let (remaining, reason) = t.cordon_active_at("claude", now).unwrap();
        assert!(remaining <= Duration::from_secs(3600));
        assert!(reason.contains("usage limit"));
        assert_eq!(t.headroom_at("claude", now), 0.0, "cordon zeroes headroom");
        // Expired cordon clears.
        let later = now + Duration::from_secs(3601);
        assert!(t.cordon_active_at("claude", later).is_none());
        assert!(t.headroom_at("claude", later) > 0.9);
    }

    #[test]
    fn cordon_without_reset_uses_default_and_never_shrinks() {
        let mut t = tracker(100);
        let now = Instant::now();
        let effective = t.cordon_at("claude", None, "rate limit", now);
        assert_eq!(effective, Duration::from_secs(15 * 60), "config default");
        // A later, longer cordon extends; a shorter one does not shrink.
        t.cordon_at("claude", Some(Duration::from_secs(7200)), "bigger", now);
        let (remaining, reason) = t.cordon_active_at("claude", now).unwrap();
        assert!(remaining > Duration::from_secs(7000));
        assert_eq!(reason, "bigger");
        t.cordon_at("claude", Some(Duration::from_secs(60)), "smaller", now);
        let (remaining, _) = t.cordon_active_at("claude", now).unwrap();
        assert!(remaining > Duration::from_secs(7000), "not shortened");
    }

    #[test]
    fn a_cordon_holds_every_account_of_one_login_and_clears_with_it() {
        let mut t = tracker(100);
        t.set_login("grok@752d", Some("grok:same".into()));
        t.set_login("grok@7cc4", Some("grok:same".into()));
        t.set_login("grok@3d9b", Some("grok:other".into()));
        let now = Instant::now();
        // xAI's gate closes on one directory of the login.
        t.cordon_at("grok@7cc4", Some(Duration::from_secs(600)), "gate", now);
        let (_, reason) = t.cordon_active_at("grok@752d", now).unwrap();
        assert_eq!(reason, "gate", "the sibling directory is the same login");
        assert!(t.cordon_active_at("grok@7cc4", now).is_some());
        assert!(
            t.cordon_active_at("grok@3d9b", now).is_none(),
            "a different login keeps routing"
        );
        let later = now + Duration::from_secs(601);
        assert!(t.cordon_active_at("grok@752d", later).is_none());
        assert!(t.cordon_active_at("grok@7cc4", later).is_none());
    }

    #[test]
    fn unknown_login_never_groups() {
        let mut t = tracker(100);
        t.set_login("grok@a", None);
        t.set_login("grok@b", None);
        let now = Instant::now();
        t.cordon_at("grok@a", None, "gate", now);
        assert!(t.cordon_active_at("grok@b", now).is_none());
        assert_eq!(t.same_login("grok@a"), ["grok@a"]);
    }

    #[test]
    fn a_candidate_cordon_holds_that_model_on_every_account_of_one_login() {
        let mut t = tracker(100);
        t.set_login("codex", Some("codex:same".into()));
        t.set_login("codex@dup", Some("codex:same".into()));
        let now = SystemTime::now();
        let resets = now + Duration::from_secs(600);
        t.cordon_candidate(&CandidateId::new("codex@dup", "gpt-5.5"), "spend", resets);
        assert!(
            t.usage_cordon_at(&CandidateId::new("codex", "gpt-5.5"), now)
                .is_some()
        );
        assert!(
            t.usage_cordon_at(&CandidateId::new("codex", "gpt-5.6-sol"), now)
                .is_none(),
            "only the capped model"
        );
        assert!(
            t.usage_cordon_at(
                &CandidateId::new("codex", "gpt-5.5"),
                resets + Duration::from_secs(1)
            )
            .is_none()
        );
    }

    #[test]
    fn unknown_agent_defaults_to_full_headroom() {
        let mut t = tracker(10);
        assert_eq!(t.headroom("codex"), 1.0);
    }

    #[test]
    fn availability_prefers_fresh_hint_and_expires_to_poll() {
        let mut t = tracker(10);
        let id = CandidateId::new("claude", "sonnet");
        let now = SystemTime::now();
        assert!(t.availability_at(&id, now).is_none());

        let polled = SeatAvailability {
            plan_headroom: 0.6,
            plan_remaining_dollars: None,
            on_overage: false,
            overage_headroom: None,
            overage_remaining_dollars: None,
            source: "poll",
        };
        t.set_polled_availability(HashMap::from([(id.clone(), polled.clone())]));
        assert_eq!(t.availability_at(&id, now), Some(polled.clone()));

        let hinted = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: None,
            overage_remaining_dollars: None,
            source: "hint",
        };
        t.set_hinted_availability(
            "claude",
            HashMap::from([(id.clone(), hinted.clone())]),
            now + Duration::from_secs(60),
        );
        assert_eq!(t.availability_at(&id, now), Some(hinted));
        // Hint expired: back to the poll's view.
        let later = now + Duration::from_secs(61);
        assert_eq!(t.availability_at(&id, later), Some(polled));
        // A hint for one agent never affects another's candidates.
        let other = CandidateId::new("codex", "gpt-5.5");
        assert!(t.availability_at(&other, now).is_none());
    }

    #[test]
    fn overage_permission_preserves_quota_and_expires_to_denial() {
        let mut t = tracker(10);
        let id = CandidateId::new("claude@personal", "sonnet");
        let sibling = CandidateId::new("claude", "sonnet");
        let now = SystemTime::now();
        let paying = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: Some(0.8),
            overage_remaining_dollars: Some(40.0),
            source: "poll",
        };
        t.set_polled_availability(HashMap::from([
            (id.clone(), paying.clone()),
            (sibling.clone(), paying.clone()),
        ]));
        t.set_overage_permission(&id.agent, None);
        assert!(t.seat_exhausted_at(&id, now));
        assert_eq!(t.availability_at(&sibling, now), Some(paying.clone()));
        assert!(
            !t.availabilities()
                .iter()
                .find(|(i, _)| i == &id)
                .unwrap()
                .1
                .on_overage
        );

        t.set_overage_permission(&id.agent, Some(now + Duration::from_secs(30)));
        assert_eq!(t.availability_at(&id, now), Some(paying.clone()));
        assert!(t.seat_exhausted_at(&id, now + Duration::from_secs(31)));
        t.clear_overage_permission(&id.agent);
        assert_eq!(t.availability_at(&id, now), Some(paying));

        t.set_overage_permission(&id.agent, None);
        t.set_polled_availability(HashMap::from([(
            id.clone(),
            SeatAvailability {
                plan_headroom: 0.3,
                on_overage: false,
                overage_headroom: Some(0.8),
                overage_remaining_dollars: Some(40.0),
                plan_remaining_dollars: None,
                source: "poll",
            },
        )]));
        assert_eq!(t.availability_at(&id, now).unwrap().plan_headroom, 0.3);
        assert!(!t.seat_exhausted_at(&id, now));
    }

    #[test]
    fn plan_exhausted_excludes_zero_headroom_without_overage() {
        let exhausted = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: false,
            overage_headroom: None,
            overage_remaining_dollars: None,
            source: "poll",
        };
        assert!(exhausted.plan_exhausted());

        // Zero headroom but overage/credits are absorbing it: still routable,
        // just paying — not the same as a cordon.
        let paying = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: None,
            overage_remaining_dollars: None,
            source: "poll",
        };
        assert!(!paying.plan_exhausted());

        // Free budget remaining: routable regardless of overage state.
        let free = SeatAvailability {
            plan_headroom: 0.4,
            plan_remaining_dollars: None,
            on_overage: false,
            overage_headroom: None,
            overage_remaining_dollars: None,
            source: "poll",
        };
        assert!(!free.plan_exhausted());

        // Below the float-compare epsilon still counts as zero.
        let near_zero = SeatAvailability {
            plan_headroom: 1e-10,
            plan_remaining_dollars: None,
            on_overage: false,
            overage_headroom: None,
            overage_remaining_dollars: None,
            source: "poll",
        };
        assert!(near_zero.plan_exhausted());
    }

    const SCALE: f64 = 200.0;

    #[test]
    fn seat_budget_grades_the_overage_pool_instead_of_flattening_to_zero() {
        // Free plan remaining: budget is the plan fraction plus a weighted
        // overage tie-break (overage_headroom 0.9 × default weight 0.2).
        let free_plan = SeatAvailability {
            plan_headroom: 0.3,
            plan_remaining_dollars: None,
            on_overage: false,
            overage_headroom: Some(0.9),
            overage_remaining_dollars: None,
            source: "poll",
        };
        let expected_free = 0.3 + DEFAULT_OVERAGE_BUDGET_WEIGHT * 0.9;
        assert!((free_plan.seat_budget(SCALE) - expected_free).abs() < 1e-9);

        // Plan exhausted, paying, overage pool has plenty of dollars left:
        // full-scale dollar grading saturates to 1.0 once past the scale.
        let paying_with_room = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: Some(0.73),
            overage_remaining_dollars: Some(6_600.0),
            source: "poll",
        };
        assert!((paying_with_room.seat_budget(SCALE) - 1.0).abs() < 1e-9);

        // Plan exhausted, paying, overage pool nearly spent: low budget,
        // graded by the dollar figure rather than the fraction.
        let paying_low = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: Some(0.02),
            overage_remaining_dollars: Some(90.0),
            source: "poll",
        };
        assert!((paying_low.seat_budget(SCALE) - 0.45).abs() < 1e-9);

        // No dollar figure: falls back to the fraction.
        let paying_fraction_only = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: Some(0.02),
            overage_remaining_dollars: None,
            source: "poll",
        };
        assert!((paying_fraction_only.seat_budget(SCALE) - 0.02).abs() < 1e-9);

        // Overage pool wholly unknown: pre-grading behavior — flattens to 0.
        let paying_unknown = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: None,
            overage_remaining_dollars: None,
            source: "poll",
        };
        assert_eq!(paying_unknown.seat_budget(SCALE), 0.0);
    }

    /// Live regression (`rtr-ed57c6a2…`): Claude weekly plan at 6% with
    /// ~$202 plan-dollars estimated remaining was scored headroom 100%
    /// because `plan_remaining_dollars / $200` saturated to 1.0, while Codex
    /// weekly at 100% also scored 1.0 — quality then picked Opus. Formula A
    /// ranks the plan FRACTION, so 6% loses to 100% even when plan dollars
    /// and a huge overage pool would have looked "full free".
    #[test]
    fn seat_budget_uses_plan_fraction_not_plan_dollars() {
        let claude_nearly_spent = SeatAvailability {
            plan_headroom: 0.06,
            plan_remaining_dollars: Some(202.19), // saturates old $200 scale
            on_overage: false,
            overage_headroom: Some(0.53),
            overage_remaining_dollars: Some(4_769.39),
            source: "poll",
        };
        let codex_full_weekly = SeatAvailability {
            plan_headroom: 1.0,
            plan_remaining_dollars: None,
            on_overage: false,
            overage_headroom: Some(0.0),
            overage_remaining_dollars: Some(0.0),
            source: "poll",
        };
        // Old formula would have given Claude min(1, 202/200)=1.0 — equal
        // to Codex. New formula: Claude ≈ 0.06 + 0.2×1.0 = 0.26 < Codex 1.0.
        let claude = claude_nearly_spent.seat_budget(SCALE);
        let codex = codex_full_weekly.seat_budget(SCALE);
        assert!(
            claude < 0.5,
            "nearly-spent weekly must not read as half-free or better: {claude}"
        );
        assert!(
            codex > claude,
            "full weekly Codex must outrank nearly-spent Claude: claude={claude} codex={codex}"
        );
        // Plan dollars must not drive the ranking (still 0.06 primary).
        let without_plan_dollars = SeatAvailability {
            plan_remaining_dollars: None,
            ..claude_nearly_spent.clone()
        };
        assert!(
            (without_plan_dollars.seat_budget(SCALE) - claude).abs() < 1e-9,
            "plan_remaining_dollars must not affect seat_budget"
        );
    }

    // The user's exact complaint: percent-of-own-cap comparison hides real
    // dollar gaps between differently-sized caps and can invert the ranking.
    // A $9k cap at 3% free ($270) must out-rank a $3k cap at 3% free ($90)
    // even though their fractions are identical — and a $3k cap at 10% free
    // ($300) must STILL beat the $9k cap at 3% free ($270), proving this
    // isn't just "bigger cap always wins" but genuinely dollar-driven.
    #[test]
    fn seat_budget_compares_real_dollars_not_fractions_of_different_caps() {
        // Use a scale well above every dollar figure below so none of them
        // saturate to 1.0 — the comparison must come from the dollars, not
        // from every seat clipping to the same ceiling.
        const LARGE_SCALE: f64 = 2_000.0;
        let big_cap_low_fraction = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: Some(0.03),
            overage_remaining_dollars: Some(270.0), // 3% of $9,000
            source: "poll",
        };
        let small_cap_same_fraction = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: Some(0.03),
            overage_remaining_dollars: Some(90.0), // 3% of $3,000
            source: "poll",
        };
        // Same fraction (0.03) — a fraction-only comparison would tie these.
        assert_eq!(
            big_cap_low_fraction.overage_headroom,
            small_cap_same_fraction.overage_headroom
        );
        assert!(
            big_cap_low_fraction.seat_budget(LARGE_SCALE)
                > small_cap_same_fraction.seat_budget(LARGE_SCALE),
            "identical fractions but $270 vs $90 must not rank equal"
        );

        let small_cap_higher_fraction = SeatAvailability {
            plan_headroom: 0.0,
            plan_remaining_dollars: None,
            on_overage: true,
            overage_headroom: Some(0.10),
            overage_remaining_dollars: Some(300.0), // 10% of $3,000
            source: "poll",
        };
        assert!(
            small_cap_higher_fraction.seat_budget(LARGE_SCALE)
                > big_cap_low_fraction.seat_budget(LARGE_SCALE),
            "the smaller cap with more real dollars left ($300 > $270) must win \
             despite the bigger cap's larger nominal ceiling"
        );
    }

    #[test]
    fn seat_exhausted_excludes_the_candidate_from_eligibility() {
        // seat_exhausted is the predicate eligible_views_inner gates on: a
        // candidate whose polled availability is plan-exhausted must report
        // exhausted, and one with headroom (or no report at all) must not.
        let mut t = tracker(10);
        let exhausted_id = CandidateId::new("claude", "claude-fable-5[1m]");
        let has_headroom_id = CandidateId::new("claude", "sonnet");
        let now = SystemTime::now();

        // Unknown availability (poll never ran / not yet installed): fail
        // open, never treat as exhausted.
        assert!(!t.seat_exhausted_at(&exhausted_id, now));

        t.set_polled_availability(HashMap::from([
            (
                exhausted_id.clone(),
                SeatAvailability {
                    plan_headroom: 0.0,
                    plan_remaining_dollars: None,
                    on_overage: false,
                    overage_headroom: None,
                    overage_remaining_dollars: None,
                    source: "poll",
                },
            ),
            (
                has_headroom_id.clone(),
                SeatAvailability {
                    plan_headroom: 0.22,
                    plan_remaining_dollars: None,
                    on_overage: false,
                    overage_headroom: None,
                    overage_remaining_dollars: None,
                    source: "poll",
                },
            ),
        ]));
        assert!(t.seat_exhausted_at(&exhausted_id, now));
        assert!(!t.seat_exhausted_at(&has_headroom_id, now));
    }
}
