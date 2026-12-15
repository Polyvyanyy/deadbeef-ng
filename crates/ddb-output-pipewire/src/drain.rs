//! Handoff of render EOF to the PipeWire control loop.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Tail {
    Pending = 0,
    Empty = 1,
    Queued = 2,
}

/// One signal per owned stream, never reused by a new open or seek. The
/// callback publishes only after returning the final mapped buffer.
#[derive(Default)]
pub(super) struct TailSignal(AtomicU8);

impl TailSignal {
    pub(super) fn submitted(&self, had_output: bool) {
        let tail = if had_output {
            Tail::Queued
        } else {
            Tail::Empty
        };
        self.0.store(tail as u8, Ordering::Release);
    }

    pub(super) fn observe(&self) -> Tail {
        match self.0.load(Ordering::Acquire) {
            2 => Tail::Queued,
            1 => Tail::Empty,
            _ => Tail::Pending,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DrainStep {
    Wait,
    Flush,
    Complete,
    TailTimeout,
    SinkTimeout,
}

pub(super) fn step(tail: Tail, flushed: bool, drained: bool, expired: bool) -> DrainStep {
    match (tail, flushed, drained, expired) {
        (Tail::Empty, ..) | (Tail::Queued, true, true, _) => DrainStep::Complete,
        (Tail::Pending, _, _, true) => DrainStep::TailTimeout,
        (Tail::Queued, _, _, true) => DrainStep::SinkTimeout,
        (Tail::Queued, false, _, false) => DrainStep::Flush,
        _ => DrainStep::Wait,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_buffer_ack_precedes_flush_and_server_ack() {
        let old = TailSignal::default();
        assert_eq!(step(old.observe(), false, true, false), DrainStep::Wait);
        old.submitted(true);
        // An earlier server event must not replace a flush for this tail.
        assert_eq!(step(old.observe(), false, true, false), DrainStep::Flush);
        assert_eq!(step(old.observe(), true, false, false), DrainStep::Wait);
        assert_eq!(step(old.observe(), true, true, false), DrainStep::Complete);

        let new = TailSignal::default();
        assert_eq!(step(new.observe(), false, false, false), DrainStep::Wait);
        new.submitted(false);
        assert_eq!(
            step(new.observe(), false, false, false),
            DrainStep::Complete
        );
    }

    #[test]
    fn missing_queue_ack_or_drained_event_is_a_distinct_timeout() {
        assert_eq!(
            step(Tail::Pending, false, true, true),
            DrainStep::TailTimeout
        );
        assert_eq!(
            step(Tail::Queued, true, false, true),
            DrainStep::SinkTimeout
        );
    }
}
