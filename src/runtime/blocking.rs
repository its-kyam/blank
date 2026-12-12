use std::cell::RefCell;
use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};

use super::sync::{OneShotCanceled, OneShotReceiver, oneshot};

type BlockingJob = Box<dyn FnOnce() + Send + 'static>;

enum Message {
    Run(BlockingJob),
    Shutdown,
}

pub(super) struct BlockingPool {
    sender: SyncSender<Message>,
    workers: Vec<JoinHandle<()>>,
}

pub(super) struct BlockingJoinHandle<T> {
    receiver: OneShotReceiver<Result<T, BlockingTaskError>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SpawnBlockingError {
    QueueFull,
    PoolStopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BlockingTaskError {
    Panicked,
    WorkerStopped,
}

/// Errors returned by [`spawn_blocking`].
///
/// Submission is nonblocking. If the bounded queue is full, callers can retry later
/// or return an application-level overload response. The function must be called from
/// a future currently running on Blank's executor.
///
/// # Examples
///
/// ```
/// use blank_web::BlockingError;
/// let error = BlockingError::QueueFull;
/// assert_eq!(error, BlockingError::QueueFull);
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockingError {
    /// No Blank executor task is currently polling this future.
    RuntimeUnavailable,
    /// The bounded queue has no room for another job.
    QueueFull,
    /// The blocking pool has stopped accepting jobs.
    PoolStopped,
    /// The submitted closure panicked.
    Panicked,
    /// A worker stopped before delivering the result.
    WorkerStopped,
}

thread_local! {
    static CURRENT_POOL: RefCell<Option<Weak<BlockingPool>>> = const { RefCell::new(None) };
}

pub(super) struct CurrentPoolGuard(Option<Weak<BlockingPool>>);

/// Runs a blocking closure on the current Blank runtime's bounded blocking pool.
///
/// Call this from an async handler or other future polled by Blank's executor. The
/// closure runs on a dedicated blocking worker, and awaiting the result does not occupy
/// a runtime worker while the closure executes. Submission returns [`BlockingError::QueueFull`]
/// immediately when the bounded queue is full.
///
/// # Examples
///
/// ```no_run
/// use blank_web::{BlockingError, spawn_blocking};
///
/// async fn calculate() -> Result<usize, BlockingError> {
///     spawn_blocking(|| 40 + 2).await
/// }
/// ```
pub async fn spawn_blocking<F, T>(function: F) -> Result<T, BlockingError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let pool = CURRENT_POOL
        .with(|current| current.borrow().as_ref().and_then(Weak::upgrade))
        .ok_or(BlockingError::RuntimeUnavailable)?;
    let handle = pool.try_spawn(function).map_err(BlockingError::from)?;
    handle.await.map_err(BlockingError::from)
}

pub(super) fn enter_pool(pool: Option<&Arc<BlockingPool>>) -> CurrentPoolGuard {
    let current = pool.map(Arc::downgrade);
    let previous = CURRENT_POOL.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), current));
    CurrentPoolGuard(previous)
}

impl Drop for CurrentPoolGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        CURRENT_POOL.with(|slot| *slot.borrow_mut() = previous);
    }
}

impl From<SpawnBlockingError> for BlockingError {
    fn from(error: SpawnBlockingError) -> Self {
        match error {
            SpawnBlockingError::QueueFull => Self::QueueFull,
            SpawnBlockingError::PoolStopped => Self::PoolStopped,
        }
    }
}

impl From<BlockingTaskError> for BlockingError {
    fn from(error: BlockingTaskError) -> Self {
        match error {
            BlockingTaskError::Panicked => Self::Panicked,
            BlockingTaskError::WorkerStopped => Self::WorkerStopped,
        }
    }
}

impl std::fmt::Display for BlockingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::RuntimeUnavailable => "no Blank executor task is currently running",
            Self::QueueFull => "the Blank blocking queue is full",
            Self::PoolStopped => "the Blank blocking pool has stopped",
            Self::Panicked => "the blocking job panicked",
            Self::WorkerStopped => "the blocking worker stopped before returning a result",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for BlockingError {}

