use std::sync::atomic::Ordering;

use flux::{timing::Nanos, type_hash_derive::type_hash_lock};
use flux_utils::ArrayStr;
use flux_versioned_types::versioned_struct;
use prometheus::Histogram;
use serde::{Deserialize, Serialize};

use crate::{RequestTimings, metrics::SUB_STEP_START_HANDLER, utils::utcnow_ns};

versioned_struct!(SubmissionTrace =>
    #[derive(Default)]
    #[type_hash_lock(hash = 11267690528330172066)]
    SubmissionTraceV1 {
    // first packet
    pub receive_ns: Nanos,
    // when body finished being read
    pub read_body_ns: Nanos,
    // when body finished being decoded
    pub decoded_ns: Nanos,
    /// Empty when no metadata was provided. Plain `ArrayStr` rather than
    /// `Option<ArrayStr<128>>` because this type crosses the spine's
    /// extern "C" queues, and `Option` has no guaranteed layout.
    pub metadata: ArrayStr<128>,
    }

    #[derive(Default)]
    #[type_hash_lock(hash = 13505264955679569225)]
    SubmissionTraceV2 {
        add {
            /// When the client says it sent the submission, on its own clock; zero when
            /// it did not say.
            pub client_send_ns: Nanos = Nanos(0)
        }
    }
);

impl SubmissionTrace {
    pub fn init_from_timings(timings: RequestTimings) -> Self {
        let read_body = timings.stats.finish_ns.load(Ordering::Relaxed);
        record_submission_step_ns(&SUB_STEP_START_HANDLER, read_body, utcnow_ns());
        Self {
            receive_ns: Nanos(timings.on_receive_ns),
            read_body_ns: Nanos(read_body),
            ..Default::default()
        }
    }
}

pub fn record_submission_step(step: &Histogram, duration: Nanos) {
    step.observe(duration.0 as f64 / 1000.);
}

pub fn record_submission_step_ns(step: &Histogram, start: u64, end: u64) {
    if end > start {
        step.observe((end - start) as f64 / 1000.);
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct GossipedPayloadTrace {
    pub receive: u64,
    pub pre_checks: u64,
    pub auctioneer_update: u64,
}
