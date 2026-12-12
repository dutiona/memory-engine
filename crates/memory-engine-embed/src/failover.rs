//! Health-checked failover over an ordered list of embedder URLs (#1182).
//!
//! The policy knows nothing about HTTP: [`Failover::run`] hands one whole call to one URL at a
//! time, and the per-URL [`Health`] state decides the order. Every state transition takes the
//! instant as an argument, so the unit tests need no sleeps.
//!
//! The rule (the plan is dutiona/memory-engine#1192):
//!
//! - An *answer* ends the call and clears the URL's state: a success, or
//!   [`EmbedderError::InputRejected`] (400, 413, 422: the input is at fault, every URL fronts the
//!   same model). Any other failure is the URL's, and the same call tries the next URL at once.
//! - A failed URL is ordered after the ones that are up or due, never skipped, so a call fails only
//!   after asking every URL once. Its cooldown is the embedding queue's own schedule
//!   ([`Backoff::DEFAULT`]: 1 s doubling to 60 s).
//! - A due URL is retried passively, by a real call that claims the trial (the claim pushes
//!   `retry_at` out by the current step, so concurrent callers order it last). Nothing probes on
//!   its own: ADR-0020 §6 allows one embed in flight.
//! - `epoch` counts recorded failures and answers. A failure applies only if the URL's `epoch` is what
//!   the attempt saw when it began, so a late failure from an older attempt never resets a later
//!   cooldown. A claim does not bump it: overlapping trials cannot make every failure stale.
//! - A one-URL list has no state, no logs and no connect bound: it is the plain call.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use memory_engine::Backoff;
use memory_engine::error::{EmbedderError, MemoryError};

/// How long a list's client waits to connect (DNS, TCP and TLS) before the call moves on.
///
/// dutiona is about 104 ms from the home gateways (infra `docs/inventory.md`), so a fresh
/// connection costs one RTT or more: 250 ms is 2.4 RTT, far enough from a healthy connect not
/// to flap. Without it a black-holed URL holds a call for the whole request timeout. ADR-0020
/// section 10 gives a recall 500 ms for its embed and section 6 measures a query's p95 under drain
/// load at 120 to 321 ms: the first call that meets a black hole and the trial claimed per
/// cooldown step can still exceed the budget, flagged `embedder slow`; every other call costs the
/// next URL alone. Whoever changes those numbers revisits this one.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// One URL of the list and the label it is logged under (`host:port`, never the URL itself: it
/// may carry a query credential).
struct Entry {
    url: String,
    label: String,
}

/// What an attempt on a URL was when it began.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The URL was up.
    Normal,
    /// The URL was due: this call claimed its retry.
    Trial,
    /// The URL was still cooling: asked only because every other URL failed.
    LastResort,
}

#[derive(Clone, Copy, Debug, Default)]
struct Health {
    failures: u32,
    /// `None` while the URL is up; else when it is next due.
    retry_at: Option<Instant>,
    epoch: u64,
}

/// The per-URL state of a list, pure: every method takes `now`.
#[derive(Debug)]
struct State(Vec<Health>);

impl State {
    fn new(len: usize) -> Self {
        Self(vec![Health::default(); len])
    }

    /// The URLs that are up or due, in list order, then the cooling ones, in list order.
    fn order(&self, now: Instant) -> Vec<usize> {
        let ready = |h: &Health| h.retry_at.is_none_or(|at| at <= now);
        let (first, rest): (Vec<usize>, Vec<usize>) =
            (0..self.0.len()).partition(|&i| ready(&self.0[i]));
        first.into_iter().chain(rest).collect()
    }

    /// Start an attempt on URL `i`: its kind and the `epoch` it saw. A due URL is claimed.
    fn begin(&mut self, i: usize, now: Instant) -> (Kind, u64) {
        let h = &mut self.0[i];
        let kind = match h.retry_at {
            None => Kind::Normal,
            Some(at) if at <= now => {
                h.retry_at = now.checked_add(Backoff::DEFAULT.delay(h.failures));
                Kind::Trial
            }
            Some(_) => Kind::LastResort,
        };
        (kind, h.epoch)
    }

