//! Time and randomness, injectable so tests control them.

use std::time::Duration;

use crate::plugin::BoxFuture;

/// Timers and jitter for backoff.
pub trait Clock: Send + Sync + 'static {
    /// Resolves after `delay`.
    fn sleep(&self, delay: Duration) -> BoxFuture<'static, ()>;
    /// A number in `[0, 1)`, for backoff jitter.
    fn random(&self) -> f64;
}

/// Real timers and a random number generator.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn sleep(&self, delay: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(delay))
    }

    fn random(&self) -> f64 {
        fastrand::f64()
    }
}
