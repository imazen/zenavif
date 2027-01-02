//! Controlled incremental AVIF decode adapter over [`super::coro_decode`].

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64};

use whereat::At;
use zencodec::decode::{
    BoundaryAction, BoundaryId, BoxedError, ControlError, ControlledIncrementalDecode,
    ControlledProgress, DecodeDetails, DecodeRowSink, DynControlledDecoder, IncrementalDecode,
    Input, InputRequest, Progress, StepError, erase_controlled,
};
use zencodec::source::AccessPattern;
use zencodec::storage::StorageBudget;
use zencodec::{CodecError, ImageInfo};
use zencodec_coroutine::{BoxFuture, CoroutineDecoder};
use zenpixels::PixelFormat;

use super::coro_decode::{
    BufStrategy, ControlledError, CoroSession, CoroutineCodecError, UNKNOWN_TOTAL_LEN,
    run_coro_decode,
};
use super::decode_job::AvifDecodeJob;
use super::seekable::validate_sparse_backend;
use crate::error::Error;

fn wrap_controlled_err(e: At<Error>) -> ControlledError {
    ControlledError::Native(CodecError::of(e))
}

fn map_controlled_step_error(err: StepError<CoroutineCodecError>) -> StepError<ControlledError> {
    match err {
        StepError::Cancelled(r) => StepError::Cancelled(r),
        StepError::Control(c) => StepError::Control(c),
        StepError::Sink(s) => StepError::Sink(s),
        StepError::Finished => StepError::Finished,
        StepError::Codec(CoroutineCodecError::Native(e)) => {
            StepError::Codec(ControlledError::Native(CodecError::of(e)))
        }
        StepError::Codec(CoroutineCodecError::Coroutine(ce)) => {
            StepError::Codec(ControlledError::Coroutine(ce))
        }
        _ => StepError::Codec(ControlledError::Native(CodecError::of(whereat::at!(
            Error::Io("unrecognized controlled step error".into())
        )))),
    }
}

/// Entry point for [`AvifDecodeJob::dyn_controlled_decoder`].
pub(super) fn start(
    job: AvifDecodeJob,
    preferred: &[PixelFormat],
    storage: StorageBudget,
) -> Result<Box<DynControlledDecoder>, BoxedError> {
    if job.start_frame_index != 0 {
        return Err(Box::new(ControlError::NotControlled));
    }
    validate_sparse_backend(&job.effective_config())
        .map_err(|e| Box::new(CodecError::of(e)) as BoxedError)?;

    let job_pulse = job.pulse.clone();
    let max_input_bytes = job.limits.max_input_bytes;
    let preferred_owned = preferred.to_vec();
    let strategy = BufStrategy::Admitted {
        storage: storage.clone(),
    };
    let streams_flag = Arc::new(AtomicU8::new(0));
    let known_total = Arc::new(AtomicU64::new(UNKNOWN_TOTAL_LEN));
    let flag_for_coro = Arc::clone(&streams_flag);
    let total_for_coro = Arc::clone(&known_total);

    let inner = CoroutineDecoder::controlled_with_storage(
        BufStrategy::ADMITTED_INPUT_CAP,
        AccessPattern::RandomAccess,
        storage,
        move |ctx| -> BoxFuture<CoroutineCodecError> {
            Box::pin(run_coro_decode(
                ctx,
                job,
                preferred_owned,
                strategy,
                flag_for_coro,
                total_for_coro,
            ))
        },
    )?;

    Ok(erase_controlled(AvifControlled(CoroSession {
        inner: Some(inner),
        job_pulse,
        max_input_bytes,
        streams_flag,
        known_total,
        done: false,
        failed: false,
    })))
}

struct AvifControlled(
    CoroSession<CoroutineDecoder<BoxFuture<CoroutineCodecError>, CoroutineCodecError>>,
);

impl IncrementalDecode for AvifControlled {
    type Error = ControlledError;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        // Controlled decoders refuse legacy `step` via `CoroutineDecoder`.
        let res = match self.0.inner.as_mut() {
            Some(inner) => inner
                .step(input, sink, pulse)
                .map_err(map_controlled_step_error),
            None => Err(StepError::Finished),
        };
        self.0.fail();
        res
    }

    fn requested(&self) -> &[InputRequest] {
        if self.0.failed || self.0.done {
            &[]
        } else {
            self.0.inner.as_ref().map_or(&[][..], |c| c.requested())
        }
    }

    fn info(&self) -> Option<&ImageInfo> {
        self.0.inner.as_ref().and_then(|c| c.info())
    }

    fn take_details(&mut self) -> Option<DecodeDetails> {
        self.0.inner.as_mut().and_then(|c| c.take_details())
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        self.0.inner.as_ref().and_then(|c| c.output_pixel_format())
    }

    fn access_pattern(&self) -> AccessPattern {
        self.0
            .inner
            .as_ref()
            .map_or(AccessPattern::RandomAccess, |c| c.access_pattern())
    }

    fn streams_before_eof(&self) -> Option<bool> {
        self.0.streams_before_eof()
    }
}

impl ControlledIncrementalDecode for AvifControlled {
    fn step_controlled(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<ControlledProgress, StepError<Self::Error>> {
        if self.0.done {
            return match self.0.inner.as_mut() {
                Some(inner) => inner
                    .step_controlled(input, sink, pulse)
                    .map_err(map_controlled_step_error),
                None => Err(StepError::Finished),
            };
        }
        if self.0.failed {
            return Err(StepError::Finished);
        }
        self.0
            .check_input_preconditions(&input, pulse, wrap_controlled_err)?;

        let reqs = self.0.inner.as_ref().map_or(&[][..], |c| c.requested());
        let Some(effective_input) = CoroSession::<()>::filter_input(reqs, input) else {
            return Ok(Progress::need(0).into());
        };

        let Some(inner) = self.0.inner.as_mut() else {
            return Err(StepError::Finished);
        };
        match inner.step_controlled(effective_input, sink, pulse) {
            Ok(progress) => {
                if let ControlledProgress::Decode(ref p) = progress
                    && p.event.is_done()
                {
                    self.0.done = true;
                }
                Ok(progress)
            }
            Err(err) => {
                self.0.fail();
                Err(map_controlled_step_error(err))
            }
        }
    }

    fn resume(
        &mut self,
        id: BoundaryId,
        action: BoundaryAction,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), StepError<Self::Error>> {
        if self.0.failed {
            return Err(StepError::Finished);
        }
        self.0.check_pulses(pulse, wrap_controlled_err)?;
        let Some(inner) = self.0.inner.as_mut() else {
            return Err(StepError::Finished);
        };
        match inner.resume(id, action, pulse) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.0.fail();
                Err(map_controlled_step_error(err))
            }
        }
    }
}