    /// The next URL a call that has tried `tried` should ask, with its kind and epoch: the best of
    /// the others by the order of this instant, claimed under the same lock, so a URL another call
    /// claimed meanwhile is ordered last for this one too.
    fn next(&mut self, tried: &[bool], now: Instant) -> Option<(usize, Kind, u64)> {
        let i = self.order(now).into_iter().find(|&i| !tried[i])?;
        let (kind, epoch) = self.begin(i, now);
        Some((i, kind, epoch))
    }

    /// URL `i` answered: its state clears. True when it was down.
    fn answered(&mut self, i: usize) -> bool {
        let h = &mut self.0[i];
        let was_down = h.retry_at.is_some();
        h.failures = 0;
        h.retry_at = None;
        h.epoch += 1;
        was_down
    }

    /// An attempt of `kind` that saw `epoch` failed. True when this took the URL from up to down.
    fn failed(&mut self, i: usize, kind: Kind, epoch: u64, now: Instant) -> bool {
        let h = &mut self.0[i];
        if kind == Kind::LastResort || h.epoch != epoch {
            return false;
        }
        let was_up = h.retry_at.is_none();
        h.failures = if kind == Kind::Normal {
            1
        } else {
            h.failures.saturating_add(1)
        };
        h.retry_at = now.checked_add(Backoff::DEFAULT.delay(h.failures));
        h.epoch += 1;
        was_up
    }
}

/// How much a failure asks of a retry: when every URL fails, the call returns the highest.
///
/// A rejected key needs an operator (3); an answer with no vector proves something answered (2);
/// no answer means the input may have arrived (1); no connection at all is the least (0).
const fn rank(error: &MemoryError) -> u8 {
    match error {
        MemoryError::Embedder(EmbedderError::KeyRejected(_)) => 3,
        MemoryError::Embedder(EmbedderError::NoAnswer(_)) => 1,
        MemoryError::Embedder(EmbedderError::Unreachable(_)) => 0,
        _ => 2,
    }
}

/// The ordered URLs of one embedder and their health.
pub struct Failover {
    entries: Vec<Entry>,
    state: Mutex<State>,
}

impl Failover {
    /// One URL, as `new` takes it: no validation, no state to speak of.
    pub fn single(url: String) -> Self {
        Self {
            entries: vec![Entry {
                url,
                label: String::new(),
            }],
            state: Mutex::new(State::new(1)),
        }
    }

