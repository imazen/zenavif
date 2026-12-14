//! Bridging a borrowed [`Stop`] into APIs that require an owned, `'static` one.
//!
//! # The problem this solves
//!
//! zenavif's decode entry points take `stop: &(impl Stop + ?Sized)` — a
//! borrow, tied to the call. Two of the three AV1 decode backends are happy
//! with that:
//!
//! | backend | how it takes a token | cancellation granularity |
//! |---|---|---|
//! | zenav1-aom (`Zenav1Aom`) | borrowed `&dyn Stop` | SB-row / tile / frame, in-flight |
//! | rav1d-safe (`Rav1dSafe`) | **owned `Arc<dyn Stop>`** via `Decoder::set_stop` | superblock-row, in-flight |
//! | rav1d C FFI (`Rav1dFfi`) | takes none | none |
//!
//! rav1d-safe's managed API shares the token with its tile worker threads, so
//! it reasonably demands `Arc<dyn Stop>`, which implies `'static`. A borrowed
//! `&impl Stop` cannot become one. Before this module, zenavif simply never
//! called `set_stop`, so the caller's token was checked only at the *phase*
//! boundaries around the decode (pre-decode, per-tile, per-frame, per-strip)
//! and a single frame decode was uninterruptible — tens to hundreds of
//! milliseconds at 4K, however promptly the caller cancelled.
//!
//! # The bridge
//!
//! [`with_relayed_stop`] runs a closure with an `Arc<dyn Stop>` whose state
//! mirrors the borrowed token, kept in sync by a watcher on a **scoped**
//! thread. Scoped threads are what make this sound without any `'static`
//! requirement or `unsafe`: `Stop: Send + Sync`, so `&S` is `Send`, and
//! `std::thread::scope` guarantees the watcher is joined before the borrow
//! ends.
//!
//! Two properties keep the cost honest:
//!
//! * **Unstoppable callers pay nothing.** If `stop.may_stop()` is false (the
//!   [`Unstoppable`](enough::Unstoppable) case, which is the common one), no
//!   thread is spawned and the closure receives `None` — byte-identical,
//!   allocation-free, exactly the old behavior.
//! * **Shutdown does not wait out a sleep.** The watcher parks on a condvar
//!   with a timeout, so the poll interval bounds *detection* latency while
//!   teardown is immediate when the closure returns.
//!
//! End-to-end cancellation latency is therefore roughly
//! `POLL_INTERVAL + (backend's own check spacing)`, instead of "however long
//! the rest of this frame takes". The measured numbers live in
//! `benches/cancel_latency.rs` — this doc deliberately states the mechanism,
//! not a latency figure, so the two cannot drift apart.

// Wasm has no scoped-thread watcher. Decoder entry/phase checks remain active.
#[cfg(target_arch = "wasm32")]
pub(crate) fn with_relayed_stop<S: enough::Stop + ?Sized, R>(
    stop: &S,
    f: impl FnOnce(Option<std::sync::Arc<dyn enough::Stop>>) -> R,
) -> R {
    let _ = stop;
    f(None)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::with_relayed_stop;

/// Combines up to two borrowed [`enough::Stop`] controls while preserving an
/// accurate [`Stop::may_stop`] fast path so inert pairs never spawn a relay.
pub(crate) struct Stops<'a, A: enough::Stop + ?Sized, B: enough::Stop + ?Sized>(
    pub(crate) Option<&'a A>,
    pub(crate) Option<&'a B>,
);

impl<A: enough::Stop + ?Sized, B: enough::Stop + ?Sized> enough::Stop for Stops<'_, A, B> {
    fn check(&self) -> Result<(), enough::StopReason> {
        if let Some(stop) = self.0 {
            stop.check()?;
        }
        if let Some(stop) = self.1 {
            stop.check()?;
        }
        Ok(())
    }

    fn may_stop(&self) -> bool {
        self.0.is_some_and(enough::Stop::may_stop) || self.1.is_some_and(enough::Stop::may_stop)
    }
}

