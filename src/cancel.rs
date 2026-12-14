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

/// Immutable factory for per-session and per-call [`zencodec::SharedPulse`]
/// views.
///
/// Every call-stop install and post-call restore mints a fresh [`SessionView`]
/// (`SharedPulse`) with its own `reason_slot` and local total tracker, giving
/// `rav1d-safe` and `zenrav1e` a distinct pointer identity so stale worker
/// generations cannot latch stops or clobber new reason slots, while still
/// accumulating a monotonic global total onto the underlying `owned_pulse`.
#[derive(Clone)]
#[allow(dead_code)] // Only built when zencodec/media paths are exercised.
pub(crate) struct SessionControl {
    inner: std::sync::Arc<SessionControlInner>,
}

impl enough::Stop for SessionControl {
    #[track_caller]
    fn check(&self) -> Result<(), enough::StopReason> {
        self.check_session_stops()
    }

    fn may_stop(&self) -> bool {
        SessionControl::may_stop(self)
    }
}

struct SessionControlInner {
    owned_pulse: Option<zencodec::SharedPulse>,
    owned_stop: Option<std::sync::Arc<dyn enough::Stop>>,
    session_latched_stop: std::sync::atomic::AtomicU8,
    cumulative_total: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    last_call_view: std::sync::Mutex<Option<zencodec::SharedPulse>>,
}

fn check_session_stops_inner(inner: &SessionControlInner) -> Result<(), enough::StopReason> {
    use enough::Stop as _;
    use std::sync::atomic::Ordering;

    if let Some(r) = decode_stop_reason(inner.session_latched_stop.load(Ordering::Acquire)) {
        return Err(r);
    }
    if let Some(ref p) = inner.owned_pulse
        && let Err(reason) = p.check()
    {
        record_first_stop_reason(&inner.session_latched_stop, reason);
        return Err(reason);
    }
    if let Some(ref s) = inner.owned_stop
        && let Err(reason) = s.check()
    {
        record_first_stop_reason(&inner.session_latched_stop, reason);
        return Err(reason);
    }
    Ok(())
}

fn inner_may_stop(inner: &SessionControlInner) -> bool {
    inner
        .owned_pulse
        .as_ref()
        .is_some_and(enough::Stop::may_stop)
        || inner
            .owned_stop
            .as_ref()
            .is_some_and(enough::Stop::may_stop)
}

struct SessionOnlyStop(std::sync::Arc<SessionControlInner>);

impl enough::Stop for SessionOnlyStop {
    #[track_caller]
    fn check(&self) -> Result<(), enough::StopReason> {
        check_session_stops_inner(&self.0)
    }

    fn may_stop(&self) -> bool {
        inner_may_stop(&self.0)
    }
}

#[derive(Clone)]
struct SessionView {
    inner: std::sync::Arc<SessionControlInner>,
    call_stop: Option<std::sync::Arc<dyn enough::Stop>>,
    reason_slot: std::sync::Arc<std::sync::atomic::AtomicU8>,
    last_local_total: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

struct SessionViewStop(SessionView);

impl enough::Stop for SessionViewStop {
    #[track_caller]
    fn check(&self) -> Result<(), enough::StopReason> {
        enough::Stop::check(&self.0)
    }

    fn may_stop(&self) -> bool {
        enough::Stop::may_stop(&self.0)
    }
}

impl enough::Stop for SessionView {
    #[track_caller]
    fn check(&self) -> Result<(), enough::StopReason> {
        if let Err(reason) = check_session_stops_inner(&self.inner) {
            record_first_stop_reason(&self.reason_slot, reason);
            return Err(reason);
        }
        if let Some(ref s) = self.call_stop
            && let Err(reason) = s.check()
        {
            record_first_stop_reason(&self.reason_slot, reason);
            return Err(reason);
        }
        Ok(())
    }

