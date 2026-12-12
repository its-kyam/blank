use std::collections::VecDeque;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

static NEXT_WAITER_ID: AtomicU64 = AtomicU64::new(1);

struct OneShotState<T> {
    value: Option<T>,
    sender_alive: bool,
    receiver_alive: bool,
    waker: Option<Waker>,
}

pub(super) struct OneShotSender<T> {
    shared: Arc<Mutex<OneShotState<T>>>,
    completed: bool,
}

pub(super) struct OneShotReceiver<T> {
    shared: Arc<Mutex<OneShotState<T>>>,
}

pub(super) fn oneshot<T>() -> (OneShotSender<T>, OneShotReceiver<T>) {
    let shared = Arc::new(Mutex::new(OneShotState {
        value: None,
        sender_alive: true,
        receiver_alive: true,
        waker: None,
    }));
    (
        OneShotSender {
            shared: Arc::clone(&shared),
            completed: false,
        },
        OneShotReceiver { shared },
    )
}

impl<T> OneShotSender<T> {
    pub(super) fn send(mut self, value: T) -> Result<(), T> {
        let waker = {
            let mut state = lock(&self.shared);
            state.sender_alive = false;
            if !state.receiver_alive {
                self.completed = true;
                return Err(value);
            }
            state.value = Some(value);
            state.waker.take()
        };
        self.completed = true;
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }
}

impl<T> Drop for OneShotSender<T> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let waker = {
            let mut state = lock(&self.shared);
            state.sender_alive = false;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Future for OneShotReceiver<T> {
    type Output = Result<T, OneShotCanceled>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.shared);
        if let Some(value) = state.value.take() {
            return Poll::Ready(Ok(value));
        }
        if !state.sender_alive {
            return Poll::Ready(Err(OneShotCanceled));
        }
        if state
            .waker
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(context.waker()))
        {
            state.waker = Some(context.waker().clone());
        }
        Poll::Pending
    }
}

impl<T> Drop for OneShotReceiver<T> {
    fn drop(&mut self) {
        let mut state = lock(&self.shared);
        state.receiver_alive = false;
        state.value.take();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct OneShotCanceled;

struct ChannelState<T> {
    queue: VecDeque<T>,
    senders: usize,
    receiver_alive: bool,
    receiver_waker: Option<Waker>,
}

pub(super) struct MpscSender<T> {
    shared: Arc<Mutex<ChannelState<T>>>,
}

pub(super) struct MpscReceiver<T> {
    shared: Arc<Mutex<ChannelState<T>>>,
}

pub(super) fn mpsc<T>() -> (MpscSender<T>, MpscReceiver<T>) {
    let shared = Arc::new(Mutex::new(ChannelState {
        queue: VecDeque::new(),
        senders: 1,
        receiver_alive: true,
        receiver_waker: None,
    }));
    (
        MpscSender {
            shared: Arc::clone(&shared),
        },
        MpscReceiver { shared },
    )
}

impl<T> Clone for MpscSender<T> {
    fn clone(&self) -> Self {
        lock(&self.shared).senders += 1;
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> MpscSender<T> {
    pub(super) fn send(&self, value: T) -> Result<(), T> {
        let waker = {
            let mut state = lock(&self.shared);
            if !state.receiver_alive {
                return Err(value);
            }
            state.queue.push_back(value);
            state.receiver_waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }
}

impl<T> Drop for MpscSender<T> {
    fn drop(&mut self) {
        let waker = {
            let mut state = lock(&self.shared);
            state.senders -= 1;
            (state.senders == 0)
                .then(|| state.receiver_waker.take())
                .flatten()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> MpscReceiver<T> {
    pub(super) fn recv(&mut self) -> MpscRecv<'_, T> {
        MpscRecv { receiver: self }
    }
}

impl<T> Drop for MpscReceiver<T> {
    fn drop(&mut self) {
        let mut state = lock(&self.shared);
        state.receiver_alive = false;
        state.queue.clear();
    }
}

pub(super) struct MpscRecv<'a, T> {
    receiver: &'a mut MpscReceiver<T>,
}

impl<T> Future for MpscRecv<'_, T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.receiver.shared);
        if let Some(value) = state.queue.pop_front() {
            return Poll::Ready(Some(value));
        }
        if state.senders == 0 {
            return Poll::Ready(None);
        }
        if state
            .receiver_waker
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(context.waker()))
        {
            state.receiver_waker = Some(context.waker().clone());
        }
        Poll::Pending
    }
}

struct AsyncMutexState<T> {
    value: Option<T>,
    waiters: VecDeque<(u64, Waker)>,
}

pub(super) struct AsyncMutex<T> {
    shared: Arc<Mutex<AsyncMutexState<T>>>,
}

pub(super) struct AsyncMutexGuard<'a, T> {
    mutex: &'a AsyncMutex<T>,
    value: Option<T>,
}

pub(super) struct AsyncMutexLock<'a, T> {
    mutex: &'a AsyncMutex<T>,
    waiter_id: u64,
}

impl<T> AsyncMutex<T> {
    pub(super) fn new(value: T) -> Self {
        Self {
            shared: Arc::new(Mutex::new(AsyncMutexState {
                value: Some(value),
                waiters: VecDeque::new(),
            })),
        }
    }