pub(crate) fn encode_stop_reason(reason: enough::StopReason) -> u8 {
    match reason {
        enough::StopReason::TimedOut => 2,
        _ => 1,
    }
}

pub(crate) fn decode_stop_reason(code: u8) -> Option<enough::StopReason> {
    match code {
        1 => Some(enough::StopReason::Cancelled),
        2 => Some(enough::StopReason::TimedOut),
        _ => None,
    }
}

pub(crate) fn record_first_stop_reason(
    slot: &std::sync::atomic::AtomicU8,
    reason: enough::StopReason,
) {
    let _ = slot.compare_exchange(
        0,
        encode_stop_reason(reason),
        std::sync::atomic::Ordering::AcqRel,
        std::sync::atomic::Ordering::Acquire,
    );
}

struct CallSlot {
    active: std::sync::atomic::AtomicBool,
    epoch: u64,
    stop: std::sync::Arc<dyn enough::Stop>,
}

/// Persistent wrapper keeping one stable [`zencodec::SharedPulse`] identity
/// across repeated backend calls so decoders/encoders (`rav1d-safe`,
/// `zenrav1e`) retain cumulative progress totals while still enforcing an
/// owned `Stop` and a transiently swapped per-call stop.
#[derive(Clone)]
#[allow(dead_code)] // Only built when zencodec/media paths are exercised.
pub(crate) struct SessionControl {
    inner: std::sync::Arc<SessionControlInner>,
    shared: zencodec::SharedPulse,
}

struct SessionControlInner {
    owned_pulse: Option<zencodec::SharedPulse>,
    owned_stop: Option<std::sync::Arc<dyn enough::Stop>>,
    call_epoch: std::sync::atomic::AtomicU64,
    call_stop: std::sync::Mutex<Option<std::sync::Arc<CallSlot>>>,
    last_stop_reason: std::sync::atomic::AtomicU8,
}

#[derive(Clone)]
struct SessionControlHandle(std::sync::Arc<SessionControlInner>);

struct SessionControlStop(std::sync::Arc<SessionControlInner>);

impl enough::Stop for SessionControlStop {
    #[track_caller]
    fn check(&self) -> Result<(), enough::StopReason> {
        check_session_stops(&self.0)
    }

    fn may_stop(&self) -> bool {
        may_session_stop(&self.0)
    }
}

fn check_session_stops(inner: &SessionControlInner) -> Result<(), enough::StopReason> {
    use enough::Stop as _;
    use std::sync::atomic::Ordering;

    if let Some(ref p) = inner.owned_pulse
        && let Err(reason) = p.check()
    {
        record_first_stop_reason(&inner.last_stop_reason, reason);
        return Err(reason);
    }
    if let Some(ref s) = inner.owned_stop
        && let Err(reason) = s.check()
    {
        record_first_stop_reason(&inner.last_stop_reason, reason);
        return Err(reason);
    }
    let slot = {
        let guard = inner
            .call_stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().map(std::sync::Arc::clone)
    };
    if let Some(slot) = slot
        && slot.active.load(Ordering::Acquire)
        && inner.call_epoch.load(Ordering::Acquire) == slot.epoch
        && let Err(reason) = slot.stop.check()
        && slot.active.load(Ordering::Acquire)
        && inner.call_epoch.load(Ordering::Acquire) == slot.epoch
    {
        record_first_stop_reason(&inner.last_stop_reason, reason);
        return Err(reason);
    }
    Ok(())
}

fn may_session_stop(inner: &SessionControlInner) -> bool {
    let slot = {
        let guard = inner
            .call_stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().map(std::sync::Arc::clone)
    };
    inner
        .owned_pulse
        .as_ref()
        .is_some_and(enough::Stop::may_stop)
        || inner
            .owned_stop
            .as_ref()
            .is_some_and(enough::Stop::may_stop)
        || slot.is_some_and(|s| {
            s.active.load(std::sync::atomic::Ordering::Acquire) && s.stop.may_stop()
        })
}

