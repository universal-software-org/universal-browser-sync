//! The shape the server's background loops share: wait, run, repeat, until the task says to stop.

use std::future::Future;
use std::ops::ControlFlow;
use std::time::Duration;

/// Spawns `task` to run first after `first_in` and then every `every`. Returning `Break` ends the loop (what it served is gone).
pub fn spawn<F, Fut>(first_in: Duration, every: Duration, mut task: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ControlFlow<()>> + Send,
{
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + first_in, every);
        loop {
            tick.tick().await;
            if task().await.is_break() {
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[tokio::test]
    async fn runs_on_schedule_until_it_breaks() {
        let runs = Arc::new(AtomicU32::new(0));
        let seen = runs.clone();
        spawn(Duration::ZERO, Duration::from_millis(5), move || {
            let n = seen.fetch_add(1, Ordering::Relaxed) + 1;
            async move {
                if n == 3 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(runs.load(Ordering::Relaxed), 3);
    }
}
