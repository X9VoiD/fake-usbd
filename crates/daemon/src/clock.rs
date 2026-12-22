use std::fmt;
use std::future::Future;
use std::ops::Add;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

static NEXT_MANUAL_CLOCK_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elapsed;

impl fmt::Display for Elapsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("deadline elapsed")
    }
}

impl std::error::Error for Elapsed {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockInstant {
    Real(Instant),
    Manual { clock_id: u64, elapsed: Duration },
}

impl ClockInstant {
    pub fn checked_duration_since(self, earlier: ClockInstant) -> Option<Duration> {
        match (self, earlier) {
            (Self::Real(later), Self::Real(early)) => later.checked_duration_since(early),
            (
                Self::Manual {
                    clock_id: a,
                    elapsed: later,
                },
                Self::Manual {
                    clock_id: b,
                    elapsed: early,
                },
            ) if a == b => later.checked_sub(early),
            (Self::Manual { .. }, Self::Manual { .. }) => {
                panic!("cannot compare ClockInstant values from different Manual clocks")
            }
            _ => panic!("cannot compare ClockInstant values from Real and Manual clocks"),
        }
    }

    pub fn saturating_duration_since(self, earlier: ClockInstant) -> Duration {
        self.checked_duration_since(earlier).unwrap_or(Duration::ZERO)
    }
}

impl PartialOrd for ClockInstant {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ClockInstant {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Real(a), Self::Real(b)) => a.cmp(b),
            (
                Self::Manual {
                    clock_id: id_a,
                    elapsed: a,
                },
                Self::Manual {
                    clock_id: id_b,
                    elapsed: b,
                },
            ) if id_a == id_b => a.cmp(b),
            (Self::Manual { .. }, Self::Manual { .. }) => {
                panic!("cannot order ClockInstant values from different Manual clocks")
            }
            _ => panic!("cannot order ClockInstant values from Real and Manual clocks"),
        }
    }
}

impl Add<Duration> for ClockInstant {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self::Output {
        match self {
            Self::Real(inst) => Self::Real(inst.checked_add(rhs).expect("Real ClockInstant overflow")),
            Self::Manual { clock_id, elapsed } => Self::Manual {
                clock_id,
                elapsed: elapsed.saturating_add(rhs),
            },
        }
    }
}

/// Callback invoked by `ManualClock::advance` after releasing the clock lock.
/// Implementations must not panic and must briefly lock and unlock the exact
/// mutex passed to `Clock::wait_condvar_until` before calling `Condvar::notify_all()`.
pub trait WakeTarget: Send + Sync {
    fn wake(&self);
}

struct ManualState {
    now: Duration,
    next_id: u64,
    sync_waiters: Vec<(u64, Duration, Weak<dyn WakeTarget>)>,
    async_waiters: Vec<(u64, Duration, Option<Waker>)>,
}

struct ManualClockInner {
    id: u64,
    state: Mutex<ManualState>,
    waiter_count_cond: Condvar,
}

impl ManualClockInner {
    fn new() -> Self {
        Self {
            id: NEXT_MANUAL_CLOCK_ID.fetch_add(1, Ordering::Relaxed),
            state: Mutex::new(ManualState {
                now: Duration::ZERO,
                next_id: 1,
                sync_waiters: Vec::new(),
                async_waiters: Vec::new(),
            }),
            waiter_count_cond: Condvar::new(),
        }
    }
}

struct SyncWaiterGuard {
    inner: Arc<ManualClockInner>,
    id: u64,
}

impl Drop for SyncWaiterGuard {
    fn drop(&mut self) {
        let mut state = lock_unpoisoned(&self.inner.state);
        if let Some(pos) = state.sync_waiters.iter().position(|(id, _, _)| *id == self.id) {
            state.sync_waiters.swap_remove(pos);
            self.inner.waiter_count_cond.notify_all();
        }
    }
}

struct AsyncWaiterGuard {
    inner: Arc<ManualClockInner>,
    id: u64,
}

impl Drop for AsyncWaiterGuard {
    fn drop(&mut self) {
        let mut state = lock_unpoisoned(&self.inner.state);
        if let Some(pos) = state.async_waiters.iter().position(|(id, _, _)| *id == self.id) {
            state.async_waiters.swap_remove(pos);
            self.inner.waiter_count_cond.notify_all();
        }
    }
}

struct ManualSleep {
    inner: Arc<ManualClockInner>,
    deadline: Duration,
    reg: Option<AsyncWaiterGuard>,
}