fn split_with_session_control<'a>(
    base: &'a (dyn zencodec::Pulse + 'a),
    inner: &std::sync::Arc<SessionControlInner>,
    execution: zencodec::how_far::Execution,
    parts: &[zencodec::how_far::PhaseSpec<'_>],
) -> Result<Vec<zencodec::how_far::Child<'a>>, zencodec::how_far::PlanError> {
    let children = base.split(execution, parts)?;
    Ok(children
        .into_iter()
        .map(|child| {
            zencodec::how_far::Child::new(SessionControlChild {
                child,
                inner: std::sync::Arc::clone(inner),
            })
        })
        .collect())
}

struct SessionControlChild<'a> {
    child: zencodec::how_far::Child<'a>,
    inner: std::sync::Arc<SessionControlInner>,
}

impl enough::Stop for SessionControlChild<'_> {
    #[track_caller]
    fn check(&self) -> Result<(), enough::StopReason> {
        (&self.child as &dyn zencodec::Pulse).check()?;
        check_session_stops(&self.inner)
    }

    fn may_stop(&self) -> bool {
        (&self.child as &dyn zencodec::Pulse).may_stop() || may_session_stop(&self.inner)
    }
}

impl zencodec::how_far::Report for SessionControlChild<'_> {
    #[track_caller]
    fn advance(&self, n: u64) {
        (&self.child as &dyn zencodec::Pulse).advance(n);
    }

    fn may_report(&self) -> bool {
        (&self.child as &dyn zencodec::Pulse).may_report()
    }
}

impl zencodec::Pulse for SessionControlChild<'_> {
    #[track_caller]
    fn record_issue(&self, error: zencodec::how_far::PlanError) {
        (&self.child as &dyn zencodec::Pulse).record_issue(error);
    }

    fn split(
        &self,
        execution: zencodec::how_far::Execution,
        parts: &[zencodec::how_far::PhaseSpec<'_>],
    ) -> Result<Vec<zencodec::how_far::Child<'_>>, zencodec::how_far::PlanError> {
        split_with_session_control(&self.child, &self.inner, execution, parts)
    }

    fn start(&self) -> Result<(), zencodec::how_far::PlanError> {
        (&self.child as &dyn zencodec::Pulse).start()
    }

    fn set_total(
        &self,
        total: zencodec::how_far::Total,
    ) -> Result<(), zencodec::how_far::PlanError> {
        (&self.child as &dyn zencodec::Pulse).set_total(total)
    }

    fn share(&self) -> Result<zencodec::SharedPulse, zencodec::how_far::PlanError> {
        let shared_child = (&self.child as &dyn zencodec::Pulse).share()?;
        zencodec::how_far::WithStop::new(
            &shared_child,
            SessionControlStop(std::sync::Arc::clone(&self.inner)),
        )
        .share()
    }
}

impl zencodec::how_far::ChildPulse for SessionControlChild<'_> {
    fn complete_inferred(self: Box<Self>, outcome: zencodec::how_far::Outcome) {
        self.child.complete_inferred(outcome);
    }

    fn complete_as(self: Box<Self>, outcome: zencodec::how_far::Outcome) {
        zencodec::how_far::Complete::complete_as(self.child, outcome);
    }

    fn finish(
        self: Box<Self>,
        outcome: zencodec::how_far::Outcome,
    ) -> Result<(), zencodec::how_far::PlanError> {
        self.child.finish(outcome)
    }
}

impl enough::Stop for SessionControlHandle {
    #[track_caller]
    fn check(&self) -> Result<(), enough::StopReason> {
        check_session_stops(&self.0)
    }

    fn may_stop(&self) -> bool {
        may_session_stop(&self.0)
    }
}

impl zencodec::how_far::Report for SessionControlHandle {
    #[track_caller]
    fn advance(&self, n: u64) {
        if let Some(ref p) = self.0.owned_pulse {
            p.advance(n);
        }
    }

    fn may_report(&self) -> bool {
        self.0
            .owned_pulse
            .as_ref()
            .is_some_and(zencodec::how_far::Report::may_report)
    }
}

