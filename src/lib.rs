//! breaker — pure Rust circuit breaker.
//! Closed → Open → Half-Open. Zero dependencies.
//!
//! ## Thread safety
//!
//! `Breaker` is intentionally single-threaded (`&mut self`).  
//! For multi-threaded use either:
//! - wrap it in `std::sync::Mutex` / `RwLock`, or
//! - use the provided [`SyncBreaker`] which does that for you.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Circuit state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Closed,
    Open,
    HalfOpen,
}

/// Live counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub total_calls: u64,
    pub successes: u64,
    pub failures: u64,
    pub times_opened: u64,
    pub rejected: u64,
}

/// Configuration for the breaker.
#[derive(Debug, Clone)]
pub struct Config {
    /// Consecutive failures that trip the breaker into Open.
    pub failure_threshold: u32,
    /// Consecutive successes in Half-Open required to close.
    pub success_threshold: u32,
    /// How long the circuit stays Open before becoming Half-Open.
    pub open_duration: Duration,
    /// Maximum number of probe calls allowed while in Half-Open.
    /// Prevents a thundering herd when the circuit first opens for probes.
    pub half_open_max_calls: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            success_threshold: 2,
            open_duration: Duration::from_secs(30),
            half_open_max_calls: 1,
        }
    }
}

impl Config {
    pub fn new(failure_threshold: u32, success_threshold: u32, open_duration: Duration) -> Self {
        Self {
            failure_threshold,
            success_threshold,
            open_duration,
            half_open_max_calls: 1,
        }
    }

    pub fn with_half_open_max_calls(mut self, max: u32) -> Self {
        self.half_open_max_calls = max.max(1);
        self
    }
}

/// Circuit breaker (single-threaded).
///
/// Requires exclusive `&mut self` access. For concurrent use see [`SyncBreaker`].
#[derive(Debug)]
pub struct Breaker {
    config: Config,
    state: State,
    failure_count: u32,
    success_count: u32,
    /// Number of calls currently allowed / in-flight while Half-Open.
    half_open_inflight: u32,
    opened_at: Option<Instant>,
    generation: u64,
    stats: Stats,
}

