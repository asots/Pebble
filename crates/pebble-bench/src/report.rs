//! Timing and the result table.

use std::fmt;
use std::hint::black_box;
use std::time::{Duration, Instant};

use pebble_core::Result;

struct Row {
    name: String,
    /// Sorted from fastest to slowest.
    times: Vec<Duration>,
    /// How many items the work returned; 0 may mean it measured nothing.
    items: usize,
}

#[derive(Default)]
pub struct Report {
    rows: Vec<Row>,
}

impl Report {
    /// Times `work` `samples` times, after one untimed run to warm caches.
    /// `work` returns how many items it produced.
    pub fn measure(
        &mut self,
        name: impl Into<String>,
        samples: usize,
        mut work: impl FnMut() -> Result<usize>,
    ) -> Result<()> {
        work()?;
        let mut times = Vec::with_capacity(samples);
        let mut items = 0;
        for _ in 0..samples {
            let start = Instant::now();
            items = black_box(work()?);
            times.push(start.elapsed());
        }
        self.add(name, times, items);
        Ok(())
    }

    /// Adds times that were measured elsewhere. `times` must not be empty.
    pub fn add(&mut self, name: impl Into<String>, mut times: Vec<Duration>, items: usize) {
        times.sort_unstable();
        self.rows.push(Row {
            name: name.into(),
            times,
            items,
        });
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{:<40} {:>12} {:>12} {:>8} {:>8}",
            "operation", "median ms", "p95 ms", "samples", "items"
        )?;
        for row in &self.rows {
            writeln!(
                f,
                "{:<40} {:>12.3} {:>12.3} {:>8} {:>8}",
                row.name,
                milliseconds(percentile(&row.times, 50)),
                milliseconds(percentile(&row.times, 95)),
                row.times.len(),
                row.items
            )?;
        }
        Ok(())
    }
}

fn milliseconds(time: Duration) -> f64 {
    time.as_secs_f64() * 1_000.0
}

/// Nearest-rank percentile of sorted, non-empty `times`.
fn percentile(times: &[Duration], percent: usize) -> Duration {
    let rank = (times.len() * percent).div_ceil(100).max(1);
    times[rank - 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let times: Vec<_> = (1..=100).map(Duration::from_millis).collect();
        assert_eq!(percentile(&times, 50), Duration::from_millis(50));
        assert_eq!(percentile(&times, 95), Duration::from_millis(95));
        assert_eq!(percentile(&times[..3], 50), Duration::from_millis(2));
        assert_eq!(percentile(&times[..3], 95), Duration::from_millis(3));
        assert_eq!(percentile(&times[..1], 50), Duration::from_millis(1));
    }
}
