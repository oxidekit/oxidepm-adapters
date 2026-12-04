//! Serialize repository scans and state commands on a blocking worker.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use oxidepm_adapter_proto::messages::InvokeParams;
use oxidepm_adapter_sentinel::verbs::Reply;
use oxidepm_adapter_sentinel_scan::confine::Opener;
use oxidepm_adapter_sentinel_scan::repo::ScanReport;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use super::{now_ms, Runner};

const QUEUE_CAPACITY: usize = 32;

#[derive(Clone, Copy, Debug)]
pub(super) enum ScanError {
    Busy,
    Stopping,
    Commit,
}

impl ScanError {
    pub fn reply(self) -> Reply {
        let message = match self {
            Self::Busy => "The repository scan worker is busy.",
            Self::Stopping => "The repository scan worker is stopping.",
            Self::Commit => "Could not commit the repository scan.",
        };
        Reply::error(1, message)
    }
}

type Outcome = Result<Arc<ScanReport>, ScanError>;
type ScanSender = watch::Sender<Option<Outcome>>;
pub(super) type ScanReceiver = watch::Receiver<Option<Outcome>>;

#[derive(Default)]
struct State {
    report: Option<Arc<ScanReport>>,
    scan_error: bool,
    active: Option<ScanSender>,
}

pub(super) struct Snapshot {
    pub report: Option<Arc<ScanReport>>,
    pub scan_error: bool,
    pub active: bool,
}

enum Job {
    Scan(ScanSender),
    Command(InvokeParams, oneshot::Sender<Reply>),
    Stop,
}

pub(super) struct Worker {
    jobs: mpsc::Sender<Job>,
    state: Arc<Mutex<State>>,
    stopping: Arc<AtomicBool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Worker {
    pub fn start(path: PathBuf, mut runner: Runner<impl Opener + Send + 'static>) -> Arc<Self> {
        let state = Arc::new(Mutex::new(State::default()));
        let stopping = Arc::new(AtomicBool::new(false));
        let (jobs, mut queue) = mpsc::channel(QUEUE_CAPACITY);
        let task = {
            let state = Arc::clone(&state);
            let stopping = Arc::clone(&stopping);
            tokio::task::spawn_blocking(move || {
                while let Some(job) = queue.blocking_recv() {
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    match job {
                        Job::Scan(result) => {
                            let result_value = match runner.scanner.scan_until(now_ms(), &stopping)
                            {
                                Ok(report) => Ok(Arc::new(report)),
                                Err(error)
                                    if error.kind() == io::ErrorKind::Interrupted
                                        && stopping.load(Ordering::Acquire) =>
                                {
                                    Err(ScanError::Stopping)
                                }
                                Err(_) => Err(ScanError::Commit),
                            };
                            let mut state = state.lock().expect("repository scan status lock");
                            match &result_value {
                                Ok(report) => {
                                    state.report = Some(Arc::clone(report));
                                    state.scan_error = false;
                                }
                                Err(ScanError::Commit) => state.scan_error = true,
                                Err(_) => {}
                            }
                            state.active = None;
                            result.send_replace(Some(result_value));
                        }
                        Job::Command(call, reply) => {
                            if !reply.is_closed() {
                                let _ = reply.send(runner.command(&path, call.argv, call.dry_run));
                            }
                        }
                        Job::Stop => break,
                    }
                }
                state.lock().expect("repository scan status lock").active = None;
            })
        };
        Arc::new(Self {
            jobs,
            state,
            stopping,
            task: Mutex::new(Some(task)),
        })
    }

    pub fn scan(&self) -> Result<ScanReceiver, ScanError> {
        let mut state = self.state.lock().expect("repository scan status lock");
        if self.stopping.load(Ordering::Acquire) {
            return Err(ScanError::Stopping);
        }
        if let Some(active) = &state.active {
            return Ok(active.subscribe());
        }
        let (result, wait) = watch::channel(None);
        self.enqueue(Job::Scan(result.clone()))?;
        state.active = Some(result);
        Ok(wait)
    }

    pub async fn command(&self, call: InvokeParams) -> Reply {
        let (send, wait) = oneshot::channel();
        if let Err(error) = self.enqueue(Job::Command(call, send)) {
            return error.reply();
        }
        wait.await.unwrap_or_else(|_| ScanError::Stopping.reply())
    }

    fn enqueue(&self, job: Job) -> Result<(), ScanError> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(ScanError::Stopping);
        }
        self.jobs.try_send(job).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => ScanError::Busy,
            mpsc::error::TrySendError::Closed(_) => ScanError::Stopping,
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state.lock().expect("repository scan status lock");
        Snapshot {
            report: state.report.clone(),
            scan_error: state.scan_error,
            active: state.active.is_some(),
        }
    }

    pub async fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        let _ = self.jobs.try_send(Job::Stop);
        let task = self
            .task
            .lock()
            .expect("repository scan worker lock")
            .take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    #[cfg(test)]
    pub fn waiters(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .active
            .as_ref()
            .map_or(0, watch::Sender::receiver_count)
    }

    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.jobs.max_capacity() - self.jobs.capacity()
    }

    #[cfg(test)]
    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
}
