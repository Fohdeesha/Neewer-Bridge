//! Keeps the frames written to one light apart.
//!
//! The light's radio hands frames on over a slow serial link, and one that
//! arrives right behind another can be lost: measured, 4 in 10 back to back,
//! none at 20 ms. So everything that writes to a light goes through a [`Pacer`].

use std::future::Future;
use std::time::{Duration, Instant};

use crate::clock;

/// The least time between any two frames written to one light.
pub const MIN_GAP: Duration = Duration::from_millis(50);
/// Between the frames of a multi-frame (pixel) state, as the app does it.
pub const PIXEL_GAP: Duration = Duration::from_millis(80);

/// Spaces the writes of one connection.
#[derive(Default)]
pub struct Pacer {
    last: Option<Instant>,
}

impl Pacer {
    /// Run `write` once `gap` has passed since the previous one was done.
    pub async fn run<T>(&mut self, gap: Duration, write: impl Future<Output = T>) -> T {
        let wait = delay(self.last, clock::now(), gap);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        let done = write.await;
        self.last = Some(clock::now());
        done
    }
}

/// How long to wait so the next write lands at least `gap` after the `last`.
/// Pure.
fn delay(last: Option<Instant>, now: Instant, gap: Duration) -> Duration {
    last.map_or(Duration::ZERO, |t| (t + gap).saturating_duration_since(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_write_waits_out_what_is_left_of_the_gap() {
        let t0 = Instant::now();
        // The first write of a connection: no wait.
        assert_eq!(delay(None, t0, MIN_GAP), Duration::ZERO);
        // Right behind the previous one, as a state behind its power-on: all of it.
        assert_eq!(delay(Some(t0), t0, MIN_GAP), MIN_GAP);
        assert_eq!(delay(Some(t0), t0 + ms(30), MIN_GAP), ms(20));
        // The gap has passed (a 15 Hz flush comes every 67 ms): no wait.
        assert_eq!(delay(Some(t0), t0 + ms(67), MIN_GAP), Duration::ZERO);
        // A clock that looks to run backwards waits the gap, never panics.
        assert_eq!(delay(Some(t0 + ms(1000)), t0, MIN_GAP), ms(1000) + MIN_GAP);
        // Measured: 20 ms was always enough, so the gap must not be less.
        const { assert!(MIN_GAP.as_millis() >= 20) };
    }

    #[tokio::test(start_paused = true)]
    async fn the_gap_counts_from_the_end_of_a_slow_write() {
        let mut pacer = Pacer::default();
        let mut spans = Vec::new();
        for slow in [ms(0), ms(60), ms(0)] {
            // Stands in for the BLE write: when it began and when it was done.
            let write = async {
                let began = clock::now();
                tokio::time::sleep(slow).await;
                (began, clock::now())
            };
            spans.push(pacer.run(MIN_GAP, write).await);
        }
        for pair in spans.windows(2) {
            let gap = pair[1].0.duration_since(pair[0].1);
            assert!(gap >= MIN_GAP && gap <= MIN_GAP + ms(2), "{gap:?} after the write before it");
        }
    }
}