impl zencodec::Pulse for SessionControlHandle {
    #[track_caller]
    fn record_issue(&self, error: zencodec::how_far::PlanError) {
        if let Some(ref p) = self.0.owned_pulse {
            p.record_issue(error);
        }
    }

    fn split(
        &self,
        execution: zencodec::how_far::Execution,
        parts: &[zencodec::how_far::PhaseSpec<'_>],
    ) -> Result<Vec<zencodec::how_far::Child<'_>>, zencodec::how_far::PlanError> {
        let base: &dyn zencodec::Pulse = match &self.0.owned_pulse {
            Some(p) => p.as_pulse(),
            None => &zencodec::NoPulse,
        };
        split_with_session_control(base, &self.0, execution, parts)
    }

    fn start(&self) -> Result<(), zencodec::how_far::PlanError> {
        match &self.0.owned_pulse {
            Some(p) => p.start(),
            None => Ok(()),
        }
    }

    fn set_total(
        &self,
        total: zencodec::how_far::Total,
    ) -> Result<(), zencodec::how_far::PlanError> {
        match &self.0.owned_pulse {
            Some(p) => p.set_total(total),
            None => Ok(()),
        }
    }

    fn share(&self) -> Result<zencodec::SharedPulse, zencodec::how_far::PlanError> {
        Ok(zencodec::SharedPulse::new(self.clone()))
    }
}

#[allow(dead_code)] // Helper methods used conditionally by media/codec features.
impl SessionControl {
    pub(crate) fn new(
        owned_pulse: Option<zencodec::SharedPulse>,
        owned_stop: Option<std::sync::Arc<dyn enough::Stop>>,
    ) -> Option<Self> {
        use enough::Stop as _;
        use zencodec::how_far::ProgressExt as _;

        let owned_stop = owned_stop.filter(|s| s.may_stop());
        let owned_pulse = owned_pulse.filter(|p| p.live().is_some() || p.may_stop());
        if owned_pulse.is_none() && owned_stop.is_none() {
            return None;
        }
        let inner = std::sync::Arc::new(SessionControlInner {
            owned_pulse,
            owned_stop,
            call_epoch: std::sync::atomic::AtomicU64::new(0),
            call_stop: std::sync::Mutex::new(None),
            last_stop_reason: std::sync::atomic::AtomicU8::new(0),
        });
        let shared =
            zencodec::SharedPulse::new(SessionControlHandle(std::sync::Arc::clone(&inner)));
        Some(Self { inner, shared })
    }

    pub(crate) fn shared(&self) -> &zencodec::SharedPulse {
        &self.shared
    }

    pub(crate) fn take_last_stop_reason(&self) -> Option<enough::StopReason> {
        decode_stop_reason(
            self.inner
                .last_stop_reason
                .swap(0, std::sync::atomic::Ordering::AcqRel),
        )
    }

    pub(crate) fn clear_last_stop_reason(&self) {
        self.inner
            .last_stop_reason
            .store(0, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn with_call_stop<T>(
        &self,
        stop: Option<std::sync::Arc<dyn enough::Stop>>,
        f: impl FnOnce() -> T,
    ) -> T {
        use std::sync::atomic::Ordering;

        struct Clear<'a> {
            inner: &'a SessionControlInner,
            slot: std::sync::Arc<CallSlot>,
        }
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.slot.active.store(false, Ordering::Release);
                self.inner.call_epoch.fetch_add(1, Ordering::AcqRel);
                *self
                    .inner
                    .call_stop
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
        if let Some(stop) = stop {
            let epoch = self
                .inner
                .call_epoch
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            let slot = std::sync::Arc::new(CallSlot {
                active: std::sync::atomic::AtomicBool::new(true),
                epoch,
                stop,
            });
            *self
                .inner
                .call_stop
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(std::sync::Arc::clone(&slot));
            let _clear = Clear {
                inner: &self.inner,
                slot,
            };
            f()
        } else {
            f()
        }
    }

    pub(crate) fn with_call_pulse<T>(
        &self,
        pulse: Option<&dyn zencodec::Pulse>,
        f: impl FnOnce() -> T,
    ) -> T {
        let Some(cp) = pulse.filter(|p| p.may_stop()) else {
            return f();
        };
        if let Ok(shared) = cp.share() {
            return self.with_call_stop(Some(std::sync::Arc::new(shared)), f);
        }
        with_relayed_stop(cp, |tok| self.with_call_stop(tok, f))
    }
}

#[cfg(test)]
mod stops_tests {
    use super::Stops;
    use enough::{Stop as _, Unstoppable};