    pub(super) fn lock(&self) -> AsyncMutexLock<'_, T> {
        AsyncMutexLock {
            mutex: self,
            waiter_id: NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl<'a, T> Future for AsyncMutexLock<'a, T> {
    type Output = AsyncMutexGuard<'a, T>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut state = lock(&this.mutex.shared);
        let at_front = state
            .waiters
            .front()
            .is_some_and(|(id, _)| *id == this.waiter_id);
        if state.value.is_some() && (state.waiters.is_empty() || at_front) {
            if at_front {
                state.waiters.pop_front();
            }
            return Poll::Ready(AsyncMutexGuard {
                mutex: this.mutex,
                value: state.value.take(),
            });
        }

        if let Some((_, waker)) = state
            .waiters
            .iter_mut()
            .find(|(id, _)| *id == this.waiter_id)
        {
            if !waker.will_wake(context.waker()) {
                *waker = context.waker().clone();
            }
        } else {
            state
                .waiters
                .push_back((this.waiter_id, context.waker().clone()));
        }
        Poll::Pending
    }
}

impl<T> Drop for AsyncMutexLock<'_, T> {
    fn drop(&mut self) {
        let waker = {
            let mut state = lock(&self.mutex.shared);
            let was_front = state
                .waiters
                .front()
                .is_some_and(|(id, _)| *id == self.waiter_id);
            state.waiters.retain(|(id, _)| *id != self.waiter_id);
            if was_front && state.value.is_some() {
                state.waiters.front().map(|(_, waker)| waker.clone())
            } else {
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Deref for AsyncMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value.as_ref().expect("locked value is present")
    }
}

impl<T> DerefMut for AsyncMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value.as_mut().expect("locked value is present")
    }
}

impl<T> Drop for AsyncMutexGuard<'_, T> {
    fn drop(&mut self) {
        let waker = {
            let mut state = lock(&self.mutex.shared);
            state.value = self.value.take();
            state.waiters.pop_front().map(|(_, waker)| waker)
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct SemaphoreState {
    permits: usize,
    waiters: VecDeque<(u64, Waker)>,
}

pub(super) struct Semaphore {
    shared: Arc<Mutex<SemaphoreState>>,
}

pub(super) struct SemaphoreAcquire<'a> {
    semaphore: &'a Semaphore,
    waiter_id: u64,
}

pub(super) struct SemaphorePermit<'a> {
    semaphore: &'a Semaphore,
}

impl Semaphore {
    pub(super) fn new(permits: usize) -> Self {
        Self {
            shared: Arc::new(Mutex::new(SemaphoreState {
                permits,
                waiters: VecDeque::new(),
            })),
        }
    }

