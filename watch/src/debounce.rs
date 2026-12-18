use std::time::Duration;

use tokio::time::{sleep_until, Instant};

pub struct Debounce {
    delay: Duration,
    deadline: Option<Instant>,
    dirty: bool,
}

impl Debounce {
    pub fn new(delay: Duration) -> Self {
        Self {
            delay,
            deadline: None,
            dirty: false,
        }
    }

    pub fn record(&mut self) {
        self.dirty = true;
        self.deadline = Some(Instant::now() + self.delay);
    }

    pub async fn ready(&mut self) {
        let (true, Some(deadline)) = (self.dirty, self.deadline) else {
            return std::future::pending().await;
        };
        sleep_until(deadline).await;
        self.deadline = None;
        self.dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{advance, timeout};

    #[tokio::test(start_paused = true)]
    async fn trailing_edge_debounce_emits_once_after_burst() {
        let delay = Duration::from_millis(100);
        let mut debounce = Debounce::new(delay);
        for _ in 0..3 {
            debounce.record();
            advance(delay / 2).await;
        }
        assert!(timeout(delay / 4, debounce.ready()).await.is_err());
        timeout(delay / 2, debounce.ready()).await.unwrap();
        assert!(!debounce.dirty);
        assert!(timeout(delay, debounce.ready()).await.is_err());
    }
}