    #[test]
    fn stops_none_none_may_stop_is_false() {
        let inert: Stops<'_, Unstoppable, Unstoppable> = Stops(None, None);
        assert!(!inert.may_stop());
        let inert_both = Stops(Some(&Unstoppable), Some(&Unstoppable));
        assert!(!inert_both.may_stop());
    }

    #[test]
    fn session_control_ignores_stale_cloned_call_stop_after_guard_drops() {
        use enough::Stop as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlagStop(Arc<AtomicBool>);
        impl enough::Stop for FlagStop {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.0.load(Ordering::Acquire) {
                    Err(enough::StopReason::Cancelled)
                } else {
                    Ok(())
                }
            }
        }

        let session_flag = Arc::new(AtomicBool::new(false));
        let sc = super::SessionControl::new(
            None,
            Some(Arc::new(FlagStop(Arc::clone(&session_flag))) as Arc<dyn enough::Stop>),
        )
        .unwrap();

        let call1_flag = Arc::new(AtomicBool::new(false));
        let mut stale_snapshot = None;
        sc.with_call_stop(
            Some(Arc::new(FlagStop(Arc::clone(&call1_flag))) as Arc<dyn enough::Stop>),
            || {
                stale_snapshot = sc
                    .inner
                    .call_stop
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
            },
        );

        // Call 1 ended and call1_flag is later cancelled; even if a worker held
        // a cloned snapshot `Arc<CallSlot>` across the guard drop boundary, calling
        // after drop must not trip the next call.
        let stale_slot = stale_snapshot.expect("captured snapshot during call 1");
        call1_flag.store(true, Ordering::Release);
        assert!(!stale_slot.active.load(Ordering::Acquire));
        assert!(stale_slot.stop.check().is_err());
        assert_ne!(
            sc.inner.call_epoch.load(Ordering::Acquire),
            stale_slot.epoch
        );

        // Starting call 2 with an uncancelled stop keeps the persistent pulse OK.
        let call2_flag = Arc::new(AtomicBool::new(false));
        sc.with_call_stop(
            Some(Arc::new(FlagStop(call2_flag)) as Arc<dyn enough::Stop>),
            || {
                assert!(sc.shared().check().is_ok());
                // Simulate the suspended call-1 check checking the epoch guard.
                assert_ne!(
                    sc.inner.call_epoch.load(Ordering::Acquire),
                    stale_slot.epoch
                );
            },
        );
    }

