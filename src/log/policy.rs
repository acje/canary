//! The log-owned tick, drain, retry, and sink-health policy for the reactor.
//!
//! One [`LogPolicy`] carries the sink's failure latch, the aggregate tick
//! ledger, and the scheduled log retry deadline. The reactor supplies the
//! counters and queue on each call and composes the deadline this policy
//! reports with its socket deadlines; all scheduling and latch decisions stay
//! here.

use std::io::{ErrorKind, Write};
use std::time::{Duration, Instant};

use super::sink::{self, DrainBudget, DrainOutcome, LOG_RETRY};
use super::{Counters, LogFilter, LogQueue, QueueOutcome, Record};

/// The interval between two aggregate tick records.
///
/// Owner: this log policy. Scope: one reactor, aggregate across connections.
/// Units: wall-clock time. Limit: one second, so [`Record::Tick`] costs the
/// sink at most one line per second however much traffic arrives. Exhaustion: a
/// tick the interval does not admit waits for the reactor's next deadline.
pub(crate) const TICK_INTERVAL: Duration = Duration::from_secs(1);

/// The sink's failure state between drains.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct SinkHealth {
    /// The kind of the drain failure the policy has not yet recovered from.
    failed: Option<ErrorKind>,
    /// Whether this failure episode has already attempted a record; a filtered
    /// attempt counts as handled.
    failure_record_attempted: bool,
    /// The failed drains counted since startup.
    failures: u64,
}

/// The aggregate counter sample the tick record reports.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct TickLedger {
    /// The instant of the last tick record, absent before the first one.
    last: Option<Instant>,
    /// The served count the last tick reported.
    last_served: u64,
    /// The rejected count the last tick reported.
    last_rejected: u64,
}

/// The log-owned tick, drain, retry, and sink-health policy for one reactor.
#[derive(Debug, Default)]
pub(crate) struct LogPolicy {
    sink: SinkHealth,
    tick: TickLedger,
    log_retry_at: Option<Instant>,
}

impl LogPolicy {
    /// The earliest log deadline at `now`: the retry or aggregate tick.
    ///
    /// Returns `None` when neither a retry nor a moved-counter tick deadline is
    /// scheduled. The reactor composes this with its slot and accept deadlines.
    #[must_use]
    pub(crate) fn deadline(&self, now: Instant, served: u64, rejected: u64) -> Option<Instant> {
        [self.log_retry_at, self.tick_deadline(now, served, rejected)]
            .into_iter()
            .flatten()
            .min()
    }

    /// The instant the aggregate tick is next due, while the counters moved.
    ///
    /// A tick is due [`TICK_INTERVAL`] after the last sample, and at once when no
    /// sample exists yet, which is why the deadline is `now` for a reactor whose
    /// counters just left zero.
    fn tick_deadline(&self, now: Instant, served: u64, rejected: u64) -> Option<Instant> {
        if !self.tick_moved(served, rejected) {
            return None;
        }
        Some(self.tick.last.map_or(now, |last| last + TICK_INTERVAL))
    }

    /// Whether the counters moved since the last tick record.
    const fn tick_moved(&self, served: u64, rejected: u64) -> bool {
        served != self.tick.last_served || rejected != self.tick.last_rejected
    }

    /// Queues the aggregate counter sample when it is due and the counters moved.
    ///
    /// The sample is due [`TICK_INTERVAL`] after the last one and immediately when
    /// there is none, so the first request after startup is reported at once and
    /// every later change waits for the interval. The snapshot advances with the
    /// attempt rather than with the write, so a queue that refused the record
    /// costs one retry per interval instead of a retry per turn.
    #[must_use]
    pub(crate) fn tick(
        &mut self,
        store: &mut LogQueue,
        filter: LogFilter,
        now: Instant,
        served: u64,
        rejected: u64,
    ) -> bool {
        if self
            .tick_deadline(now, served, rejected)
            .is_none_or(|deadline| deadline > now)
        {
            return false;
        }
        let record = Record::Tick(Counters {
            served,
            rejected,
            dropped: store.dropped(),
        });
        self.tick.last = Some(now);
        match store.enqueue(filter, record) {
            QueueOutcome::Queued => {
                self.tick.last_served = served;
                self.tick.last_rejected = rejected;
                true
            }
            QueueOutcome::Filtered => {
                self.tick.last_served = served;
                self.tick.last_rejected = rejected;
                false
            }
            QueueOutcome::Dropped => false,
        }
    }

    /// Drains the log queue once and schedules the deadline the outcome earns.
    ///
    /// A queue the sink refused, or one the sink failed to take, retries after
    /// [`LOG_RETRY`]; a productive drain that left records queued reports `now`,
    /// so the next turn drains again instead of waiting for an unrelated event.
    /// Only an empty queue or an idle drain leaves the policy without a log
    /// deadline.
    ///
    /// A failed drain latches the sink: no drain is offered again before the
    /// retry deadline, so a broken sink costs one attempt per second instead of
    /// one per turn. The first failure of an episode attempts its one
    /// [`Record::SinkFailure`], and a filtered attempt counts as handled; a drain
    /// the sink takes clears the latch, which makes the next failure a new
    /// episode.
    #[must_use]
    pub(crate) fn drain(
        &mut self,
        store: &mut LogQueue,
        filter: LogFilter,
        sink: &mut impl Write,
        now: Instant,
    ) -> bool {
        if !self.drain_due(now) {
            return false;
        }
        match sink::drain(store, sink, DrainBudget::DEFAULT) {
            DrainOutcome::Failed { kind } => {
                self.sink.failed = Some(kind);
                self.sink.failures = self.sink.failures.saturating_add(1);
                self.log_retry_at = Some(now + LOG_RETRY);
                if !self.sink.failure_record_attempted {
                    self.sink.failure_record_attempted = store.enqueue(
                        filter,
                        Record::SinkFailure {
                            failures: self.sink.failures,
                        },
                    ) != QueueOutcome::Dropped;
                }
                false
            }
            DrainOutcome::Stalled => {
                self.log_retry_at = Some(now + LOG_RETRY);
                false
            }
            DrainOutcome::Moved { .. } => {
                self.recover_sink();
                self.log_retry_at = (!store.is_empty()).then_some(now);
                true
            }
            DrainOutcome::Idle => {
                self.recover_sink();
                self.log_retry_at = None;
                false
            }
        }
    }

    /// Whether this turn may offer the queue to the sink.
    ///
    /// Only a latched failure suppresses a drain, and only until the retry
    /// deadline that failure scheduled. A stalled sink is retried every turn and
    /// kept from spinning by the reactor's next deadline.
    fn drain_due(&self, now: Instant) -> bool {
        self.sink.failed.is_none() || self.log_retry_at.is_none_or(|retry| now >= retry)
    }

    /// Clears the sink's failure latch after a drain the sink took.
    const fn recover_sink(&mut self) {
        self.sink.failed = None;
        self.sink.failure_record_attempted = false;
    }

    /// The instant of the last tick record, for reactor-side tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn last_tick(&self) -> Option<Instant> {
        self.tick.last
    }

    /// The latched drain failure, for reactor-side tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn sink_failure(&self) -> Option<ErrorKind> {
        self.sink.failed
    }

    /// The failed drain count, for reactor-side tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn sink_failures(&self) -> u64 {
        self.sink.failures
    }

    /// Whether the failure episode's record was attempted, for reactor-side tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn failure_record_attempted(&self) -> bool {
        self.sink.failure_record_attempted
    }
}
