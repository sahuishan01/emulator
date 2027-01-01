//! Opt-in measurement for the CLI's no-pixels device. Replay the decoded
//! methods while the original submission still pins its inputs. Only the
//! original may reach commit. This measures preparation, not pixel execution.
use crate::{methods::PreparedBatch, ExecutionError};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

pub const SAMPLES: usize = 7;

/// Aggregate measurements only. No addresses, commands or guest data escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub draws: usize,
    pub median: Duration,
    pub slowest: Duration,
}

thread_local! {
    static MIN_DRAWS: Cell<Option<usize>> = const { Cell::new(None) };
    static RESULT: Cell<Option<Result<Report, &'static str>>> = const { Cell::new(None) };
}

/// Arm one measurement on the calling thread for the next qualifying submission.
/// Use only with a headless measurement device. Its resource caches will warm.
pub fn arm(min_draws: usize) {
    RESULT.set(None);
    MIN_DRAWS.set(Some(min_draws));
}

/// Stop waiting and take the result once.
pub fn finish() -> Option<Result<Report, &'static str>> {
    MIN_DRAWS.set(None);
    RESULT.take()
}

pub(crate) fn measure(
    original: &PreparedBatch,
    prepare: impl Fn() -> Result<PreparedBatch, ExecutionError>,
) {
    let Some(min) = MIN_DRAWS.get() else { return };
    let draws = original.stats().draw_launches;
    if draws < min {
        return;
    }
    MIN_DRAWS.set(None);
    let result = crate::layered::isolated_measurement(|| {
        let mut times = [Duration::ZERO; SAMPLES];
        let started = Instant::now();
        for elapsed in &mut times {
            if started.elapsed() >= Duration::from_secs(2) {
                return Err("time-limit");
            }
            let at = Instant::now();
            let trial = prepare().map_err(|_| "preparation-failed")?;
            *elapsed = at.elapsed();
            if crate::skipped_draws() != 0 {
                return Err("skipped-draw");
            }
            if trial.stats() != original.stats()
                || trial.syncpoint_increments() != original.syncpoint_increments()
                || !trial.write_ranges().eq(original.write_ranges())
            {
                return Err("different-work");
            }
            // Dropping the trial cancels all its writes and syncpoint effects.
        }
        times.sort_unstable();
        Ok(Report {
            draws,
            median: times[SAMPLES / 2],
            slowest: times[SAMPLES - 1],
        })
    });
    RESULT.set(Some(result));
}
