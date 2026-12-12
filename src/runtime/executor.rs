use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::blocking::{BlockingJoinHandle, BlockingPool, SpawnBlockingError};
use super::sync::{OneShotCanceled, OneShotReceiver, oneshot};
use super::timer::TimerWheel;
#[cfg(target_os = "linux")]
use super::{
    io::{IoControl, IoDriver},
    net::{TcpConnect, TcpListener, UdpSocket},
};

type TaskFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

struct ExecutorInner {
    queues: Vec<Mutex<VecDeque<Arc<Task>>>>,
    active: Mutex<HashMap<u64, Arc<Task>>>,
    timers: Mutex<TimerService>,
    next_task: AtomicU64,
    next_worker: AtomicUsize,
    next_timer: AtomicU64,
    shutdown: AtomicBool,
    sleep_lock: Mutex<()>,
    wake: Condvar,
    blocking_pool: Option<Arc<BlockingPool>>,
    #[cfg(target_os = "linux")]
    io: Option<Arc<IoControl>>,
}

struct TimerService {
    wheel: TimerWheel,
    wakers: HashMap<u64, Waker>,
}

struct Task {
    id: u64,
    worker: usize,
    future: Mutex<Option<TaskFuture>>,
    queued: AtomicBool,
    executor: Weak<ExecutorInner>,
}

pub(crate) struct Executor {
    inner: Arc<ExecutorInner>,
    workers: Vec<JoinHandle<()>>,
    blocking_pool: Arc<BlockingPool>,
    #[cfg(target_os = "linux")]
    io_driver: Option<IoDriver>,
}

pub(crate) struct TaskJoinHandle<T> {
    receiver: OneShotReceiver<T>,
}

pub(crate) struct Sleep {
    executor: Weak<ExecutorInner>,
    token: u64,
    deadline: Option<Instant>,
    registered: bool,
}

pub(crate) struct Timeout<F> {
    future: Pin<Box<F>>,
    sleep: Sleep,
}

#[derive(Clone)]
pub(crate) struct TimerHandle {
    executor: Weak<ExecutorInner>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TimerError {
    DeadlineOutOfRange,
    ExecutorStopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TimeoutError {
    Elapsed,
    Timer(TimerError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TaskJoinError;

impl Executor {
    pub(crate) fn new(worker_count: usize) -> io::Result<Self> {
        if worker_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "executor worker count must be nonzero",
            ));
        }

        let blocking_pool = Arc::new(BlockingPool::new(worker_count, 256)?);
        #[cfg(target_os = "linux")]
        let io_driver = Some(IoDriver::new()?);
        let mut inner = new_inner(worker_count);
        Arc::get_mut(&mut inner)
            .expect("executor state is not yet shared")
            .blocking_pool = Some(Arc::clone(&blocking_pool));
        #[cfg(target_os = "linux")]
        {
            Arc::get_mut(&mut inner)
                .expect("executor state is not yet shared")
                .io = io_driver.as_ref().map(IoDriver::control);
        }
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

        Ok(Self {
            inner,
            workers,
            blocking_pool,
            #[cfg(target_os = "linux")]
            io_driver,
        })
    }

    pub(crate) fn spawn<F>(&self, future: F) -> TaskJoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (sender, receiver) = oneshot();
        self.spawn_task(async move {
            let _ = sender.send(future.await);
        });
        TaskJoinHandle { receiver }
    }

    pub(super) fn sleep(&self, duration: Duration) -> Sleep {
        self.timer_handle().sleep(duration)
    }

    pub(super) fn timeout<F>(&self, future: F, duration: Duration) -> Timeout<F>
    where
        F: Future,
    {
        self.timer_handle().timeout(future, duration)
    }

    pub(crate) fn timer_handle(&self) -> TimerHandle {
        TimerHandle {
            executor: Arc::downgrade(&self.inner),
        }
    }

    pub(crate) fn block_on<F: Future>(&self, future: F) -> F::Output {
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = Box::pin(future);
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
            thread::park();
        }
    }

    pub(super) fn spawn_blocking<F, T>(
        &self,
        function: F,
    ) -> Result<BlockingJoinHandle<T>, SpawnBlockingError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.blocking_pool.try_spawn(function)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn tcp_listener(
        &self,
        address: impl std::net::ToSocketAddrs,
    ) -> io::Result<TcpListener> {
        let io = self.io_control()?;
        TcpListener::bind(io, address)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn tcp_connect(&self, address: std::net::SocketAddr) -> io::Result<TcpConnect> {
        Ok(TcpConnect::new(self.io_control()?, address))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn udp_socket(
        &self,
        address: impl std::net::ToSocketAddrs,
    ) -> io::Result<UdpSocket> {
        let io = self.io_control()?;
        UdpSocket::bind(io, address)
    }

    #[cfg(target_os = "linux")]
    fn io_control(&self) -> io::Result<Arc<IoControl>> {
        self.inner
            .io
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "reactor is unavailable"))
    }

    fn spawn_task<F>(&self, future: F)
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