impl BlockingPool {
    pub(super) fn new(worker_count: usize, queue_capacity: usize) -> std::io::Result<Self> {
        if worker_count == 0 || queue_capacity == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "blocking worker count and queue capacity must be nonzero",
            ));
        }

        let (sender, receiver) = mpsc::sync_channel(queue_capacity);
        let receiver = Arc::new(Mutex::new(receiver));
        let mut workers = Vec::with_capacity(worker_count);
        for index in 0..worker_count {
            let worker_receiver = Arc::clone(&receiver);
            match thread::Builder::new()
                .name(format!("blank-blocking-{index}"))
                .spawn(move || worker_loop(worker_receiver))
            {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    for _ in &workers {
                        let _ = sender.send(Message::Shutdown);
                    }
                    for worker in workers {
                        let _ = worker.join();
                    }
                    return Err(error);
                }
            }
        }

        Ok(Self { sender, workers })
    }

    pub(super) fn try_spawn<F, T>(
        &self,
        function: F,
    ) -> Result<BlockingJoinHandle<T>, SpawnBlockingError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (sender, receiver) = oneshot();
        let job: BlockingJob = Box::new(move || {
            let result = panic::catch_unwind(AssertUnwindSafe(function))
                .map_err(|_| BlockingTaskError::Panicked);
            let _ = sender.send(result);
        });

        match self.sender.try_send(Message::Run(job)) {
            Ok(()) => Ok(BlockingJoinHandle { receiver }),
            Err(TrySendError::Full(_)) => Err(SpawnBlockingError::QueueFull),
            Err(TrySendError::Disconnected(_)) => Err(SpawnBlockingError::PoolStopped),
        }
    }
}

impl Drop for BlockingPool {
    fn drop(&mut self) {
        for _ in &self.workers {
            let _ = self.sender.send(Message::Shutdown);
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl<T> Future for BlockingJoinHandle<T> {
    type Output = Result<T, BlockingTaskError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        match Pin::new(&mut self.get_mut().receiver).poll(context) {
            Poll::Ready(Ok(Ok(value))) => Poll::Ready(Ok(value)),
            Poll::Ready(Ok(Err(error))) => Poll::Ready(Err(error)),
            Poll::Ready(Err(OneShotCanceled)) => Poll::Ready(Err(BlockingTaskError::WorkerStopped)),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn worker_loop(receiver: Arc<Mutex<Receiver<Message>>>) {
    loop {
        let message = lock(&receiver).recv();
        match message {
            Ok(Message::Run(job)) => job(),
            Ok(Message::Shutdown) | Err(_) => return,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{BlockingPool, BlockingTaskError, SpawnBlockingError};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Duration;

    struct NotifyWake(mpsc::Sender<()>);

    impl Wake for NotifyWake {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    fn wait<T>(future: impl Future<Output = T>) -> T {
        let (sender, receiver) = mpsc::channel();
        let waker = Waker::from(Arc::new(NotifyWake(sender)));
        let mut context = Context::from_waker(&waker);
        let mut future = Box::pin(future);
        loop {
            match Pin::new(&mut future).poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => receiver.recv_timeout(Duration::from_secs(2)).unwrap(),
            }
        }
    }

    #[test]
    fn bounded_queue_rejects_excess_work_without_blocking() {
        let pool = BlockingPool::new(1, 1).unwrap();
        let (started_sender, started_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let running = pool
            .try_spawn(move || {
                started_sender.send(()).unwrap();
                release_receiver.recv().unwrap();
                1
            })
            .unwrap();
        started_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        let queued = pool.try_spawn(|| 2).unwrap();

        assert!(matches!(
            pool.try_spawn(|| 3),
            Err(SpawnBlockingError::QueueFull)
        ));
        release_sender.send(()).unwrap();
        assert_eq!(wait(running), Ok(1));
        assert_eq!(wait(queued), Ok(2));
    }

    #[test]
    fn panicking_job_is_reported_without_stopping_pool_workers() {
        let pool = BlockingPool::new(1, 2).unwrap();
        let panicked = pool
            .try_spawn(|| -> () { panic!("blocking job failed") })
            .unwrap();
        assert_eq!(wait(panicked), Err(BlockingTaskError::Panicked));

        let completed = pool.try_spawn(|| 7).unwrap();
        assert_eq!(wait(completed), Ok(7));
    }

    #[test]
    fn rejects_zero_workers_or_queue_capacity() {
        assert!(BlockingPool::new(0, 1).is_err());
        assert!(BlockingPool::new(1, 0).is_err());
    }
}