    pub(super) fn acquire(&self) -> SemaphoreAcquire<'_> {
        SemaphoreAcquire {
            semaphore: self,
            waiter_id: NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl<'a> Future for SemaphoreAcquire<'a> {
    type Output = SemaphorePermit<'a>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut state = lock(&this.semaphore.shared);
        let at_front = state
            .waiters
            .front()
            .is_some_and(|(id, _)| *id == this.waiter_id);
        if state.permits > 0 && (state.waiters.is_empty() || at_front) {
            if at_front {
                state.waiters.pop_front();
            }
            state.permits -= 1;
            return Poll::Ready(SemaphorePermit {
                semaphore: this.semaphore,
            });
        }

        if let Some((_, waker)) = state
            .waiters
            .iter_mut()
            .find(|(id, _)| *id == this.waiter_id)
        {
            if !waker.will_wake(context.waker()) {
                *waker = context.waker().clone();
            }
        } else {
            state
                .waiters
                .push_back((this.waiter_id, context.waker().clone()));
        }
        Poll::Pending
    }
}

impl Drop for SemaphoreAcquire<'_> {
    fn drop(&mut self) {
        let waker = {
            let mut state = lock(&self.semaphore.shared);
            let was_front = state
                .waiters
                .front()
                .is_some_and(|(id, _)| *id == self.waiter_id);
            state.waiters.retain(|(id, _)| *id != self.waiter_id);
            if was_front && state.permits > 0 {
                state.waiters.front().map(|(_, waker)| waker.clone())
            } else {
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Drop for SemaphorePermit<'_> {
    fn drop(&mut self) {
        let waker = {
            let mut state = lock(&self.semaphore.shared);
            state.permits += 1;
            state.waiters.front().map(|(_, waker)| waker.clone())
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{AsyncMutex, Semaphore, mpsc, oneshot};
    use std::future::Future;
    use std::pin::{Pin, pin};
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct NotifyWake(std::sync::mpsc::Sender<()>);

    impl Wake for NotifyWake {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    fn make_context(waker: &Waker) -> Context<'_> {
        Context::from_waker(waker)
    }

    #[test]
    fn oneshot_delivers_values_and_reports_sender_cancellation() {
        let (sender, mut receiver) = oneshot();
        sender.send(42).unwrap();
        let waker = Waker::noop();
        let mut context = make_context(waker);
        assert!(matches!(
            Pin::new(&mut receiver).poll(&mut context),
            Poll::Ready(Ok(42))
        ));

        let (sender, mut receiver) = oneshot::<u8>();
        drop(sender);
        let waker = Waker::noop();
        let mut context = make_context(waker);
        assert!(matches!(
            Pin::new(&mut receiver).poll(&mut context),
            Poll::Ready(Err(_))
        ));
    }

    #[test]
    fn oneshot_wakes_a_receiver_waiting_for_a_value() {
        let (sender, mut receiver) = oneshot();
        let (waker_sender, waker_receiver) = std::sync::mpsc::channel();
        let waker = Waker::from(Arc::new(NotifyWake(waker_sender)));
        let mut context = make_context(&waker);
        assert!(Pin::new(&mut receiver).poll(&mut context).is_pending());
        sender.send(8).unwrap();
        waker_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        assert!(matches!(
            Pin::new(&mut receiver).poll(&mut context),
            Poll::Ready(Ok(8))
        ));
    }

    #[test]
    fn mpsc_delivers_queued_values_and_closes_after_last_sender() {
        let (sender, mut receiver) = mpsc();
        let second = sender.clone();
        sender.send(1).unwrap();
        second.send(2).unwrap();
        drop(sender);
        drop(second);

        let waker = Waker::noop();
        let mut context = make_context(waker);
        assert!(matches!(
            pin!(receiver.recv()).poll(&mut context),
            Poll::Ready(Some(1))
        ));
        assert!(matches!(
            pin!(receiver.recv()).poll(&mut context),
            Poll::Ready(Some(2))
        ));
        assert!(matches!(
            pin!(receiver.recv()).poll(&mut context),
            Poll::Ready(None)
        ));
    }

    #[test]
    fn mpsc_wakes_a_receiver_when_a_sender_sends() {
        let (sender, mut receiver) = mpsc();
        let (waker_sender, waker_receiver) = std::sync::mpsc::channel();
        let waker = Waker::from(Arc::new(NotifyWake(waker_sender)));
        let mut context = make_context(&waker);
        let mut receive = pin!(receiver.recv());
        assert!(receive.as_mut().poll(&mut context).is_pending());
        sender.send(13).unwrap();
        waker_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        assert!(matches!(
            receive.as_mut().poll(&mut context),
            Poll::Ready(Some(13))
        ));
    }

    #[test]
    fn async_mutex_returns_guarded_value() {
        let mutex = AsyncMutex::new(3);
        let mut future = pin!(mutex.lock());
        let waker = Waker::noop();
        let mut context = make_context(waker);
        let Poll::Ready(mut guard) = future.as_mut().poll(&mut context) else {
            panic!("uncontended mutex should be ready");
        };
        *guard += 4;
        drop(guard);
        let mut future = pin!(mutex.lock());
        let Poll::Ready(guard) = future.as_mut().poll(&mut context) else {
            panic!("released mutex should be ready");
        };
        assert_eq!(*guard, 7);
    }

    #[test]
    fn semaphore_permit_releases_a_waiting_acquisition() {
        let semaphore = Semaphore::new(1);
        let mut first = pin!(semaphore.acquire());
        let mut second = pin!(semaphore.acquire());
        let waker = Waker::noop();
        let mut context = make_context(waker);
        let Poll::Ready(permit) = first.as_mut().poll(&mut context) else {
            panic!("initial permit should be ready");
        };
        assert!(second.as_mut().poll(&mut context).is_pending());
        drop(permit);
        assert!(second.as_mut().poll(&mut context).is_ready());
    }

    #[test]
    fn cancelling_front_semaphore_waiter_wakes_next_waiter() {
        let semaphore = Semaphore::new(1);
        let mut first = Box::pin(semaphore.acquire());
        let mut no_op_context = make_context(Waker::noop());
        let Poll::Ready(permit) = first.as_mut().poll(&mut no_op_context) else {
            panic!("initial permit should be ready");
        };
        drop(first);

        let mut cancelled = Box::pin(semaphore.acquire());
        assert!(cancelled.as_mut().poll(&mut no_op_context).is_pending());
        let (waker_sender, waker_receiver) = std::sync::mpsc::channel();
        let waker = Waker::from(Arc::new(NotifyWake(waker_sender)));
        let mut waiting_context = make_context(&waker);
        let mut waiting = Box::pin(semaphore.acquire());
        assert!(waiting.as_mut().poll(&mut waiting_context).is_pending());

        drop(permit);
        drop(cancelled);
        waker_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        assert!(waiting.as_mut().poll(&mut waiting_context).is_ready());
    }
}