    #[test]
    fn session_control_check_outside_mutex_does_not_deadlock_on_caller_lock() {
        use enough::Stop as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct CallerLockStop {
            entered: Arc<std::sync::Barrier>,
            caller_lock: Arc<std::sync::Mutex<()>>,
            cancelled: Arc<AtomicBool>,
        }
        impl enough::Stop for CallerLockStop {
            fn check(&self) -> Result<(), enough::StopReason> {
                self.entered.wait();
                let _guard = self.caller_lock.lock().unwrap();
                if self.cancelled.load(Ordering::Acquire) {
                    Err(enough::StopReason::Cancelled)
                } else {
                    Ok(())
                }
            }
        }

        let sc = super::SessionControl::new(
            None,
            Some(Arc::new(enough::Unstoppable) as Arc<dyn enough::Stop>),
        )
        .unwrap_or_else(|| {
            super::SessionControl::new(
                Some(zencodec::SharedPulse::new(
                    zencodec::how_far::StopOnly::new(almost_enough::StopToken::new(
                        almost_enough::StopSource::new(),
                    )),
                )),
                None,
            )
            .unwrap()
        });

        let entered = Arc::new(std::sync::Barrier::new(2));
        let caller_lock = Arc::new(std::sync::Mutex::new(()));
        let cancelled = Arc::new(AtomicBool::new(true));
        let call1_stop: Arc<dyn enough::Stop> = Arc::new(CallerLockStop {
            entered: Arc::clone(&entered),
            caller_lock: Arc::clone(&caller_lock),
            cancelled: Arc::clone(&cancelled),
        });

        let sc_worker = sc.clone();
        std::thread::scope(|scope| {
            let caller_guard = caller_lock.lock().unwrap();
            let worker_handle = sc.with_call_stop(Some(call1_stop), || {
                let h = scope.spawn(move || sc_worker.shared().check());
                // Worker is now inside `call1_stop.check()` attempting to lock `caller_lock`.
                // `with_call_stop` returns and runs `Clear::drop` while `caller_guard` is STILL held:
                // this would deadlock if `check_session_stops` held `call_stop` across `Stop::check()`.
                entered.wait();
                h
            });
            // `Clear::drop` completed while `caller_guard` remained held.
            drop(caller_guard);
            // Worker observed `slot.active == false` after `Clear::drop` and ignored stale cancel.
            assert!(worker_handle.join().unwrap().is_ok());
            assert_eq!(sc.take_last_stop_reason(), None);
        });
    }

    #[test]
    fn session_control_preserves_first_stop_reason_when_multiple_workers_cancel() {
        let slot = std::sync::atomic::AtomicU8::new(0);
        super::record_first_stop_reason(&slot, enough::StopReason::TimedOut);
        super::record_first_stop_reason(&slot, enough::StopReason::Cancelled);
        assert_eq!(
            super::decode_stop_reason(slot.load(std::sync::atomic::Ordering::Acquire)),
            Some(enough::StopReason::TimedOut)
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::time::Duration;

    use enough::{Stop, StopReason};

    /// How often the watcher samples the caller's token.
    ///
    /// This is the dominant term in cancellation latency for the rav1d-safe
    /// backend, so it is deliberately short. The cost of a shorter interval is
    /// only wakeups on one otherwise-idle thread for the duration of a decode —
    /// at 1 ms that is ~30 wakeups for a 30 ms 4K frame, which does not measurably
    /// perturb the decode (see the bench's uncancelled-throughput control).
    const POLL_INTERVAL: Duration = Duration::from_millis(1);

    /// A `Stop` whose answer is a single atomic code, set by the watcher thread.
    ///
    /// Deliberately minimal: the hot path here is rav1d-safe polling
    /// `should_stop()` once per superblock row on every tile worker, so this must
    /// be a plain acquire load with no locking and no allocation.
    #[derive(Debug, Default)]
    pub(crate) struct RelayStop {
        stopped: AtomicU8,
    }

    impl RelayStop {
        fn signal(&self, reason: StopReason) {
            // Release so that everything the watcher observed before deciding to
            // stop happens-before a worker's acquire-load below.
            self.stopped
                .store(super::encode_stop_reason(reason), Ordering::Release);
        }
    }

    impl Stop for RelayStop {
        #[inline]
        fn check(&self) -> Result<(), StopReason> {
            match super::decode_stop_reason(self.stopped.load(Ordering::Acquire)) {
                Some(reason) => Err(reason),
                None => Ok(()),
            }
        }
    }

    /// Whether `ZENAVIF_CANCEL_RELAY=0` asked for the pre-relay behavior.
    ///
    /// Read once and cached: this sits in front of every frame decode, and reading
    /// the environment is neither cheap nor thread-safe to do repeatedly.
    fn relay_disabled() -> bool {
        use std::sync::OnceLock;
        static DISABLED: OnceLock<bool> = OnceLock::new();
        *DISABLED.get_or_init(|| {
            std::env::var("ZENAVIF_CANCEL_RELAY").is_ok_and(|v| v == "0" || v == "off")
        })
    }

    /// Parking spot for the watcher: lets the closure wake it immediately on
    /// completion instead of waiting out a `POLL_INTERVAL` sleep.
    #[derive(Default)]
    struct Shutdown {
        done: Mutex<bool>,
        cv: Condvar,
    }

    impl Shutdown {
        fn finish(&self) {
            // The flag is always valid and finishing only sets it to true.
            let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
            *done = true;
            drop(done);
            self.cv.notify_all();
        }

        /// Sleep up to `POLL_INTERVAL`, returning `true` if work is finished.
        fn wait_or_timeout(&self) -> bool {
            let done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
            if *done {
                return true;
            }
            let (done, _) = self
                .cv
                .wait_timeout(done, POLL_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner);
            *done
        }
    }

    struct FinishOnDrop<'a>(&'a Shutdown);

    impl Drop for FinishOnDrop<'_> {
        fn drop(&mut self) {
            self.0.finish();
        }
    }