impl Breaker {
    pub fn new(mut config: Config) -> Self {
        config.failure_threshold = config.failure_threshold.max(1);
        config.success_threshold = config.success_threshold.max(1);
        config.half_open_max_calls = config.half_open_max_calls.max(1);
        Self {
            config,
            state: State::Closed,
            failure_count: 0,
            success_count: 0,
            half_open_inflight: 0,
            opened_at: None,
            generation: 0,
            stats: Stats::default(),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(Config::default())
    }

    /// Returns `true` if the call is allowed to proceed.
    pub fn allow(&mut self) -> bool {
        self.allow_with_generation().is_some()
    }

    fn allow_with_generation(&mut self) -> Option<u64> {
        self.maybe_transition();
        let allowed = match self.state {
            State::Closed => true,
            State::Open => false,
            State::HalfOpen => {
                if self.success_count >= self.config.success_threshold {
                    // Stop admitting new probes once enough successes have
                    // arrived; wait for already admitted probes to finish.
                    false
                } else if self.half_open_inflight < self.config.half_open_max_calls {
                    self.half_open_inflight += 1;
                    true
                } else {
                    false
                }
            }
        };
        if allowed {
            self.stats.total_calls = self.stats.total_calls.saturating_add(1);
            Some(self.generation)
        } else {
            self.stats.rejected = self.stats.rejected.saturating_add(1);
            None
        }
    }

    /// Record a successful call. For overlapping calls, prefer SyncBreaker::call
    /// so each completion is associated with the generation that admitted it.
    pub fn on_success(&mut self) {
        self.complete_success(self.generation);
    }

    fn complete_success(&mut self, generation: u64) {
        self.stats.successes = self.stats.successes.saturating_add(1);
        if generation != self.generation {
            return;
        }
        match self.state {
            State::Closed => self.failure_count = 0,
            State::HalfOpen => {
                if self.half_open_inflight == 0 {
                    return;
                }
                self.half_open_inflight -= 1;
                self.success_count = self.success_count.saturating_add(1);
                if self.success_count >= self.config.success_threshold
                    && self.half_open_inflight == 0
                {
                    self.transition_to_closed();
                }
            }
            State::Open => {}
        }
    }

    /// Record a failed call. For overlapping calls, prefer SyncBreaker::call
    /// so each completion is associated with the generation that admitted it.
    pub fn on_failure(&mut self) {
        self.complete_failure(self.generation);
    }

    fn complete_failure(&mut self, generation: u64) {
        self.stats.failures = self.stats.failures.saturating_add(1);
        if generation != self.generation {
            return;
        }
        match self.state {
            State::Closed => {
                self.failure_count = self.failure_count.saturating_add(1);
                if self.failure_count >= self.config.failure_threshold {
                    self.transition_to_open();
                }
            }
            State::HalfOpen => {
                if self.half_open_inflight == 0 {
                    return;
                }
                self.transition_to_open();
            }
            State::Open => {}
        }
    }

    /// Convenience wrapper: check state, run the closure, update counters.
    ///
    /// Returns `None` when the circuit is open (call was rejected).
    /// Returns `Some(result)` otherwise.
    pub fn call<T, E>(&mut self, f: impl FnOnce() -> Result<T, E>) -> Option<Result<T, E>> {
        let generation = self.allow_with_generation()?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(Ok(value)) => {
                self.complete_success(generation);
                Some(Ok(value))
            }
            Ok(Err(error)) => {
                self.complete_failure(generation);
                Some(Err(error))
            }
            Err(payload) => {
                self.complete_failure(generation);
                std::panic::resume_unwind(payload)
            }
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Force the circuit back to Closed.
    pub fn reset(&mut self) {
        self.transition_to_closed();
    }

    fn maybe_transition(&mut self) {
        if self.state == State::Open {
            if let Some(opened) = self.opened_at {
                if opened.elapsed() >= self.config.open_duration {
                    self.transition_to_half_open();
                }
            }
        }
    }

    fn transition_to_open(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.state = State::Open;
        self.opened_at = Some(Instant::now());
        self.failure_count = 0;
        self.success_count = 0;
        self.half_open_inflight = 0;
        self.stats.times_opened = self.stats.times_opened.saturating_add(1);
    }

    fn transition_to_half_open(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.state = State::HalfOpen;
        self.success_count = 0;
        self.failure_count = 0;
        self.half_open_inflight = 0;
        self.opened_at = None;
    }

    fn transition_to_closed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.state = State::Closed;
        self.failure_count = 0;
        self.success_count = 0;
        self.half_open_inflight = 0;
        self.opened_at = None;
    }
}

// ─────────────────────────────────────────────────────────────
// Thread-safe wrapper
// ─────────────────────────────────────────────────────────────

/// Thread-safe circuit breaker.
///
/// Wraps [`Breaker`] in a `Mutex`. All methods take `&self`.
#[derive(Debug)]
pub struct SyncBreaker {
    inner: Mutex<Breaker>,
}

impl SyncBreaker {
    pub fn new(config: Config) -> Self {
        Self {
            inner: Mutex::new(Breaker::new(config)),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(Config::default())
    }

    fn lock(&self) -> MutexGuard<'_, Breaker> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Low-level admission check for non-overlapping manual calls.
    ///
    /// Use call() when requests may overlap so completions retain their admission generation.
    pub fn allow(&self) -> bool {
        self.lock().allow()
    }

    /// Complete a manually admitted, non-overlapping call.
    pub fn on_success(&self) {
        self.lock().on_success()
    }

    /// Complete a manually admitted, non-overlapping call.
    pub fn on_failure(&self) {
        self.lock().on_failure()
    }

    pub fn call<T, E>(&self, f: impl FnOnce() -> Result<T, E>) -> Option<Result<T, E>> {
        // Do not hold the mutex while user code runs. The generation token
        // prevents a late completion from an older state changing a new one.
        let generation = self.lock().allow_with_generation()?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(result) => {
                let mut inner = self.lock();
                match &result {
                    Ok(_) => inner.complete_success(generation),
                    Err(_) => inner.complete_failure(generation),
                }
                Some(result)
            }
            Err(payload) => {
                self.lock().complete_failure(generation);
                std::panic::resume_unwind(payload)
            }
        }
    }

    pub fn state(&self) -> State {
        self.lock().state()
    }

    pub fn stats(&self) -> Stats {
        self.lock().stats()
    }

