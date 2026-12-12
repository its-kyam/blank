use std::io;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct IoStatus {
    state: Mutex<IoStatusState>,
}

#[derive(Default)]
struct IoStatusState {
    ready: bool,
    error: Option<io::Error>,
}

impl IoStatus {
    fn reset(&self) {
        let mut state = lock(&self.state);
        state.ready = false;
        state.error = None;
    }

    fn mark_ready(&self) {
        lock(&self.state).ready = true;
    }

    fn set_error(&self, error: io::Error) {
        lock(&self.state).error = Some(error);
    }

    pub(super) fn take_ready(&self) -> bool {
        std::mem::take(&mut lock(&self.state).ready)
    }

    pub(super) fn take_error(&self) -> Option<io::Error> {
        lock(&self.state).error.take()
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::IoStatus;
    use crate::runtime::reactor::{
        EpollReactor, EpollWaker, Interest, Reactor, ReactorEvent, Token,
    };
    use std::collections::HashMap;
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::task::Waker;
    use std::thread::{self, JoinHandle};

    enum Command {
        Arm {
            descriptor: usize,
            token: Token,
            interest: Interest,
            status: Arc<IoStatus>,
            waker: Waker,
        },
        Deregister {
            descriptor: usize,
            token: Token,
        },
        Shutdown,
    }

    struct Registration {
        descriptor: usize,
        status: Arc<IoStatus>,
        waker: Option<Waker>,
    }

    pub(crate) struct IoControl {
        commands: Sender<Command>,
        waker: EpollWaker,
        next_token: AtomicU64,
    }

    pub(crate) struct IoDriver {
        control: Arc<IoControl>,
        thread: Option<JoinHandle<()>>,
    }

    impl IoDriver {
        pub(crate) fn new() -> io::Result<Self> {
            let reactor = EpollReactor::new()?;
            let waker = reactor.waker();
            let (commands, receiver) = mpsc::channel();
            let thread = thread::Builder::new()
                .name("blank-reactor".to_owned())
                .spawn(move || drive(reactor, receiver))?;
            Ok(Self {
                control: Arc::new(IoControl {
                    commands,
                    waker,
                    next_token: AtomicU64::new(1),
                }),
                thread: Some(thread),
            })
        }

        pub(crate) fn control(&self) -> Arc<IoControl> {
            Arc::clone(&self.control)
        }
    }

    impl Drop for IoDriver {
        fn drop(&mut self) {
            let _ = self.control.commands.send(Command::Shutdown);
            let _ = self.control.waker.wake();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl IoControl {
        pub(crate) fn allocate_token(&self) -> io::Result<Token> {
            let token = self
                .next_token
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                    (current < u64::MAX).then_some(current.wrapping_add(1))
                })
                .map_err(|_| io::Error::other("reactor token space exhausted"))?;
            Ok(Token(token))
        }

        pub(crate) fn arm(
            &self,
            descriptor: usize,
            token: Token,
            interest: Interest,
            status: Arc<IoStatus>,
            waker: Waker,
        ) -> io::Result<()> {
            status.reset();
            self.commands
                .send(Command::Arm {
                    descriptor,
                    token,
                    interest,
                    status,
                    waker,
                })
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "reactor has stopped"))?;
            self.waker.wake()
        }

        pub(crate) fn deregister(&self, descriptor: usize, token: Token) -> io::Result<()> {
            self.commands
                .send(Command::Deregister { descriptor, token })
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "reactor has stopped"))?;
            self.waker.wake()
        }
    }

    fn drive(mut reactor: EpollReactor, receiver: Receiver<Command>) {
        let mut registrations = HashMap::<Token, Registration>::new();
        loop {
            loop {
                match receiver.try_recv() {
                    Ok(Command::Arm {
                        descriptor,
                        token,
                        interest,
                        status,
                        waker,
                    }) => {
                        let result = if registrations.contains_key(&token) {
                            reactor.modify(descriptor, token, interest)
                        } else {
                            reactor.register(descriptor, token, interest)
                        };
                        match result {
                            Ok(()) => {
                                registrations.insert(
                                    token,
                                    Registration {
                                        descriptor,
                                        status,
                                        waker: Some(waker),
                                    },
                                );
                            }
                            Err(error) => {
                                if let Some(registration) = registrations.remove(&token) {
                                    let _ = reactor.deregister(registration.descriptor);
                                }
                                status.set_error(error);
                                waker.wake();
                            }
                        }
                    }
                    Ok(Command::Deregister { descriptor, token }) => {
                        if let Some(registration) = registrations.remove(&token) {
                            let _ = reactor.deregister(registration.descriptor);
                        } else {
                            let _ = reactor.deregister(descriptor);
                        }
                    }
                    Ok(Command::Shutdown) => return,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            }

            match reactor.poll(None) {
                Ok(events) => {
                    for event in events {
                        let ReactorEvent::Ready(ready) = event else {
                            continue;
                        };
                        let Some(registration) = registrations.get_mut(&ready.token) else {
                            continue;
                        };
                        registration.status.mark_ready();
                        if let Some(waker) = registration.waker.take() {
                            waker.wake();
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    for (_, registration) in registrations.drain() {
                        registration.status.set_error(io::Error::new(
                            error.kind(),
                            format!("reactor failed: {error}"),
                        ));
                        if let Some(waker) = registration.waker {
                            waker.wake();
                        }
                    }
                    return;
                }
            }
        }
    }
}

pub(crate) use platform::{IoControl, IoDriver};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