impl ManualSleep {
    fn new(inner: Arc<ManualClockInner>, deadline: Duration) -> Self {
        Self {
            inner,
            deadline,
            reg: None,
        }
    }
}

impl Future for ManualSleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut state = lock_unpoisoned(&this.inner.state);
        if state.now >= this.deadline {
            drop(state);
            this.reg = None;
            return Poll::Ready(());
        }

        if let Some(guard) = this.reg.as_ref() {
            if let Some((_, _, waker)) = state
                .async_waiters
                .iter_mut()
                .find(|(id, _, _)| *id == guard.id)
            {
                *waker = Some(cx.waker().clone());
            }
        } else {
            let id = state.next_id;
            state.next_id += 1;
            state
                .async_waiters
                .push((id, this.deadline, Some(cx.waker().clone())));
            this.inner.waiter_count_cond.notify_all();
            this.reg = Some(AsyncWaiterGuard {
                inner: Arc::clone(&this.inner),
                id,
            });
        }
        Poll::Pending
    }
}

#[derive(Clone)]
enum ClockInner {
    Real,
    Manual(Arc<ManualClockInner>),
}

#[derive(Clone)]
pub struct Clock {
    inner: ClockInner,
}

impl Default for Clock {
    fn default() -> Self {
        Self::real()
    }
}

impl Clock {
    pub fn real() -> Self {
        Self {
            inner: ClockInner::Real,
        }
    }

    pub fn manual() -> (Self, ManualClock) {
        let inner = Arc::new(ManualClockInner::new());
        (
            Self {
                inner: ClockInner::Manual(Arc::clone(&inner)),
            },
            ManualClock { inner },
        )
    }

    pub fn now(&self) -> ClockInstant {
        match &self.inner {
            ClockInner::Real => ClockInstant::Real(Instant::now()),
            ClockInner::Manual(inner) => ClockInstant::Manual {
                clock_id: inner.id,
                elapsed: lock_unpoisoned(&inner.state).now,
            },
        }
    }

    pub async fn timeout_at<F: Future>(
        &self,
        deadline: ClockInstant,
        fut: F,
    ) -> Result<F::Output, Elapsed> {
        match (&self.inner, deadline) {
            (ClockInner::Real, ClockInstant::Real(inst)) => {
                tokio::time::timeout_at(tokio::time::Instant::from_std(inst), fut)
                    .await
                    .map_err(|_| Elapsed)
            }
            (
                ClockInner::Manual(inner),
                ClockInstant::Manual {
                    clock_id,
                    elapsed: deadline_dur,
                },
            ) if inner.id == clock_id => {
                let sleep = ManualSleep::new(Arc::clone(inner), deadline_dur);
                tokio::select! {
                    biased;
                    res = fut => Ok(res),
                    () = sleep => Err(Elapsed),
                }
            }
            _ => panic!("Clock and ClockInstant mismatch in timeout_at"),
        }
    }

    /// Waits on `cond` until `pred(&guard)` returns `true` or `deadline` elapses.
    /// Returns `(guard, true)` if `pred(&guard)` was satisfied (even if the deadline
    /// also elapsed on wake), or `(guard, false)` if the deadline elapsed with
    /// `pred(&guard)` still `false`.
    ///
    /// Lock ordering invariant for `Manual` clocks: callers hold `guard`'s mutex
    /// when calling this method, and this method acquires `clock_mu` inside it.
    /// `ManualClock::advance` always drops `clock_mu` before invoking `WakeTarget::wake`.
    pub fn wait_condvar_until<'a, T, F: FnMut(&T) -> bool>(
        &self,
        cond: &Condvar,
        mut guard: MutexGuard<'a, T>,
        deadline: ClockInstant,
        wake_target: &Arc<impl WakeTarget + 'static>,
        mut pred: F,
    ) -> (MutexGuard<'a, T>, bool) {
        if pred(&guard) {
            return (guard, true);
        }
        match (&self.inner, deadline) {
            (ClockInner::Real, ClockInstant::Real(deadline_inst)) => loop {
                let now = Instant::now();
                if now >= deadline_inst {
                    return (guard, false);
                }
                let remaining = deadline_inst.saturating_duration_since(now);
                guard = cond
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
                if pred(&guard) {
                    return (guard, true);
                }
            },
            (
                ClockInner::Manual(inner),
                ClockInstant::Manual {
                    clock_id,
                    elapsed: deadline_dur,
                },
            ) if inner.id == clock_id => {
                // Hold one registration guard across spurious wakes so active_waiters()
                // does not transiently drop to zero while still waiting on the deadline.
                let _waiter_guard = {
                    let mut state = lock_unpoisoned(&inner.state);
                    if state.now >= deadline_dur {
                        return (guard, false);
                    }
                    let id = state.next_id;
                    state.next_id += 1;
                    let weak_target = Arc::downgrade(wake_target);
                    let weak: Weak<dyn WakeTarget> = weak_target;
                    state.sync_waiters.push((id, deadline_dur, weak));
                    inner.waiter_count_cond.notify_all();
                    SyncWaiterGuard {
                        inner: Arc::clone(inner),
                        id,
                    }
                };
                loop {
                    guard = cond
                        .wait(guard)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if pred(&guard) {
                        return (guard, true);
                    }
                    if lock_unpoisoned(&inner.state).now >= deadline_dur {
                        return (guard, false);
                    }
                }
            }
            _ => panic!("Clock and ClockInstant mismatch in wait_condvar_until"),
        }
    }
}

