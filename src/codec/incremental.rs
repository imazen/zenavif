//! True sans-I/O incremental AVIF decoder adapter over [`super::coro_decode`].

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64};

use whereat::{At, at};
use zencodec::decode::{
    BoxedError, DecodeDetails, DecodeRowSink, IncrementalDecode, Input, InputRequest, Progress,
    StepError,
};
use zencodec::source::{AccessPattern, SourceError};
use zencodec::{CodecError, ImageInfo};
use zencodec_coroutine::{BoxedCoroutineDecoder, CoroutineDecoder, CoroutineError};
use zenpixels::PixelFormat;

use super::coro_decode::{
    CoroSession, CoroutineCodecError, DecodeBufStrategy, UNKNOWN_TOTAL_LEN, UnboundedBuf,
    run_coro_decode,
};
use super::decode_job::AvifDecodeJob;
use super::seekable::validate_sparse_backend;
use crate::error::Error;

fn map_step_error(err: StepError<CoroutineCodecError>) -> StepError<At<CodecError>> {
    match err {
        StepError::Cancelled(r) => StepError::Cancelled(r),
        StepError::Control(c) => StepError::Control(c),
        StepError::Sink(s) => StepError::Sink(s),
        StepError::Finished => StepError::Finished,
        StepError::Codec(CoroutineCodecError::Native(e)) => StepError::Codec(CodecError::of(e)),
        StepError::Codec(CoroutineCodecError::Coroutine(ce)) => match ce {
            CoroutineError::Cancelled(r) => StepError::Cancelled(r),
            CoroutineError::Control(c) => StepError::Control(c),
            CoroutineError::Sink(s) => StepError::Sink(s),
            CoroutineError::Finished => StepError::Finished,
            CoroutineError::Source(SourceError::UnexpectedEof { .. }) => StepError::Codec(
                CodecError::of(at!(Error::UnexpectedEof("incremental input hit EOF"))),
            ),
            CoroutineError::RowAllocation => {
                StepError::Codec(CodecError::of(at!(Error::OutOfMemory)))
            }
            CoroutineError::Storage(b) => {
                StepError::Codec(CodecError::of(at!(Error::ResourceLimit(b.to_string()))))
            }
            other => StepError::Codec(CodecError::of(at!(Error::Io(other.to_string())))),
        },
        _ => StepError::Codec(CodecError::of(at!(Error::Io(
            "unrecognized incremental step error".into()
        )))),
    }
}

pub(super) struct AvifIncremental(CoroSession<BoxedCoroutineDecoder<CoroutineCodecError>>);

impl AvifIncremental {
    pub(super) fn try_new(
        job: AvifDecodeJob,
        preferred: &[PixelFormat],
    ) -> Result<Self, BoxedError> {
        let cfg = job.effective_config();
        validate_sparse_backend(&cfg).map_err(|e| Box::new(CodecError::of(e)) as BoxedError)?;

        let job_pulse = job.pulse.clone();
        let max_input_bytes = job.limits.max_input_bytes;
        let preferred_owned = preferred.to_vec();
        let strategy = UnboundedBuf {
            alloc_pref: cfg.alloc_pref,
        };
        let streams_flag = Arc::new(AtomicU8::new(0));
        let known_total = Arc::new(AtomicU64::new(UNKNOWN_TOTAL_LEN));
        let flag_for_coro = Arc::clone(&streams_flag);
        let total_for_coro = Arc::clone(&known_total);

        let inner = CoroutineDecoder::boxed_with_options(
            UnboundedBuf::INPUT_CAP,
            AccessPattern::RandomAccess,
            move |ctx| {
                run_coro_decode(
                    ctx,
                    job,
                    preferred_owned,
                    strategy,
                    flag_for_coro,
                    total_for_coro,
                )
            },
        );
        Ok(Self(CoroSession {
            inner: Some(inner),
            job_pulse,
            max_input_bytes,
            streams_flag,
            known_total,
            done: false,
            failed: false,
        }))
    }
}

impl IncrementalDecode for AvifIncremental {
    type Error = At<CodecError>;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        if self.0.done {
            return match self.0.inner.as_mut() {
                Some(inner) => inner.step(input, sink, pulse).map_err(map_step_error),
                None => Err(StepError::Finished),
            };
        }
        if self.0.failed {
            return Err(StepError::Finished);
        }
        self.0
            .check_input_preconditions(&input, pulse, CodecError::of)?;

        let reqs = self.0.inner.as_ref().map_or(&[][..], |c| c.requested());
        let Some(effective_input) = CoroSession::<()>::filter_input(reqs, input) else {
            return Ok(Progress::need(0));
        };

        let Some(inner) = self.0.inner.as_mut() else {
            return Err(StepError::Finished);
        };
        match inner.step(effective_input, sink, pulse) {
            Ok(progress) => {
                if progress.event.is_done() {
                    self.0.done = true;
                }
                Ok(progress)
            }
            Err(err) => {
                self.0.fail();
                Err(map_step_error(err))
            }
        }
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
