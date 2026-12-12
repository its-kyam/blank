use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Wake, Waker};
use std::thread::{self, JoinHandle};

type TaskFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

struct ExecutorInner {
    queues: Vec<Mutex<VecDeque<Arc<Task>>>>,
    active: Mutex<HashMap<u64, Arc<Task>>>,
    next_task: AtomicU64,
    next_worker: AtomicUsize,
    shutdown: AtomicBool,
    sleep_lock: Mutex<()>,
    wake: Condvar,
}

struct Task {
    id: u64,
    worker: usize,
    future: Mutex<Option<TaskFuture>>,
    queued: AtomicBool,
    executor: Weak<ExecutorInner>,
}

pub(super) struct Executor {
    inner: Arc<ExecutorInner>,
    workers: Vec<JoinHandle<()>>,
}

impl Executor {
    pub(super) fn new(worker_count: usize) -> io::Result<Self> {
        if worker_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "executor worker count must be nonzero",
            ));
        }

        let inner = new_inner(worker_count);
        let mut workers = Vec::with_capacity(worker_count);

        for index in 0..worker_count {
            let worker_inner = Arc::clone(&inner);
            match thread::Builder::new()
                .name(format!("blank-runtime-{index}"))
                .spawn(move || worker_loop(worker_inner, index))
            {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    signal_shutdown(&inner);
                    for worker in workers {
                        let _ = worker.join();
                    }
                    return Err(error);
                }
            }
        }

        Ok(Self { inner, workers })
    }

    pub(super) fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.inner.shutdown.load(Ordering::Acquire) {
            return;
        }

        let id = self.inner.next_task.fetch_add(1, Ordering::Relaxed);
        let worker =
            self.inner.next_worker.fetch_add(1, Ordering::Relaxed) % self.inner.queues.len();
        let task = Arc::new(Task {
            id,
            worker,
            future: Mutex::new(Some(Box::pin(future))),
            queued: AtomicBool::new(false),
            executor: Arc::downgrade(&self.inner),
        });
        lock(&self.inner.active).insert(id, Arc::clone(&task));
        task.enqueue();
    }
}

fn signal_shutdown(executor: &ExecutorInner) {
    let _sleep_guard = lock(&executor.sleep_lock);
    executor.shutdown.store(true, Ordering::Release);
    executor.wake.notify_all();
}

fn new_inner(worker_count: usize) -> Arc<ExecutorInner> {
    Arc::new(ExecutorInner {
        queues: (0..worker_count)
            .map(|_| Mutex::new(VecDeque::new()))
            .collect(),
        active: Mutex::new(HashMap::new()),
        next_task: AtomicU64::new(0),
        next_worker: AtomicUsize::new(0),
        shutdown: AtomicBool::new(false),
        sleep_lock: Mutex::new(()),
        wake: Condvar::new(),
    })
}

impl Drop for Executor {
    fn drop(&mut self) {
        signal_shutdown(&self.inner);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }

        let mut active = lock(&self.inner.active);
        for (_, task) in active.drain() {
            task.cancel();
        }
    }
}

impl Task {
    fn enqueue(self: &Arc<Self>) {
        let Some(executor) = self.executor.upgrade() else {
            return;
        };
        if executor.shutdown.load(Ordering::Acquire) || self.queued.swap(true, Ordering::AcqRel) {
            return;
        }

        let _sleep_guard = lock(&executor.sleep_lock);
        if executor.shutdown.load(Ordering::Acquire) {
            self.queued.store(false, Ordering::Release);
            return;
        }

        lock(&executor.queues[self.worker]).push_back(Arc::clone(self));
        executor.wake.notify_one();
    }

    fn poll(self: &Arc<Self>) {
        let waker = Waker::from(Arc::clone(self));
        let mut context = Context::from_waker(&waker);
        let mut future = lock(&self.future);
        let Some(pending) = future.as_mut() else {
            return;
        };

        if pending.as_mut().poll(&mut context).is_ready() {
            future.take();
            drop(future);
            if let Some(executor) = self.executor.upgrade() {
                lock(&executor.active).remove(&self.id);
            }
        }
    }

    fn cancel(&self) {
        lock(&self.future).take();
    }
}

impl Wake for Task {
    fn wake(self: Arc<Self>) {
        self.enqueue();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.enqueue();
    }
}

fn worker_loop(executor: Arc<ExecutorInner>, worker: usize) {
    while !executor.shutdown.load(Ordering::Acquire) {
        if let Some(task) = take_task(&executor, worker) {
            task.queued.store(false, Ordering::Release);
            task.poll();
            continue;
        }

        let sleep_guard = lock(&executor.sleep_lock);
        if executor.shutdown.load(Ordering::Acquire) {
            break;
        }
        if has_work(&executor) {
            drop(sleep_guard);
            continue;
        }
        drop(wait(&executor.wake, sleep_guard));
    }
}

fn take_task(executor: &ExecutorInner, worker: usize) -> Option<Arc<Task>> {
    if let Some(task) = lock(&executor.queues[worker]).pop_back() {
        return Some(task);
    }
    for offset in 1..executor.queues.len() {
        let victim = (worker + offset) % executor.queues.len();
        if let Some(task) = lock(&executor.queues[victim]).pop_front() {
            return Some(task);
        }
    }
    None
}

fn has_work(executor: &ExecutorInner) -> bool {
    executor.queues.iter().any(|queue| !lock(queue).is_empty())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait<'a>(condvar: &Condvar, guard: MutexGuard<'a, ()>) -> MutexGuard<'a, ()> {
    condvar
        .wait(guard)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{Executor, Task, new_inner, take_task};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use std::time::Duration;

    struct WakeDuringPoll {
        polls: Arc<AtomicUsize>,
        completed: mpsc::Sender<()>,
    }

    impl Future for WakeDuringPoll {
        type Output = ();

        fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
            if self.polls.fetch_add(1, Ordering::SeqCst) == 0 {
                context.waker().wake_by_ref();
                Poll::Pending
            } else {
                self.completed.send(()).unwrap();
                Poll::Ready(())
            }
        }
    }

    #[test]
    fn workers_poll_tasks_and_honor_wakes_during_poll() {
        let executor = Executor::new(2).unwrap();
        let (completed, receiver) = mpsc::channel();
        let polls = Arc::new(AtomicUsize::new(0));
        executor.spawn(WakeDuringPoll {
            polls: Arc::clone(&polls),
            completed,
        });

        receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rejects_zero_workers() {
        assert!(Executor::new(0).is_err());
    }

    #[test]
    fn executes_spawned_tasks_across_workers() {
        let executor = Executor::new(3).unwrap();
        let (completed, receiver) = mpsc::channel();
        for _ in 0..32 {
            let completed = completed.clone();
            executor.spawn(async move {
                completed.send(()).unwrap();
            });
        }
        drop(completed);

        for _ in 0..32 {
            receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        }
    }

    #[test]
    fn idle_worker_steals_from_another_local_queue() {
        let executor = new_inner(2);
        let task = Arc::new(Task {
            id: 17,
            worker: 0,
            future: Mutex::new(None),
            queued: AtomicBool::new(true),
            executor: Arc::downgrade(&executor),
        });
        super::lock(&executor.queues[0]).push_back(Arc::clone(&task));

        assert_eq!(take_task(&executor, 1).unwrap().id, 17);
    }
}