    pub fn reset(&self) {
        self.lock().reset()
    }
}

// ─────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn starts_closed() {
        let cb = Breaker::with_defaults();
        assert_eq!(cb.state(), State::Closed);
        assert_eq!(cb.stats().total_calls, 0);
    }

    #[test]
    fn opens_after_threshold() {
        let mut cb = Breaker::new(Config::new(3, 1, Duration::from_secs(60)));

        assert!(cb.allow());
        cb.on_failure();
        assert!(cb.allow());
        cb.on_failure();
        assert!(cb.allow());
        cb.on_failure();

        assert_eq!(cb.state(), State::Open);
        assert!(!cb.allow());
        assert_eq!(cb.stats().times_opened, 1);
        assert_eq!(cb.stats().failures, 3);
        assert!(cb.stats().rejected >= 1);
    }

    #[test]
    fn success_resets_failure_count() {
        let mut cb = Breaker::new(Config::new(3, 1, Duration::from_secs(60)));

        cb.on_failure();
        cb.on_failure();
        cb.on_success();
        cb.on_failure();
        cb.on_failure();
        assert_eq!(cb.state(), State::Closed);
        cb.on_failure();
        assert_eq!(cb.state(), State::Open);
    }

    #[test]
    fn half_open_then_close() {
        let mut cb =
            Breaker::new(Config::new(2, 2, Duration::from_millis(40)).with_half_open_max_calls(2));

        cb.on_failure();
        cb.on_failure();
        assert_eq!(cb.state(), State::Open);

        thread::sleep(Duration::from_millis(50));
        assert!(cb.allow());
        assert_eq!(cb.state(), State::HalfOpen);
        assert!(cb.allow());

        cb.on_success();
        assert_eq!(cb.state(), State::HalfOpen);
        cb.on_success();
        assert_eq!(cb.state(), State::Closed);
    }

    #[test]
    fn half_open_max_calls_respected() {
        let mut cb =
            Breaker::new(Config::new(1, 3, Duration::from_millis(20)).with_half_open_max_calls(1));

        cb.on_failure();
        assert_eq!(cb.state(), State::Open);

        thread::sleep(Duration::from_millis(30));

        // first probe allowed
        assert!(cb.allow());
        assert_eq!(cb.state(), State::HalfOpen);

        // second probe rejected because half_open_max_calls = 1
        assert!(!cb.allow());
        assert_eq!(cb.stats().rejected, 1);
    }

    #[test]
    fn half_open_failure_reopens() {
        let mut cb = Breaker::new(Config::new(1, 2, Duration::from_millis(30)));

        cb.on_failure();
        assert_eq!(cb.state(), State::Open);

        thread::sleep(Duration::from_millis(40));
        assert!(cb.allow());
        assert_eq!(cb.state(), State::HalfOpen);

        cb.on_failure();
        assert_eq!(cb.state(), State::Open);
        assert!(!cb.allow());
        assert_eq!(cb.stats().times_opened, 2);
    }

    #[test]
    fn call_helper_success() {
        let mut cb = Breaker::with_defaults();
        let result = cb.call(|| Ok::<_, ()>(42));
        assert_eq!(result, Some(Ok(42)));
        assert_eq!(cb.stats().successes, 1);
    }

    #[test]
    fn call_helper_failure() {
        let mut cb = Breaker::new(Config::new(1, 1, Duration::from_secs(60)));
        let result = cb.call(|| Err::<(), _>("boom"));
        assert_eq!(result, Some(Err("boom")));
        assert_eq!(cb.state(), State::Open);

        // now rejected
        let rejected = cb.call(|| Ok::<_, ()>(1));
        assert_eq!(rejected, None);
    }

    #[test]
    fn reset_works() {
        let mut cb = Breaker::new(Config::new(1, 1, Duration::from_secs(60)));
        cb.on_failure();
        assert_eq!(cb.state(), State::Open);
        cb.reset();
        assert_eq!(cb.state(), State::Closed);
        assert!(cb.allow());
    }

    #[test]
    fn sync_call_does_not_hold_mutex_while_user_code_runs() {
        use std::sync::{mpsc, Arc};
        use std::time::Duration;

        let breaker = Arc::new(SyncBreaker::new(
            Config::new(1, 2, Duration::ZERO).with_half_open_max_calls(2),
        ));
        breaker.on_failure();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let first_breaker = Arc::clone(&breaker);
        let first_started = started_tx.clone();
        let first = thread::spawn(move || {
            first_breaker.call(|| {
                first_started.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok::<_, ()>(())
            })
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let second_breaker = Arc::clone(&breaker);
        let second = thread::spawn(move || {
            second_breaker.call(|| {
                started_tx.send(()).unwrap();
                Ok::<_, ()>(())
            })
        });
        let second_started_while_first_running =
            started_rx.recv_timeout(Duration::from_millis(500)).is_ok();

        release_tx.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Some(Ok(())));
        assert_eq!(second.join().unwrap(), Some(Ok(())));
        assert!(second_started_while_first_running);
        assert_eq!(breaker.state(), State::Closed);
    }

    #[test]
    fn panic_releases_half_open_probe_permit() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let breaker =
            SyncBreaker::new(Config::new(1, 1, Duration::ZERO).with_half_open_max_calls(1));
        breaker.on_failure();
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            breaker.call(|| -> Result<(), ()> { panic!("probe panic") })
        }));
        assert!(panicked.is_err());
        assert_eq!(breaker.state(), State::Open);
        assert_eq!(breaker.stats().failures, 2);
    }

    #[test]
    fn zero_thresholds_are_normalized_to_one() {
        let mut config = Config::new(0, 0, Duration::from_secs(60));
        config.half_open_max_calls = 0;
        let mut breaker = Breaker::new(config);
        assert!(breaker.allow());
        breaker.on_failure();
        assert_eq!(breaker.state(), State::Open);
        assert!(!breaker.allow());
    }

    #[test]
    fn late_success_from_a_pre_open_call_cannot_close_the_circuit() {
        use std::sync::{mpsc, Arc};
        let breaker = Arc::new(SyncBreaker::new(Config::new(1, 1, Duration::ZERO)));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let first_breaker = Arc::clone(&breaker);
        let first = thread::spawn(move || {
            first_breaker.call(|| {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok::<_, ()>(())
            })
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        assert_eq!(
            breaker.call(|| Err::<(), _>("failure")),
            Some(Err("failure"))
        );
        assert_eq!(breaker.state(), State::Open);
        release_tx.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Some(Ok(())));
        assert_eq!(breaker.state(), State::Open);
    }

    #[test]
    fn half_open_failure_reopens_even_after_success_threshold_is_reached() {
        use std::sync::{mpsc, Arc};

        let breaker = Arc::new(SyncBreaker::new(
            Config::new(1, 1, Duration::ZERO).with_half_open_max_calls(2),
        ));
        breaker.on_failure();
        assert_eq!(breaker.state(), State::Open);

        let (started_tx, started_rx) = mpsc::channel();
        let (success_release_tx, success_release_rx) = mpsc::channel();
        let (failure_release_tx, failure_release_rx) = mpsc::channel();

        let success_breaker = Arc::clone(&breaker);
        let success_started_tx = started_tx.clone();
        let success = thread::spawn(move || {
            success_breaker.call(|| {
                success_started_tx.send("success").unwrap();
                success_release_rx
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
                Ok::<_, ()>(())
            })
        });
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "success"
        );

        let failure_breaker = Arc::clone(&breaker);
        let failure = thread::spawn(move || {
            failure_breaker.call(|| {
                started_tx.send("failure").unwrap();
                failure_release_rx
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
                Err::<(), _>(())
            })
        });
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "failure"
        );

        success_release_tx.send(()).unwrap();
        assert_eq!(success.join().unwrap(), Some(Ok(())));
        assert_eq!(breaker.state(), State::HalfOpen);
        assert!(!breaker.allow(), "no new probe after success threshold");

        failure_release_tx.send(()).unwrap();
        assert_eq!(failure.join().unwrap(), Some(Err(())));
        assert_eq!(breaker.state(), State::Open);
        assert_eq!(breaker.stats().times_opened, 2);
    }

    #[test]
    fn stale_success_cannot_consume_a_new_half_open_probe() {
        use std::sync::{mpsc, Arc};

        let breaker = Arc::new(SyncBreaker::new(Config::new(
            1,
            1,
            Duration::from_millis(20),
        )));
        let (old_started_tx, old_started_rx) = mpsc::channel();
        let (old_release_tx, old_release_rx) = mpsc::channel();

        let old_breaker = Arc::clone(&breaker);
        let old_call = thread::spawn(move || {
            old_breaker.call(|| {
                old_started_tx.send(()).unwrap();
                old_release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok::<_, ()>(())
            })
        });
        old_started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        assert_eq!(
            breaker.call(|| Err::<(), _>("failure")),
            Some(Err("failure"))
        );
        assert_eq!(breaker.state(), State::Open);
        thread::sleep(Duration::from_millis(30));

        let (probe_started_tx, probe_started_rx) = mpsc::channel();
        let (probe_release_tx, probe_release_rx) = mpsc::channel();
        let probe_breaker = Arc::clone(&breaker);
        let probe = thread::spawn(move || {
            probe_breaker.call(|| {
                probe_started_tx.send(()).unwrap();
                probe_release_rx
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
                Ok::<_, ()>(())
            })
        });
        probe_started_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert_eq!(breaker.state(), State::HalfOpen);

        old_release_tx.send(()).unwrap();
        assert_eq!(old_call.join().unwrap(), Some(Ok(())));
        assert_eq!(breaker.state(), State::HalfOpen);

        probe_release_tx.send(()).unwrap();
        assert_eq!(probe.join().unwrap(), Some(Ok(())));
        assert_eq!(breaker.state(), State::Closed);
    }

    #[test]
    fn sync_breaker_basic() {
        let cb = SyncBreaker::new(Config::new(2, 1, Duration::from_secs(10)));
        assert!(cb.allow());
        cb.on_failure();
        assert!(cb.allow());
        cb.on_failure();
        assert_eq!(cb.state(), State::Open);
        assert!(!cb.allow());
    }
}