impl TimerHandle {
    pub(crate) fn sleep(&self, duration: Duration) -> Sleep {
        let token = self
            .executor
            .upgrade()
            .map(|executor| executor.next_timer.fetch_add(1, Ordering::Relaxed))
            .unwrap_or(0);
        Sleep {
            executor: self.executor.clone(),
            token,
            deadline: Instant::now().checked_add(duration),
            registered: false,
        }
    }

    pub(crate) fn timeout<F>(&self, future: F, duration: Duration) -> Timeout<F>
    where
        F: Future,
    {
        Timeout {
            future: Box::pin(future),
            sleep: self.sleep(duration),
        }
    }
}

impl<T> Future for TaskJoinHandle<T> {
    type Output = Result<T, TaskJoinError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match Pin::new(&mut this.receiver).poll(context) {
            Poll::Ready(Ok(output)) => Poll::Ready(Ok(output)),
            Poll::Ready(Err(OneShotCanceled)) => Poll::Ready(Err(TaskJoinError)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Future for Sleep {
    type Output = Result<(), TimerError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(deadline) = this.deadline else {
            return Poll::Ready(Err(TimerError::DeadlineOutOfRange));
        };
        if Instant::now() >= deadline {
            return Poll::Ready(Ok(()));
        }
        let Some(executor) = this.executor.upgrade() else {
            return Poll::Ready(Err(TimerError::ExecutorStopped));
        };

        let _sleep_guard = lock(&executor.sleep_lock);
        if executor.shutdown.load(Ordering::Acquire) {
            return Poll::Ready(Err(TimerError::ExecutorStopped));
        }
        let mut timers = lock(&executor.timers);
        if !this.registered {
            timers.wheel.schedule(this.token, deadline);
            this.registered = true;
        }
        match timers.wakers.get_mut(&this.token) {
            Some(waker) if !waker.will_wake(context.waker()) => {
                *waker = context.waker().clone();
            }
            Some(_) => {}
            None => {
                timers.wakers.insert(this.token, context.waker().clone());
            }
        }
        executor.wake.notify_one();
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        let Some(executor) = self.executor.upgrade() else {
            return;
        };
        let _sleep_guard = lock(&executor.sleep_lock);
        let mut timers = lock(&executor.timers);
        timers.wheel.cancel(self.token);
        timers.wakers.remove(&self.token);
    }
}

impl<F: Future> Future for Timeout<F> {
    type Output = Result<F::Output, TimeoutError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Poll::Ready(output) = this.future.as_mut().poll(context) {
            return Poll::Ready(Ok(output));
        }
        match Pin::new(&mut this.sleep).poll(context) {
            Poll::Ready(Ok(())) => Poll::Ready(Err(TimeoutError::Elapsed)),
            Poll::Ready(Err(error)) => Poll::Ready(Err(TimeoutError::Timer(error))),
            Poll::Pending => Poll::Pending,
        }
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
        timers: Mutex::new(TimerService {
            wheel: TimerWheel::new(Duration::from_millis(1), 256),
            wakers: HashMap::new(),
        }),
        next_task: AtomicU64::new(0),
        next_worker: AtomicUsize::new(0),
        next_timer: AtomicU64::new(1),
        shutdown: AtomicBool::new(false),
        sleep_lock: Mutex::new(()),
        wake: Condvar::new(),
        blocking_pool: None,
        #[cfg(target_os = "linux")]
        io: None,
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

        let executor = self.executor.upgrade();
        let blocking_pool = executor
            .as_ref()
            .and_then(|executor| executor.blocking_pool.as_ref());
        let _blocking_guard = super::blocking::enter_pool(blocking_pool);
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

struct ThreadWaker(thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn worker_loop(executor: Arc<ExecutorInner>, worker: usize) {
    while !executor.shutdown.load(Ordering::Acquire) {
        wake_expired_timers(&executor);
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
        match next_timer_wait(&executor) {
            Some(timeout) => drop(wait_timeout(&executor.wake, sleep_guard, timeout)),
            None => drop(wait(&executor.wake, sleep_guard)),
        }
    }
}

fn next_timer_wait(executor: &ExecutorInner) -> Option<Duration> {
    lock(&executor.timers)
        .wheel
        .next_deadline()
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

fn wake_expired_timers(executor: &ExecutorInner) {
    let wakers = {
        let mut timers = lock(&executor.timers);
        timers
            .wheel
            .advance(Instant::now())
            .into_iter()
            .filter_map(|token| timers.wakers.remove(&token))
            .collect::<Vec<_>>()
    };
    for waker in wakers {
        waker.wake();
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

fn wait_timeout<'a>(
    condvar: &Condvar,
    guard: MutexGuard<'a, ()>,
    timeout: Duration,
) -> MutexGuard<'a, ()> {
    condvar
        .wait_timeout(guard, timeout)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .0
}

#[cfg(test)]
mod tests {
    use super::{
        Executor, Task, TaskJoinError, TaskJoinHandle, TimeoutError, new_inner, take_task,
    };
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Duration;

    struct WakeDuringPoll {
        polls: Arc<AtomicUsize>,
        completed: mpsc::Sender<()>,
    }

    struct PendingDrop {
        started: Option<mpsc::Sender<()>>,
        dropped: Arc<AtomicBool>,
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

    impl Future for PendingDrop {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            if let Some(started) = self.started.take() {
                started.send(()).unwrap();
            }
            Poll::Pending
        }
    }

    impl Drop for PendingDrop {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn workers_poll_tasks_and_honor_wakes_during_poll() {
        let executor = Executor::new(2).unwrap();
        let (completed, receiver) = mpsc::channel();
        let polls = Arc::new(AtomicUsize::new(0));
        drop(executor.spawn(WakeDuringPoll {
            polls: Arc::clone(&polls),
            completed,
        }));

        receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn external_wake_reschedules_a_pending_task() {
        let executor = Executor::new(1).unwrap();
        let (waker_sender, waker_receiver) = mpsc::channel();
        let (completed, receiver) = mpsc::channel();
        let polls = Arc::new(AtomicUsize::new(0));
        let task_polls = Arc::clone(&polls);
        let join = executor.spawn(async move {
            std::future::poll_fn(|context| {
                if task_polls.fetch_add(1, Ordering::SeqCst) == 0 {
                    waker_sender.send(context.waker().clone()).unwrap();
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            completed.send(()).unwrap();
        });

        let task_waker = waker_receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        task_waker.wake();
        receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert_eq!(wait_join(join), Ok(()));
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
            drop(executor.spawn(async move {
                completed.send(()).unwrap();
            }));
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

    #[test]
    fn join_handle_receives_task_output() {
        let executor = Executor::new(1).unwrap();
        let join = executor.spawn(async { 42 });
        assert_eq!(wait_join(join), Ok(42));
    }

    #[test]
    fn blocking_jobs_run_on_the_dedicated_pool() {
        let executor = Executor::new(1).unwrap();
        let blocking = executor
            .spawn_blocking(|| {
                std::thread::current()
                    .name()
                    .expect("blocking worker has a name")
                    .to_owned()
            })
            .unwrap();
        let result = wait_join(executor.spawn(blocking)).unwrap().unwrap();
        assert_eq!(result, "blank-blocking-0");
    }

    #[test]
    fn public_spawn_blocking_future_uses_the_current_runtime_pool() {
        let executor = Executor::new(1).unwrap();
        let task = executor.spawn(async { super::super::blocking::spawn_blocking(|| 42).await });
        assert_eq!(wait_join(task), Ok(Ok(42)));
    }

    #[test]
    fn sleep_wakes_a_task_after_its_deadline() {
        let executor = Executor::new(1).unwrap();
        let sleep = executor.sleep(Duration::from_millis(5));
        let join = executor.spawn(sleep);
        assert_eq!(wait_join(join), Ok(Ok(())));
    }

    #[test]
    fn timeout_reports_elapsed_and_preserves_completed_output() {
        let executor = Executor::new(1).unwrap();
        let never = executor.timeout(std::future::pending::<()>(), Duration::from_millis(5));
        assert_eq!(
            wait_join(executor.spawn(never)),
            Ok(Err(TimeoutError::Elapsed))
        );

        let completed = executor.timeout(async { 19 }, Duration::from_secs(1));
        assert_eq!(wait_join(executor.spawn(completed)), Ok(Ok(19)));
    }

    fn wait_join<T>(join: TaskJoinHandle<T>) -> Result<T, TaskJoinError> {
        let (wake_sender, wake_receiver) = mpsc::channel();
        let waker = Waker::from(Arc::new(ChannelWake(wake_sender)));
        let mut context = Context::from_waker(&waker);
        let mut join = std::pin::pin!(join);

        loop {
            match join.as_mut().poll(&mut context) {
                Poll::Ready(result) => return result,
                Poll::Pending => {
                    wake_receiver.recv_timeout(Duration::from_secs(2)).unwrap();
                }
            }
        }
    }

    #[test]
    fn join_handle_reports_executor_shutdown() {
        let executor = Executor::new(1).unwrap();
        let (started, started_receiver) = mpsc::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let join = executor.spawn(PendingDrop {
            started: Some(started),
            dropped: Arc::clone(&dropped),
        });
        started_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        drop(executor);
        assert!(dropped.load(Ordering::SeqCst));

        assert_eq!(wait_join(join), Err(TaskJoinError));
    }

    struct ChannelWake(mpsc::Sender<()>);

    impl Wake for ChannelWake {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }
}