#[derive(Clone)]
pub struct ManualClock {
    inner: Arc<ManualClockInner>,
}

impl ManualClock {
    /// Advances manual time by `delta` and wakes all waiters whose deadline is now reached.
    /// Callers must not hold any waiter's mutex when calling `advance`.
    pub fn advance(&self, delta: Duration) {
        let (sync_to_wake, async_to_wake) = {
            let mut state = lock_unpoisoned(&self.inner.state);
            state.now = state.now.saturating_add(delta);
            let now = state.now;
            let mut removed_any = false;

            let mut sync_to_wake = Vec::new();
            let mut i = 0;
            while i < state.sync_waiters.len() {
                let expired = state.sync_waiters[i].1 <= now;
                let dead = state.sync_waiters[i].2.strong_count() == 0;
                if expired || dead {
                    removed_any = true;
                    let (_, _, target) = state.sync_waiters.swap_remove(i);
                    if expired && let Some(strong) = target.upgrade() {
                        sync_to_wake.push(strong);
                    }
                } else {
                    i += 1;
                }
            }

            let mut async_to_wake = Vec::new();
            let mut j = 0;
            while j < state.async_waiters.len() {
                if state.async_waiters[j].1 <= now {
                    removed_any = true;
                    let (_, _, waker) = state.async_waiters.swap_remove(j);
                    if let Some(w) = waker {
                        async_to_wake.push(w);
                    }
                } else {
                    j += 1;
                }
            }

            if removed_any {
                self.inner.waiter_count_cond.notify_all();
            }
            (sync_to_wake, async_to_wake)
        };

        for target in sync_to_wake {
            target.wake();
        }
        for waker in async_to_wake {
            waker.wake();
        }
    }

    pub fn active_waiters(&self) -> (usize, usize) {
        let state = lock_unpoisoned(&self.inner.state);
        (state.sync_waiters.len(), state.async_waiters.len())
    }

    pub fn wait_for_sync_waiters(&self, min_count: usize, real_timeout: Duration) {
        self.wait_for_waiters(min_count, real_timeout, true);
    }

    pub fn wait_for_async_waiters(&self, min_count: usize, real_timeout: Duration) {
        self.wait_for_waiters(min_count, real_timeout, false);
    }

