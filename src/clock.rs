//! The time, as the bridge's long waits see it.
//!
//! Whatever waits minutes or hours before it acts reads the time here instead
//! of from [`Instant::now`], so a test that pauses tokio's clock can run a day
//! of it in a moment.

use std::time::Instant;

/// Now. [`Instant::now`], unless a test has paused tokio's clock.
pub fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn a_paused_clock_moves_with_tokios_sleeps() {
        let t0 = now();
        tokio::time::sleep(Duration::from_secs(86_400)).await;
        assert_eq!(now().duration_since(t0).as_secs(), 86_400);
    }
}