    fn may_stop(&self) -> bool {
        inner_may_stop(&self.inner) || self.call_stop.as_ref().is_some_and(|s| s.may_stop())
    }
}

impl SessionView {
    fn advance_total_mono(
        &self,
        local: u64,
        wrap: impl FnOnce(u64) -> zencodec::how_far::Total,
    ) -> Result<(), zencodec::how_far::PlanError> {
        use std::sync::atomic::Ordering;

        let mut prev = self.last_local_total.load(Ordering::Acquire);
        while local > prev {
            match self.last_local_total.compare_exchange_weak(
                prev,
                local,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let delta = local - prev;
                    let global = self
                        .inner
                        .cumulative_total
                        .fetch_add(delta, Ordering::AcqRel)
                        .saturating_add(delta);
                    return match &self.inner.owned_pulse {
                        Some(p) => zencodec::Pulse::set_total(p, wrap(global)),
                        None => Ok(()),
                    };
                }
                Err(actual) => prev = actual,
            }
        }
        Ok(())
    }
}

impl zencodec::how_far::Report for SessionView {
    #[track_caller]
    fn advance(&self, n: u64) {
        if let Some(ref p) = self.inner.owned_pulse {
            p.advance(n);
        }
    }

    fn may_report(&self) -> bool {
        self.inner
            .owned_pulse
            .as_ref()
            .is_some_and(zencodec::how_far::Report::may_report)
    }
}

impl zencodec::Pulse for SessionView {
    #[track_caller]
    fn record_issue(&self, error: zencodec::how_far::PlanError) {
        if let Some(ref p) = self.inner.owned_pulse {
            p.record_issue(error);
        }
    }

    fn split(
        &self,
        execution: zencodec::how_far::Execution,
        parts: &[zencodec::how_far::PhaseSpec<'_>],
    ) -> Result<Vec<zencodec::how_far::Child<'_>>, zencodec::how_far::PlanError> {
        let base: &dyn zencodec::Pulse = match &self.inner.owned_pulse {
            Some(p) => p.as_pulse(),
            None => &zencodec::NoPulse,
        };
        split_with_session_view(base, self, execution, parts)
    }

    fn start(&self) -> Result<(), zencodec::how_far::PlanError> {
        match &self.inner.owned_pulse {
            Some(p) => p.start(),
            None => Ok(()),
        }
    }

    fn set_total(
        &self,
        total: zencodec::how_far::Total,
    ) -> Result<(), zencodec::how_far::PlanError> {
        match total {
            zencodec::how_far::Total::Exact(local) => {
                self.advance_total_mono(local, zencodec::how_far::Total::Exact)
            }
            zencodec::how_far::Total::Estimated(local) => {
                self.advance_total_mono(local, zencodec::how_far::Total::Estimated)
            }
            other => match &self.inner.owned_pulse {
                Some(p) => p.set_total(other),
                None => Ok(()),
            },
        }
    }

    fn share(&self) -> Result<zencodec::SharedPulse, zencodec::how_far::PlanError> {
        Ok(zencodec::SharedPulse::new(self.clone()))
    }
}

fn split_with_session_view<'a>(
    base: &'a (dyn zencodec::Pulse + 'a),
    view: &SessionView,
    execution: zencodec::how_far::Execution,
    parts: &[zencodec::how_far::PhaseSpec<'_>],
) -> Result<Vec<zencodec::how_far::Child<'a>>, zencodec::how_far::PlanError> {
    let children = base.split(execution, parts)?;
    Ok(children
        .into_iter()
        .map(|child| {
            zencodec::how_far::Child::new(SessionViewChild {
                child,
                view: view.clone(),
            })
        })
        .collect())
}

struct SessionViewChild<'a> {
    child: zencodec::how_far::Child<'a>,
    view: SessionView,
}

impl enough::Stop for SessionViewChild<'_> {
    #[track_caller]
    fn check(&self) -> Result<(), enough::StopReason> {
        (&self.child as &dyn zencodec::Pulse).check()?;
        enough::Stop::check(&self.view)
    }

    fn may_stop(&self) -> bool {
        (&self.child as &dyn zencodec::Pulse).may_stop() || enough::Stop::may_stop(&self.view)
    }
}