    fn wait_for_waiters(&self, min_count: usize, real_timeout: Duration, sync: bool) {
        let deadline = Instant::now()
            .checked_add(real_timeout)
            .expect("wait_for_waiters timeout overflow");
        let mut state = lock_unpoisoned(&self.inner.state);
        loop {
            let count = if sync {
                state.sync_waiters.len()
            } else {
                state.async_waiters.len()
            };
            if count >= min_count {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                let kind = if sync { "sync" } else { "async" };
                panic!(
                    "timed out waiting for {min_count} {kind} waiters (active sync={}, async={})",
                    state.sync_waiters.len(),
                    state.async_waiters.len()
                );
            }
            state = self
                .inner
                .waiter_count_cond
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    struct TestTarget(Mutex<bool>, Condvar);

    impl WakeTarget for TestTarget {
        fn wake(&self) {
            let _guard = lock_unpoisoned(&self.0);
            self.1.notify_all();
        }
    }

    // multi_thread is required because wait_for_async_waiters blocks on a condvar.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_at_fires_at_exact_deadline_and_biased_ready_wins() {
        let (clock, manual) = Clock::manual();
        let deadline = clock.now() + Duration::from_millis(100);

        let clock_bg = clock.clone();
        let task = tokio::spawn(async move {
            clock_bg
                .timeout_at(deadline, std::future::pending::<()>())
                .await
        });

        manual.wait_for_async_waiters(1, Duration::from_secs(3));
        manual.advance(Duration::ZERO);
        assert_eq!(manual.active_waiters(), (0, 1));
        assert!(!task.is_finished());
        manual.advance(Duration::from_millis(99));
        assert_eq!(manual.active_waiters(), (0, 1));
        assert!(!task.is_finished());
        manual.advance(Duration::from_millis(1));
        assert_eq!(task.await.unwrap(), Err(Elapsed));
        assert_eq!(manual.active_waiters(), (0, 0));

        // Ready future wins over an already-elapsed deadline.
        let ready = clock.timeout_at(deadline, async { 7usize }).await;
        assert_eq!(ready, Ok(7));
    }

    #[test]
    fn manual_sleep_registers_on_first_poll_updates_waker_and_cleans_up_on_drop() {
        let (clock, manual) = Clock::manual();
        let inner = match &clock.inner {
            ClockInner::Manual(inner) => Arc::clone(inner),
            ClockInner::Real => unreachable!(),
        };
        assert_eq!(manual.active_waiters(), (0, 0));

        let mut pinned = Box::pin(ManualSleep::new(Arc::clone(&inner), Duration::from_millis(50)));
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(pinned.as_mut().poll(&mut cx).is_pending());
        assert_eq!(manual.active_waiters(), (0, 1));
        // Second poll updates the waker in place without duplicating the registration.
        assert!(pinned.as_mut().poll(&mut cx).is_pending());
        assert_eq!(manual.active_waiters(), (0, 1));

        drop(pinned);
        assert_eq!(manual.active_waiters(), (0, 0));

        manual.advance(Duration::from_millis(50));
        let mut expired = Box::pin(ManualSleep::new(inner, Duration::from_millis(50)));
        assert!(expired.as_mut().poll(&mut cx).is_ready());
        assert_eq!(manual.active_waiters(), (0, 0));
    }

    #[test]
    fn wait_condvar_until_retains_future_waiter_and_handles_early_wake() {
        let (clock, manual) = Clock::manual();
        let target = Arc::new(TestTarget(Mutex::new(false), Condvar::new()));

        let clock_bg = clock.clone();
        let target_bg = Arc::clone(&target);
        let waiter = thread::spawn(move || {
            let guard = lock_unpoisoned(&target_bg.0);
            let deadline = clock_bg.now() + Duration::from_millis(1_000);
            let (guard, met) =
                clock_bg.wait_condvar_until(&target_bg.1, guard, deadline, &target_bg, |flag| {
                    *flag
                });
            drop(guard);
            met
        });

        manual.wait_for_sync_waiters(1, Duration::from_secs(3));
        manual.advance(Duration::ZERO);
        assert_eq!(manual.active_waiters(), (1, 0));
        manual.advance(Duration::from_millis(999));
        assert_eq!(manual.active_waiters(), (1, 0));
        assert!(!waiter.is_finished());

        manual.advance(Duration::from_millis(1));
        assert!(!waiter.join().unwrap());
        assert_eq!(manual.active_waiters(), (0, 0));

        // Early predicate satisfaction returns true and removes waiter entry.
        let target2 = Arc::new(TestTarget(Mutex::new(false), Condvar::new()));
        let clock_bg2 = clock.clone();
        let target2_bg = Arc::clone(&target2);
        let waiter2 = thread::spawn(move || {
            let guard = lock_unpoisoned(&target2_bg.0);
            let deadline = clock_bg2.now() + Duration::from_millis(1_000);
            let (guard, met) =
                clock_bg2.wait_condvar_until(&target2_bg.1, guard, deadline, &target2_bg, |flag| {
                    *flag
                });
            drop(guard);
            met
        });

        manual.wait_for_sync_waiters(1, Duration::from_secs(3));
        {
            let mut flag = lock_unpoisoned(&target2.0);
            *flag = true;
            target2.1.notify_all();
        }
        assert!(waiter2.join().unwrap());
        assert_eq!(manual.active_waiters(), (0, 0));
    }

    #[test]
    #[should_panic(expected = "different Manual clocks")]
    fn manual_instants_from_different_clocks_panic_on_compare() {
        let (clock_a, _) = Clock::manual();
        let (clock_b, _) = Clock::manual();
        let _ = clock_a.now() < clock_b.now();
    }
}