    /// Run `f` with an owned token that mirrors `stop`.
    ///
    /// `f` receives `None` when `stop` can never fire, and `Some(token)`
    /// otherwise. Pass the token straight to `Decoder::set_stop`.
    ///
    /// The watcher joins when this call ends. Any decoder storing the token must
    /// clear it before reuse, since it will no longer track the caller's stop.
    pub(crate) fn with_relayed_stop<S, R>(stop: &S, f: impl FnOnce(Option<Arc<dyn Stop>>) -> R) -> R
    where
        S: Stop + ?Sized,
    {
        // Fast path: an `Unstoppable` (or otherwise inert) token needs no relay,
        // no thread, and no atomic in the decoder's inner loop.
        if !stop.may_stop() {
            return f(None);
        }

        // Measurement escape hatch, not a tuning knob: setting ZENAVIF_CANCEL_RELAY=0
        // reproduces the pre-relay behavior exactly (the decoder is never given a
        // token, so the caller is only polled at phase boundaries). It exists so
        // examples/cancel_latency.rs can measure before-and-after in ONE binary
        // rather than quoting a number from a different build. Default is on.
        if relay_disabled() {
            return f(None);
        }

        let relay = Arc::new(RelayStop::default());
        let shutdown = Shutdown::default();

        std::thread::scope(|scope| {
            let watcher_relay = Arc::clone(&relay);
            let watcher_shutdown = &shutdown;
            scope.spawn(move || {
                loop {
                    if let Err(reason) = stop.check() {
                        watcher_relay.signal(reason);
                        // Nothing left to watch: the flag is one-way.
                        return;
                    }
                    if watcher_shutdown.wait_or_timeout() {
                        return;
                    }
                }
            });

            // `Arc<RelayStop>` -> `Arc<dyn Stop>`.
            let token: Arc<dyn Stop> = Arc::clone(&relay) as Arc<dyn Stop>;
            // Wake the watcher before the scope joins it, including on unwind.
            let _finish = FinishOnDrop(&shutdown);
            f(Some(token))
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use almost_enough::StopSource;
        use std::time::Instant;

        #[test]
        fn unstoppable_callers_get_no_relay_and_no_thread() {
            let seen = with_relayed_stop(&enough::Unstoppable, |token| token.is_some());
            assert!(
                !seen,
                "an inert token must not allocate a relay — the decode inner loop \
             should keep polling nothing"
            );
        }

        #[test]
        fn stoppable_callers_get_a_relay_that_starts_unfired() {
            with_relayed_stop(&StopSource::new(), |token| {
                let token = token.expect("a live token must be relayed");
                assert!(
                    token.check().is_ok(),
                    "relay must not report a stop before the source fires"
                );
            });
        }

        #[test]
        #[cfg(panic = "unwind")]
        fn relay_joins_after_work_unwinds_without_cancellation() {
            let source = StopSource::new();
            let (finished, completion) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        with_relayed_stop(&source, |token| {
                            assert!(token.is_some());
                            panic!("work panicked");
                        });
                    }));
                    finished.send(unwind).unwrap();
                });
                let result = completion.recv_timeout(Duration::from_secs(5));
                // Let the worker exit even if the shutdown notification regresses.
                source.cancel();
                let panic = result
                    .expect("relay waited for cancellation after unwind")
                    .unwrap_err();
                assert_eq!(panic.downcast_ref::<&str>(), Some(&"work panicked"));
            });
        }

        #[test]
        fn relay_observes_a_cancel_that_happens_during_the_work() {
            let source = StopSource::new();
            with_relayed_stop(&source, |token| {
                let token = token.expect("a live token must be relayed");
                assert!(token.check().is_ok(), "starts unfired");
                source.cancel();
                // Bounded spin: the watcher must pick this up within a few poll
                // intervals. A fixed sleep would either be flaky or slow; this
                // fails loudly instead of silently passing on a slow machine.
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    if token.check().is_err() {
                        return;
                    }
                    std::thread::yield_now();
                }
                panic!("relay never observed the cancel within 5s");
            });
        }

        #[test]
        fn relay_reports_cancelled_as_the_reason() {
            let source = StopSource::new();
            source.cancel();
            with_relayed_stop(&source, |token| {
                let token = token.expect("a live token must be relayed");
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match token.check() {
                        Err(reason) => {
                            assert_eq!(reason, StopReason::Cancelled);
                            return;
                        }
                        Ok(()) if Instant::now() < deadline => std::thread::yield_now(),
                        Ok(()) => panic!("relay never fired for an already-cancelled source"),
                    }
                }
            });
        }

        #[test]
        fn work_that_finishes_first_tears_the_watcher_down_promptly() {
            // Regression guard for the "watcher sleeps out a full interval on every
            // decode" shape (the pre-condvar design: sleep POLL_INTERVAL, *then*
            // look at `done`). Teardown here is condvar-driven — `finish()` sets
            // `done` under the lock and notifies, and `wait_or_timeout()` re-checks
            // `done` under the same lock before parking, so the wakeup cannot be
            // lost — and a no-op body must therefore not cost anything like
            // POLL_INTERVAL.
            //
            // What this must NOT charge us for is creating and joining the watcher
            // thread, which is the platform's cost and not the relay's. The
            // previous form of this test — `20 relayed no-op calls <
            // 20 * POLL_INTERVAL` — did exactly that and failed the
            // windows-latest leg at 27.93 ms for 20 calls (CI run 31520483088),
            // i.e. ~1.4 ms per scope+spawn+join round trip, while *reporting* it as
            // "teardown is waiting out the poll interval". That diagnosis was not
            // something the measurement could support.
            //
            // So: measure against a control that spawns and joins a scoped thread
            // doing nothing else, interleaved rep for rep, and compare the two
            // MINIMA. A watcher that sleeps out the interval pays POLL_INTERVAL on
            // *every* iteration, so it lifts the floor by a full interval —
            // something scheduling noise on a loaded shared runner cannot do, and
            // something a slow thread-create cannot hide, because the control pays
            // that too. The failure message prints both numbers so a red CI run
            // says which term grew.
            let source = StopSource::new();
            let reps = 20;
            let mut relay_min = Duration::MAX;
            let mut control_min = Duration::MAX;
            for _ in 0..reps {
                let t = Instant::now();
                with_relayed_stop(&source, |token| {
                    // Anti-vacuity: a `None` here would mean we timed the
                    // no-thread fast path and proved nothing about teardown.
                    assert!(
                        token.is_some(),
                        "a live StopSource must be relayed — otherwise this test \
                     measures the unstoppable fast path"
                    );
                });
                relay_min = relay_min.min(t.elapsed());

                let t = Instant::now();
                std::thread::scope(|scope| {
                    scope.spawn(|| {});
                });
                control_min = control_min.min(t.elapsed());
            }
            let overhead = relay_min.saturating_sub(control_min);
            assert!(
                relay_min < control_min + POLL_INTERVAL / 2,
                "fastest of {reps} relayed no-op calls was {relay_min:?} vs \
             {control_min:?} for a bare scoped spawn+join — the relay adds \
             {overhead:?} on top of the platform's thread cost, and \
             POLL_INTERVAL is {POLL_INTERVAL:?}. Teardown is waiting out the \
             poll interval instead of being signalled."
            );
        }
    }
}
