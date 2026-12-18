use std::future::{poll_fn, Future};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Mutex;
use std::time::Duration;

use oxidepm_adapter_explainer::{Outcome, Stats};
use serde_json::json;
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};

use crate::verbs::{PendingRun, Refusal, Reply};

const MAX_BACKGROUND: usize = 4;

pub(crate) struct Background {
    tasks: Mutex<Option<JoinSet<()>>>,
}

impl Background {
    pub(crate) fn new() -> Self {
        Self {
            tasks: Mutex::new(Some(JoinSet::new())),
        }
    }

    pub(crate) fn queue(&self, pending: PendingRun) -> Result<Reply, Refusal> {
        let mut tasks = self.tasks.lock().expect("background task lock");
        let tasks = tasks
            .as_mut()
            .ok_or_else(|| Refusal::denied("the explainer is shutting down"))?;
        while tasks.try_join_next().is_some() {}
        if tasks.len() >= MAX_BACKGROUND {
            return Err(Refusal::denied("busy, try again"));
        }

        let run = pending.store()?;
        let id = run.id.clone();
        let state = run.state.clone();
        let deadline = Instant::now() + background_deadline(run.config.timeout());
        tasks.spawn(async move {
            let error = match timeout_at(deadline, catch_panic(run.outcome())).await {
                Err(_) => "deadline",
                Ok(Err(_)) => "panic",
                Ok(Ok(Err(_) | Ok(Outcome::Failed(_)))) => "failed",
                Ok(Ok(Ok(_))) => return,
            };
            Stats::record_background_error(&state, error);
        });
        Ok(Reply {
            text: format!("queued: bundle {id}\n"),
            data: json!({"queued": true, "bundle_id": id}),
        })
    }

    pub(crate) async fn shutdown(&self) {
        let tasks = self.tasks.lock().expect("background task lock").take();
        if let Some(mut tasks) = tasks {
            tasks.shutdown().await;
        }
    }
}

fn background_deadline(timeout: Duration) -> Duration {
    timeout.saturating_mul(2) + Duration::from_secs(5)
}

async fn catch_panic<F: Future>(future: F) -> std::thread::Result<F::Output> {
    let mut future = std::pin::pin!(future);
    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(panic) => std::task::Poll::Ready(Err(panic)),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_deadline_allows_two_full_attempts_plus_buffer() {
        assert_eq!(
            background_deadline(Duration::from_secs(10)),
            Duration::from_secs(25)
        );
        assert_eq!(
            background_deadline(Duration::from_secs(120)),
            Duration::from_secs(245)
        );
    }
}