impl zencodec::how_far::Report for SessionViewChild<'_> {
    #[track_caller]
    fn advance(&self, n: u64) {
        (&self.child as &dyn zencodec::Pulse).advance(n);
    }

    fn may_report(&self) -> bool {
        (&self.child as &dyn zencodec::Pulse).may_report()
    }
}

impl zencodec::Pulse for SessionViewChild<'_> {
    #[track_caller]
    fn record_issue(&self, error: zencodec::how_far::PlanError) {
        (&self.child as &dyn zencodec::Pulse).record_issue(error);
    }

    fn split(
        &self,
        execution: zencodec::how_far::Execution,
        parts: &[zencodec::how_far::PhaseSpec<'_>],
    ) -> Result<Vec<zencodec::how_far::Child<'_>>, zencodec::how_far::PlanError> {
        split_with_session_view(&self.child, &self.view, execution, parts)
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
        zencodec::how_far::WithStop::new(&shared_child, SessionViewStop(self.view.clone())).share()
    }
}

impl zencodec::how_far::ChildPulse for SessionViewChild<'_> {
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
            session_latched_stop: std::sync::atomic::AtomicU8::new(0),
            cumulative_total: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            last_call_view: std::sync::Mutex::new(None),
        });
        Some(Self { inner })
    }

    fn mint_view(
        &self,
        call_stop: Option<std::sync::Arc<dyn enough::Stop>>,
    ) -> (
        zencodec::SharedPulse,
        std::sync::Arc<std::sync::atomic::AtomicU8>,
    ) {
        let reason_slot = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let view = SessionView {
            inner: std::sync::Arc::clone(&self.inner),
            call_stop,
            reason_slot: std::sync::Arc::clone(&reason_slot),
            last_local_total: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        (zencodec::SharedPulse::new(view), reason_slot)
    }

    pub(crate) fn mint_session_view(
        &self,
    ) -> (
        zencodec::SharedPulse,
        std::sync::Arc<std::sync::atomic::AtomicU8>,
    ) {
        self.mint_view(None)
    }

    pub(crate) fn mint_call_view(
        &self,
        call_stop: std::sync::Arc<dyn enough::Stop>,
    ) -> (
        zencodec::SharedPulse,
        std::sync::Arc<std::sync::atomic::AtomicU8>,
    ) {
        let out = self.mint_view(Some(call_stop));
        #[cfg(test)]
        {
            *self
                .inner
                .last_call_view
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(out.0.clone());
        }
        out
    }

    pub(crate) fn with_call_view<T>(
        &self,
        pulse: Option<&dyn zencodec::Pulse>,
        f: impl FnOnce(
            Option<(
                zencodec::SharedPulse,
                std::sync::Arc<std::sync::atomic::AtomicU8>,
            )>,
        ) -> T,
    ) -> T {
        let Some(cp) = pulse.filter(|p| p.may_stop()) else {
            return f(None);
        };
        if let Ok(shared) = cp.share() {
            return f(Some(self.mint_call_view(std::sync::Arc::new(shared))));
        }
        with_relayed_stop(cp, |tok| f(tok.map(|t| self.mint_call_view(t))))
    }

    pub(crate) fn check_session_stops(&self) -> Result<(), enough::StopReason> {
        check_session_stops_inner(&self.inner)
    }

    pub(crate) fn clear_session_latch(&self) {
        self.inner
            .session_latched_stop
            .store(0, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn may_stop(&self) -> bool {
        inner_may_stop(&self.inner)
    }

    pub(crate) fn session_stop(&self) -> std::sync::Arc<dyn enough::Stop> {
        std::sync::Arc::new(SessionOnlyStop(std::sync::Arc::clone(&self.inner)))
    }

    #[cfg(test)]
    pub(crate) fn last_call_view(&self) -> Option<zencodec::SharedPulse> {
        self.inner
            .last_call_view
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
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
    fn session_control_mints_distinct_view_pointer_and_reason_slot_per_call() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlagStop(Arc<AtomicBool>, enough::StopReason);
        impl enough::Stop for FlagStop {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.0.load(Ordering::Acquire) {
                    Err(self.1)
                } else {
                    Ok(())
                }
            }
        }

        let sc = super::SessionControl::new(
            None,
            Some(Arc::new(FlagStop(
                Arc::new(AtomicBool::new(false)),
                enough::StopReason::Cancelled,
            )) as Arc<dyn enough::Stop>),
        )
        .unwrap();

        let (sv0, sr0) = sc.mint_session_view();
        let (cv1, cr1) = sc.mint_call_view(Arc::new(FlagStop(
            Arc::new(AtomicBool::new(true)),
            enough::StopReason::TimedOut,
        )));
        let (sv1, sr1) = sc.mint_session_view();

        assert!(!core::ptr::eq(sv0.as_pulse(), cv1.as_pulse()));
        assert!(!core::ptr::eq(cv1.as_pulse(), sv1.as_pulse()));
        assert!(!core::ptr::eq(sv0.as_pulse(), sv1.as_pulse()));

        // Stale TimedOut recorded in cv1's reason slot never leaks into sv1's slot.
        assert_eq!(cv1.check(), Err(enough::StopReason::TimedOut));
        assert_eq!(
            super::decode_stop_reason(cr1.load(Ordering::Acquire)),
            Some(enough::StopReason::TimedOut)
        );
        assert!(sv1.check().is_ok());
        assert_eq!(sr0.load(Ordering::Acquire), 0);
        assert_eq!(sr1.load(Ordering::Acquire), 0);
    }

    #[test]
    fn session_control_views_accumulate_monotonic_exact_and_estimated_totals() {
        use std::sync::{Arc, Mutex};
        use zencodec::how_far::{
            Child, Execution, PhaseSpec, PlanError, Pulse, Report, SharedPulse, Total,
        };

        #[derive(Clone, Default)]
        struct RecordingOwnedPulse {
            totals: Arc<Mutex<Vec<Total>>>,
        }
        impl enough::Stop for RecordingOwnedPulse {
            fn check(&self) -> Result<(), enough::StopReason> {
                Ok(())
            }
        }
        impl Report for RecordingOwnedPulse {
            fn advance(&self, _: u64) {}
        }
        impl Pulse for RecordingOwnedPulse {
            fn split(
                &self,
                _: Execution,
                _: &[PhaseSpec<'_>],
            ) -> Result<Vec<Child<'_>>, PlanError> {
                Err(PlanError::NotShareable)
            }
            fn set_total(&self, total: Total) -> Result<(), PlanError> {
                self.totals.lock().unwrap().push(total);
                Ok(())
            }
            fn share(&self) -> Result<SharedPulse, PlanError> {
                Ok(SharedPulse::new(self.clone()))
            }
        }

        let rec = RecordingOwnedPulse::default();
        let sc = super::SessionControl::new(Some(SharedPulse::new(rec.clone())), None).unwrap();

        let (sv0, _) = sc.mint_session_view();
        sv0.set_total(Total::Exact(10)).unwrap();
        sv0.set_total(Total::Exact(25)).unwrap();
        // Shrinking local total within the same view is ignored.
        sv0.set_total(Total::Exact(20)).unwrap();

        let (cv1, _) = sc.mint_call_view(Arc::new(enough::Unstoppable));
        cv1.set_total(Total::Exact(12)).unwrap();

        let (sv1, _) = sc.mint_session_view();
        sv1.set_total(Total::Estimated(8)).unwrap();

        assert_eq!(
            *rec.totals.lock().unwrap(),
            vec![
                Total::Exact(10),
                Total::Exact(25),
                Total::Exact(37),
                Total::Estimated(45),
            ]
        );
    }

    #[test]
    fn session_control_view_check_does_not_hold_locks_across_caller_lock() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct CallerLockStop {
            entered: Arc<std::sync::Barrier>,
            caller_lock: Arc<std::sync::Mutex<()>>,
        }
        impl enough::Stop for CallerLockStop {
            fn check(&self) -> Result<(), enough::StopReason> {
                self.entered.wait();
                let _guard = self.caller_lock.lock().unwrap();
                Err(enough::StopReason::Cancelled)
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
        let call1_stop: Arc<dyn enough::Stop> = Arc::new(CallerLockStop {
            entered: Arc::clone(&entered),
            caller_lock: Arc::clone(&caller_lock),
        });

        let (cv1, _cr1) = sc.mint_call_view(call1_stop);
        let worker_done = Arc::new(AtomicBool::new(false));
        let worker_done_w = Arc::clone(&worker_done);

        std::thread::scope(|scope| {
            let caller_guard = caller_lock.lock().unwrap();
            let h = scope.spawn(move || {
                let res = cv1.check();
                worker_done_w.store(true, Ordering::Release);
                res
            });
            entered.wait();
            // Minting a new session view while worker holds no SessionControl locks
            // succeeds immediately while `caller_guard` is held.
            let (sv1, _) = sc.mint_session_view();
            assert!(sv1.check().is_ok());
            assert!(!worker_done.load(Ordering::Acquire));
            drop(caller_guard);
            assert_eq!(h.join().unwrap(), Err(enough::StopReason::Cancelled));
            assert!(sv1.check().is_ok());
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

    #[test]
    fn session_control_latches_owned_oneshot_across_views_until_cleared_and_isolates_call_stop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct OneShotStop {
            tripped: AtomicBool,
            reason: enough::StopReason,
        }
        impl enough::Stop for OneShotStop {
            fn check(&self) -> Result<(), enough::StopReason> {
                if !self.tripped.swap(true, Ordering::AcqRel) {
                    return Err(self.reason);
                }
                Ok(())
            }
        }

        let sc = super::SessionControl::new(
            None,
            Some(Arc::new(OneShotStop {
                tripped: AtomicBool::new(false),
                reason: enough::StopReason::TimedOut,
            })),
        )
        .expect("session control");

        // Per-call stop cancellation on view_0 must NOT latch into session_latched_stop.
        let noop_sc = super::SessionControl::new(None, Some(Arc::new(enough::Unstoppable)));
        assert!(noop_sc.is_none());

        // Trigger the owned one-shot via view_0.
        let (view_0, r0) = sc.mint_session_view();
        assert_eq!(view_0.check(), Err(enough::StopReason::TimedOut));
        assert_eq!(
            super::decode_stop_reason(r0.load(Ordering::Acquire)),
            Some(enough::StopReason::TimedOut)
        );

        // Fresh view_1 immediately surfaces TimedOut even though OneShotStop::check() now returns Ok(()).
        let (view_1, r1) = sc.mint_session_view();
        assert_eq!(view_1.check(), Err(enough::StopReason::TimedOut));
        assert_eq!(
            super::decode_stop_reason(r1.load(Ordering::Acquire)),
            Some(enough::StopReason::TimedOut)
        );
        assert_eq!(sc.session_stop().check(), Err(enough::StopReason::TimedOut));

        // Clearing the latch restores Ok(()) on view_1 and newly minted views.
        sc.clear_session_latch();
        assert_eq!(view_1.check(), Ok(()));
        let (view_2, _) = sc.mint_session_view();
        assert_eq!(view_2.check(), Ok(()));

        // Now verify per-call stop cancellation on call_view does NOT latch onto subsequent session views.
        let call_oneshot: Arc<dyn enough::Stop> = Arc::new(OneShotStop {
            tripped: AtomicBool::new(false),
            reason: enough::StopReason::Cancelled,
        });
        let (call_view, call_r) = sc.mint_call_view(call_oneshot);
        assert_eq!(call_view.check(), Err(enough::StopReason::Cancelled));
        assert_eq!(
            super::decode_stop_reason(call_r.load(Ordering::Acquire)),
            Some(enough::StopReason::Cancelled)
        );
        let (after_call, _) = sc.mint_session_view();
        assert_eq!(after_call.check(), Ok(()));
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