    /// An ordered list; every URL must be an absolute `http` or `https` URL with a host and no
    /// two may be the same URL. A refusal names the position, never the URL.
    pub fn new(urls: Vec<String>) -> Result<Self, MemoryError> {
        let mut parsed: Vec<reqwest::Url> = Vec::with_capacity(urls.len());
        for (i, url) in urls.iter().enumerate() {
            let ok = reqwest::Url::parse(url)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some());
            let Some(ok) = ok else {
                return Err(MemoryError::Internal(format!(
                    "embedder URL {} is not an http or https URL with a host",
                    i + 1
                )));
            };
            if let Some(j) = parsed.iter().position(|seen| *seen == ok) {
                return Err(MemoryError::Internal(format!(
                    "embedder URLs {} and {} are the same",
                    j + 1,
                    i + 1
                )));
            }
            parsed.push(ok);
        }
        let entries: Vec<Entry> = urls
            .into_iter()
            .zip(&parsed)
            .map(|(url, parsed)| Entry {
                url,
                label: format!(
                    "{}:{}",
                    parsed.host_str().unwrap_or_default(),
                    parsed.port_or_known_default().unwrap_or_default()
                ),
            })
            .collect();
        let len = entries.len();
        Ok(Self {
            entries,
            state: Mutex::new(State::new(len)),
        })
    }

    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// The first URL: where the list leads while every URL is up.
    pub fn primary(&self) -> &str {
        self.entries.first().map_or("", |e| e.url.as_str())
    }

    /// Every URL, in the order given.
    pub fn urls(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.url.as_str())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every update is a plain assignment: a poisoned lock still holds a consistent state.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `attempt` against the URLs in health order until one answers.
    ///
    /// # Errors
    ///
    /// The answer's own [`EmbedderError::InputRejected`], or, when every URL failed, the failure
    /// that asks the most of a retry (see [`rank`]), unchanged. With a `deadline`, no URL is
    /// claimed once it has passed, a failure that arrives at or after it blames no URL, and a call
    /// no URL answered returns [`EmbedderError::NoAnswer`].
    pub fn run<T>(
        &self,
        deadline: Option<Instant>,
        attempt: impl FnMut(&str) -> Result<T, MemoryError>,
    ) -> Result<T, MemoryError> {
        self.run_at(Instant::now, deadline, attempt)
    }

    fn run_at<T>(
        &self,
        now: impl Fn() -> Instant,
        deadline: Option<Instant>,
        mut attempt: impl FnMut(&str) -> Result<T, MemoryError>,
    ) -> Result<T, MemoryError> {
        if let [only] = self.entries.as_slice() {
            if deadline.is_some_and(|d| now() >= d) {
                return Err(EmbedderError::NoAnswer("no answer by the deadline".into()).into());
            }
            return attempt(&only.url);
        }
        let mut tried = vec![false; self.entries.len()];
        let mut worst: Option<(u8, MemoryError)> = None;
        loop {
            // A statement of its own: the lock is never held across the attempt.
            let at = now();
            if deadline.is_some_and(|d| at >= d) {
                break;
            }
            let step = self.lock().next(&tried, at);
            let Some((i, kind, epoch)) = step else { break };
            tried[i] = true;
            let result = attempt(&self.entries[i].url);
            match result {
                Ok(value) => {
                    self.answer(i);
                    return Ok(value);
                }
                Err(e @ MemoryError::Embedder(EmbedderError::InputRejected(_))) => {
                    self.answer(i);
                    return Err(e);
                }
                Err(e) => {
                    let now = now(); // the instant the failure arrived
                    if deadline.is_some_and(|d| now >= d) {
                        // The caller's deadline cut it, not the URL: keep it as a worst candidate.
                        let r = rank(&e);
                        if worst.as_ref().is_none_or(|(best, _)| r > *best) {
                            worst = Some((r, e));
                        }
                        break;
                    }
                    let went_down = self.lock().failed(i, kind, epoch, now);
                    if went_down {
                        tracing::warn!(
                            entry = i + 1,
                            of = self.entries.len(),
                            host = %self.entries[i].label,
                            error = %e,
                            "an embedder URL failed; it is tried after the others until it answers again"
                        );
                    }
                    let r = rank(&e);
                    if worst.as_ref().is_none_or(|(best, _)| r > *best) {
                        worst = Some((r, e));
                    }
                }
            }
        }
        match worst {
            Some((_, e)) => Err(e),
            None if deadline.is_some() => {
                Err(EmbedderError::NoAnswer("no answer by the deadline".into()).into())
            }
            None => Err(MemoryError::Internal("the embedder list is empty".into())),
        }
    }

    fn answer(&self, i: usize) {
        if self.lock().answered(i) {
            tracing::warn!(
                entry = i + 1,
                of = self.entries.len(),
                host = %self.entries[i].label,
                "an embedder URL answers again"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::Duration;

    use super::*;

    fn secs(base: Instant, s: u64) -> Instant {
        base + Duration::from_secs(s)
    }

    fn down(msg: &str) -> MemoryError {
        EmbedderError::Unreachable(msg.into()).into()
    }

    #[test]
    fn order_follows_list_order_while_every_url_is_up() {
        let s = State::new(3);
        assert_eq!(s.order(Instant::now()), vec![0, 1, 2]);
    }

    #[test]
    fn a_failed_url_goes_last_until_its_cooldown_ends() {
        let t0 = Instant::now();
        let mut s = State::new(3);
        let (kind, epoch) = s.begin(0, t0);
        assert_eq!(kind, Kind::Normal);
        assert!(s.failed(0, kind, epoch, t0), "up to down is reported once");
        assert_eq!(s.order(t0), vec![1, 2, 0]);
        assert_eq!(s.order(t0 + Duration::from_millis(999)), vec![1, 2, 0]);
        assert_eq!(s.order(secs(t0, 1)), vec![0, 1, 2], "due again at the step");
    }

    #[test]
    fn a_due_url_is_given_to_one_call_only() {
        let t0 = Instant::now();
        let mut s = State::new(2);
        let (k, g) = s.begin(0, t0);
        s.failed(0, k, g, t0);
        let (first, _) = s.begin(0, secs(t0, 1));
        let (second, _) = s.begin(0, secs(t0, 1));
        assert_eq!((first, second), (Kind::Trial, Kind::LastResort));
        assert_eq!(s.order(secs(t0, 1)), vec![1, 0], "the claim orders it last");
    }

    #[test]
    fn the_next_url_is_chosen_under_the_claim() {
        let t0 = Instant::now();
        let mut s = State::new(3);
        let (k, e) = s.begin(0, t0);
        s.failed(0, k, e, t0);
        // Two calls meet the due first URL: one claims its trial, the other is sent to the
        // URLs that are up first, though both asked at the same instant.
        let due = secs(t0, 1);
        let mut one = [false; 3];
        let mut two = [false; 3];
        assert_eq!(
            s.next(&one, due).map(|(i, k, _)| (i, k)),
            Some((0, Kind::Trial))
        );
        assert_eq!(
            s.next(&two, due).map(|(i, k, _)| (i, k)),
            Some((1, Kind::Normal))
        );
        // Each then asks every URL once, the cooling one last.
        one[0] = true;
        two[1] = true;
        assert_eq!(s.next(&one, due).map(|(i, _, _)| i), Some(1));
        assert_eq!(
            s.next(&two, due).map(|(i, k, _)| (i, k)),
            Some((2, Kind::Normal))
        );
        two[2] = true;
        assert_eq!(
            s.next(&two, due).map(|(i, k, _)| (i, k)),
            Some((0, Kind::LastResort))
        );
    }

    #[test]
    fn a_trial_that_outlives_its_step_can_be_claimed_again() {
        let t0 = Instant::now();
        let mut s = State::new(2);
        let (k, g) = s.begin(0, t0);
        s.failed(0, k, g, t0);
        assert_eq!(s.begin(0, secs(t0, 1)).0, Kind::Trial);
        // The claim pushed it out one step (failures is 1: delay 1 s); the trial is still running.
        assert_eq!(s.begin(0, secs(t0, 2)).0, Kind::Trial);
    }

    #[test]
    fn failures_back_off_one_second_doubling_to_sixty() {
        let mut now = Instant::now();
        let mut s = State::new(2);
        let (k, g) = s.begin(0, now);
        s.failed(0, k, g, now);
        let mut steps = vec![];
        for _ in 0..7 {
            let at = s.0[0].retry_at.unwrap_or(now);
            steps.push(at.duration_since(now).as_secs());
            now = at;
            let (k, g) = s.begin(0, now);
            assert_eq!(k, Kind::Trial);
            s.failed(0, k, g, now);
        }
        assert_eq!(steps, [1, 2, 4, 8, 16, 32, 60]);
        let at = s.0[0].retry_at.unwrap_or(now);
        assert_eq!(at.duration_since(now).as_secs(), 60, "capped");
    }

    #[test]
    fn a_last_resort_failure_keeps_the_schedule() {
        let t0 = Instant::now();
        let mut s = State::new(2);
        let (k, g) = s.begin(0, t0);
        s.failed(0, k, g, t0);
        let before = s.0[0].retry_at;
        let (kind, epoch) = s.begin(0, t0);
        assert_eq!(kind, Kind::LastResort);
        assert!(!s.failed(0, kind, epoch, secs(t0, 5)));
        assert_eq!(s.0[0].retry_at, before);
        assert_eq!(s.0[0].failures, 1);
    }

    #[test]
    fn an_answer_clears_the_state() {
        let t0 = Instant::now();
        let mut s = State::new(2);
        let (k, g) = s.begin(0, t0);
        s.failed(0, k, g, t0);
        assert!(s.answered(0), "a down URL answering is reported");
        assert!(s.0[0].retry_at.is_none() && s.0[0].failures == 0);
        assert!(!s.answered(0), "an up URL answering is not");
    }

    #[test]
    fn a_failure_from_an_attempt_older_than_a_state_change_is_ignored() {
        let t0 = Instant::now();
        // Two NORMAL attempts begin while the URL is up; the first to fail applies, the other is stale.
        let mut s = State::new(2);
        let (ka, ea) = s.begin(0, t0);
        let (kb, eb) = s.begin(0, t0);
        assert!(s.failed(0, ka, ea, secs(t0, 1)));
        let after_first = s.0[0].retry_at;
        assert!(
            !s.failed(0, kb, eb, secs(t0, 9)),
            "stale: a newer failure intervened"
        );
        assert_eq!(s.0[0].retry_at, after_first);
        // An answer makes an older attempt's failure stale too.
        let mut s = State::new(2);
        let (k, g) = s.begin(0, t0);
        s.answered(0);
        assert!(!s.failed(0, k, g, t0), "stale: the URL answered since");
        assert!(s.0[0].retry_at.is_none());
    }

    #[test]
    fn overlapping_failed_trials_still_advance_the_backoff() {
        let t0 = Instant::now();
        let mut s = State::new(2);
        let (k, g) = s.begin(0, t0);
        s.failed(0, k, g, t0); // failures 1, due at +1 s
        // Trials A and B are claimed one step apart; each outlives its step.
        let (ka, ea) = s.begin(0, secs(t0, 1));
        let (kb, eb) = s.begin(0, secs(t0, 2));
        assert_eq!((ka, kb), (Kind::Trial, Kind::Trial));
        assert_eq!(ea, eb, "claims do not bump epoch");
        s.failed(0, ka, ea, secs(t0, 3));
        assert_eq!(s.0[0].failures, 2, "A applies and doubles the cooldown");
        s.failed(0, kb, eb, secs(t0, 4));
        assert_eq!(s.0[0].failures, 2, "B is stale");
        // A later trial fails to the next step: sustained claims still reach 60 s.
        let mut now = secs(t0, 4);
        for _ in 0..6 {
            now = s.0[0].retry_at.unwrap_or(now);
            let (k, g) = s.begin(0, now);
            s.failed(0, k, g, now);
        }
        let at = s.0[0].retry_at.unwrap_or(now);
        assert_eq!(at.duration_since(now).as_secs(), 60);
    }

    #[test]
    fn with_every_url_cooling_a_call_still_asks_them_all() {
        let t0 = Instant::now();
        let f = Failover::new(vec!["http://a.test/e".into(), "http://b.test/e".into()]).unwrap();
        let asked = std::cell::RefCell::new(vec![]);
        let clock = Cell::new(t0);
        let run = |_: &str| -> Result<(), MemoryError> { Err(down("x")) };
        let _ = f.run_at(
            || clock.get(),
            None,
            |u| {
                asked.borrow_mut().push(u.to_owned());
                run(u)
            },
        );
        asked.borrow_mut().clear();
        // Both are cooling now (inside the first step): a call still asks both.
        let _ = f.run_at(
            || clock.get(),
            None,
            |u| {
                asked.borrow_mut().push(u.to_owned());
                run(u)
            },
        );
        assert_eq!(asked.borrow().len(), 2);
    }

    #[test]
    fn an_input_rejection_clears_a_cooling_url() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let f = Failover::new(vec!["http://a.test/e".into(), "http://b.test/e".into()]).unwrap();
        let asked = std::cell::RefCell::new(vec![]);
        let script = |url: &str, reject_a: bool| -> Result<(), MemoryError> {
            asked.borrow_mut().push(url.to_owned());
            if url.contains("a.test") {
                if reject_a {
                    Err(EmbedderError::InputRejected("too long".into()).into())
                } else {
                    Err(down("a is down"))
                }
            } else {
                Ok(())
            }
        };
        f.run_at(|| clock.get(), None, |u| script(u, false))
            .unwrap();
        clock.set(secs(t0, 1)); // a is due: the call's trial gets a 400, which is an answer
        let err = f
            .run_at(|| clock.get(), None, |u| script(u, true))
            .unwrap_err();
        assert!(matches!(
            err,
            MemoryError::Embedder(EmbedderError::InputRejected(_))
        ));
        asked.borrow_mut().clear();
        f.run_at(|| clock.get(), None, |u| script(u, true))
            .unwrap_err();
        assert_eq!(
            asked.borrow().first().map(String::as_str),
            Some("http://a.test/e"),
            "a leads again"
        );
    }

    #[test]
    fn rank_orders_the_errors_that_ask_most_of_a_retry() {
        let key: MemoryError = EmbedderError::KeyRejected("k".into()).into();
        let failed: MemoryError = EmbedderError::Failed("f".into()).into();
        let width = MemoryError::EmbeddingDimension {
            expected: 4,
            actual: 3,
        };
        let none: MemoryError = EmbedderError::NoAnswer("n".into()).into();
        let refused = down("r");
        assert_eq!(
            [&key, &failed, &width, &none, &refused].map(rank),
            [3, 2, 2, 1, 0]
        );
    }

    #[test]
    fn the_error_that_asks_most_wins_and_ties_go_to_the_earliest() {
        let f = Failover::new(vec![
            "http://a.test/e".into(),
            "http://b.test/e".into(),
            "http://c.test/e".into(),
        ])
        .unwrap();
        let err = f
            .run_at(Instant::now, None, |u| {
                Err::<(), _>(if u.contains("b.test") {
                    EmbedderError::KeyRejected("b".into()).into()
                } else if u.contains("a.test") {
                    EmbedderError::Failed("a".into()).into()
                } else {
                    EmbedderError::Failed("c".into()).into()
                })
            })
            .unwrap_err();
        assert!(matches!(err, MemoryError::Embedder(EmbedderError::KeyRejected(m)) if m == "b"));
        let err = f
            .run_at(Instant::now, None, |u| {
                Err::<(), _>(EmbedderError::Failed(u.to_owned()).into())
            })
            .unwrap_err();
        // Every URL fails alike: the tie goes to the earliest attempt, a.
        assert!(
            matches!(err, MemoryError::Embedder(EmbedderError::Failed(m)) if m.contains("a.test")),
        );
    }

    #[test]
    fn a_deadline_stops_the_list_and_blames_no_url() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let f = Failover::new(vec!["http://a.test/e".into(), "http://b.test/e".into()]).unwrap();
        let deadline = secs(t0, 1);
        let asked = std::cell::RefCell::new(vec![]);
        let err = f
            .run_at(
                || clock.get(),
                Some(deadline),
                |u| {
                    asked.borrow_mut().push(u.to_owned());
                    clock.set(secs(t0, 2)); // the attempt outlived the deadline and failed
                    Err::<(), _>(EmbedderError::NoAnswer("slow".into()).into())
                },
            )
            .unwrap_err();
        assert_eq!(asked.borrow().len(), 1, "exactly one attempt");
        assert!(matches!(
            err,
            MemoryError::Embedder(EmbedderError::NoAnswer(_))
        ));
        // The failure was the caller's deadline's, not the URL's: a stays up and leads.
        assert_eq!(f.lock().order(secs(t0, 2)), vec![0, 1]);
    }

    #[test]
    fn a_failure_before_the_deadline_still_fails_over() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let f = Failover::new(vec!["http://a.test/e".into(), "http://b.test/e".into()]).unwrap();
        let deadline = secs(t0, 1);
        f.run_at(
            || clock.get(),
            Some(deadline),
            |u| {
                if u.contains("a.test") {
                    clock.set(t0 + Duration::from_millis(500)); // the deadline is not yet passed
                    Err(down("a is down"))
                } else {
                    Ok(())
                }
            },
        )
        .expect("the second URL answers before the deadline");
    }

    #[test]
    fn a_bad_url_list_is_refused_by_position() {
        for (urls, says) in [
            (
                vec!["http://a.test/e", "ftp://b.test/e?key=url-secret"],
                "URL 2 is not",
            ),
            (vec!["http://a.test/e", ""], "URL 2 is not"),
            (vec!["not a url", "http://a.test/e"], "URL 1 is not"),
            (
                vec![
                    "http://a.test/e?key=url-secret",
                    "http://a.test/e?key=url-secret",
                ],
                "URLs 1 and 2 are the same",
            ),
            (
                vec!["http://a.test:80/e", "http://a.test/e"],
                "URLs 1 and 2 are the same",
            ),
        ] {
            let err = Failover::new(urls.into_iter().map(String::from).collect())
                .err()
                .expect("refused");
            let text = err.to_string();
            assert!(text.contains(says), "{text}");
            assert!(!text.contains("url-secret"), "{text}");
        }
        assert!(Failover::new(vec!["http://[::1]:8080/e".into()]).is_ok());
    }
}
