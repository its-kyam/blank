use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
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
