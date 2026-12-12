use super::{Interest, Reactor, ReactorEvent, ReadyEvent, Token};
use crate::runtime::timer::TimerWheel;
use std::ffi::c_int;
use std::io;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const EPOLL_CLOEXEC: c_int = 0x80000;
const EFD_CLOEXEC: c_int = 0x80000;
const EFD_NONBLOCK: c_int = 0x800;
const EPOLL_CTL_ADD: c_int = 1;
const EPOLL_CTL_DEL: c_int = 2;
const EPOLL_CTL_MOD: c_int = 3;
const EPOLLIN: u32 = 0x001;
const EPOLLPRI: u32 = 0x002;
const EPOLLOUT: u32 = 0x004;
const EPOLLERR: u32 = 0x008;
const EPOLLHUP: u32 = 0x010;
const EPOLLRDHUP: u32 = 0x2000;
const EPOLLET: u32 = 1 << 31;
const MAX_EVENTS: usize = 128;
const WAKE_TOKEN: u64 = u64::MAX;
const EAGAIN: i32 = 11;
const EINTR: i32 = 4;

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct EpollEvent {
    events: u32,
    data: u64,
}

unsafe extern "C" {
    fn epoll_create1(flags: c_int) -> c_int;
    fn eventfd(initial_value: u32, flags: c_int) -> c_int;
    fn epoll_ctl(epoll_fd: c_int, operation: c_int, fd: c_int, event: *mut EpollEvent) -> c_int;
    fn epoll_wait(
        epoll_fd: c_int,
        events: *mut EpollEvent,
        max_events: c_int,
        timeout_ms: c_int,
    ) -> c_int;
    fn read(fd: c_int, buffer: *mut u8, count: usize) -> isize;
    fn write(fd: c_int, buffer: *const u8, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

pub(crate) struct EpollReactor {
    descriptor: c_int,
    wake_descriptor: Arc<WakeDescriptor>,
    timers: TimerWheel,
}

struct WakeDescriptor(c_int);

#[derive(Clone)]
pub(crate) struct EpollWaker {
    descriptor: Arc<WakeDescriptor>,
}

impl EpollReactor {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: epoll_create1 takes only an integer flag and returns a new owned fd.
        let descriptor = unsafe { epoll_create1(EPOLL_CLOEXEC) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: eventfd takes an initial counter and flags, returning a new owned fd.
        let wake_descriptor = unsafe { eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC) };
        if wake_descriptor < 0 {
            let error = io::Error::last_os_error();
            // SAFETY: this reactor owns the descriptor created above.
            let _ = unsafe { close(descriptor) };
            return Err(error);
        }

        let mut reactor = Self {
            descriptor,
            wake_descriptor: Arc::new(WakeDescriptor(wake_descriptor)),
            timers: TimerWheel::new(Duration::from_millis(1), 256),
        };
        reactor.control(
            EPOLL_CTL_ADD,
            wake_descriptor as usize,
            Token(WAKE_TOKEN),
            Interest {
                readable: true,
                writable: false,
            },
        )?;
        Ok(reactor)
    }

    pub(crate) fn waker(&self) -> EpollWaker {
        EpollWaker {
            descriptor: Arc::clone(&self.wake_descriptor),
        }
    }

    fn drain_wakeup(&self) -> io::Result<()> {
        loop {
            let mut value = 0u64;
            // SAFETY: `value` provides writable storage for one eventfd counter read.
            let result = unsafe {
                read(
                    self.wake_descriptor.0,
                    (&mut value as *mut u64).cast::<u8>(),
                    std::mem::size_of::<u64>(),
                )
            };
            if result == std::mem::size_of::<u64>() as isize {
                continue;
            }
            if result < 0 {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(EAGAIN) => return Ok(()),
                    Some(EINTR) => continue,
                    _ => return Err(error),
                }
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eventfd returned an incomplete counter",
            ));
        }
    }

    fn control(
        &mut self,
        operation: c_int,
        descriptor: usize,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        let descriptor = c_int::try_from(descriptor).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "file descriptor is outside the Linux fd range",
            )
        })?;
        let mut event = EpollEvent {
            events: EPOLLET
                | if interest.readable {
                    EPOLLIN | EPOLLRDHUP
                } else {
                    0
                }
                | if interest.writable { EPOLLOUT } else { 0 },
            data: token.0,
        };

        // SAFETY: the reactor fd and target fd are valid descriptors, and `event`
        // points to a live epoll_event for ADD/MOD; DEL accepts a null event pointer.
        let result = unsafe {
            epoll_ctl(
                self.descriptor,
                operation,
                descriptor,
                if operation == EPOLL_CTL_DEL {
                    ptr::null_mut()
                } else {
                    &mut event
                },
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl EpollWaker {
    pub(crate) fn wake(&self) -> io::Result<()> {
        let value = 1u64;
        // SAFETY: `value` points to eight readable bytes for the duration of the write.
        let result = unsafe {
            write(
                self.descriptor.0,
                (&value as *const u64).cast::<u8>(),
                std::mem::size_of::<u64>(),
            )
        };
        if result == std::mem::size_of::<u64>() as isize {
            return Ok(());
        }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(EAGAIN) {
                return Ok(());
            }
            return Err(error);
        }
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "eventfd accepted an incomplete counter",
        ))
    }
}

impl Reactor for EpollReactor {
    fn register(&mut self, descriptor: usize, token: Token, interest: Interest) -> io::Result<()> {
        self.control(EPOLL_CTL_ADD, descriptor, token, interest)
    }

    fn modify(&mut self, descriptor: usize, token: Token, interest: Interest) -> io::Result<()> {
        self.control(EPOLL_CTL_MOD, descriptor, token, interest)
    }

    fn deregister(&mut self, descriptor: usize) -> io::Result<()> {
        self.control(EPOLL_CTL_DEL, descriptor, Token(0), Interest::default())
    }

    fn schedule_timeout(&mut self, token: Token, after: Duration) -> io::Result<()> {
        let deadline = Instant::now().checked_add(after).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "timer deadline is out of range",
            )
        })?;
        self.timers.schedule(token.0, deadline);
        Ok(())
    }

    fn cancel_timeout(&mut self, token: Token) {
        self.timers.cancel(token.0);
    }

    fn poll(&mut self, max_wait: Option<Duration>) -> io::Result<Vec<ReactorEvent>> {
        let wait_deadline = max_wait.and_then(|duration| Instant::now().checked_add(duration));

        loop {
            let now = Instant::now();
            let max_wait = wait_deadline.map(|deadline| deadline.saturating_duration_since(now));
            let timer_wait = self
                .timers
                .next_deadline()
                .map(|deadline| deadline.saturating_duration_since(now));
            let timeout = match (max_wait, timer_wait) {
                (Some(max_wait), Some(timer_wait)) => Some(max_wait.min(timer_wait)),
                (Some(max_wait), None) => Some(max_wait),
                (None, timer_wait) => timer_wait,
            };
            let timeout_ms = timeout.map_or(-1, |duration| {
                duration
                    .as_nanos()
                    .div_ceil(1_000_000)
                    .min(c_int::MAX as u128) as c_int
            });

            let mut ready = vec![EpollEvent::default(); MAX_EVENTS];
            // SAFETY: `ready` provides writable storage for MAX_EVENTS initialized event
            // slots, the epoll fd is owned by this reactor, and the timeout is valid.
            let count = unsafe {
                epoll_wait(
                    self.descriptor,
                    ready.as_mut_ptr(),
                    MAX_EVENTS as c_int,
                    timeout_ms,
                )
            };
            if count < 0 {
                return Err(io::Error::last_os_error());
            }

            let mut events = Vec::with_capacity(count as usize);
            let mut woke = false;
            for event in ready.into_iter().take(count as usize) {
                // SAFETY: each selected event was initialized by epoll_wait; the structure
                // is packed, so its fields must be read with unaligned pointer reads.
                let flags = unsafe { ptr::addr_of!(event.events).read_unaligned() };
                // SAFETY: `event` is an initialized packed epoll_event returned by the
                // kernel, and an unaligned read is valid for its u64 token field.
                let token = unsafe { ptr::addr_of!(event.data).read_unaligned() };
                if token == WAKE_TOKEN {
                    self.drain_wakeup()?;
                    woke = true;
                    continue;
                }
                events.push(ReactorEvent::Ready(ReadyEvent {
                    token: Token(token),
                    readable: flags & (EPOLLIN | EPOLLPRI | EPOLLRDHUP) != 0,
                    writable: flags & EPOLLOUT != 0,
                    closed: flags & (EPOLLERR | EPOLLHUP) != 0,
                }));
            }

            events.extend(
                self.timers
                    .advance(Instant::now())
                    .into_iter()
                    .map(|token| ReactorEvent::Timeout(Token(token))),
            );
            if !events.is_empty()
                || woke
                || wait_deadline.is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Ok(events);
            }
        }
    }
}

impl Drop for EpollReactor {
    fn drop(&mut self) {
        // SAFETY: this reactor owns the descriptor created by epoll_create1 and closes
        // it exactly once when dropped.
        let _ = unsafe { close(self.descriptor) };
    }
}

impl Drop for WakeDescriptor {
    fn drop(&mut self) {
        // SAFETY: the shared wake descriptor owns this eventfd and closes it once when
        // the reactor and all wake handles have been dropped.
        let _ = unsafe { close(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::{EpollReactor, Interest, Reactor, ReactorEvent, Token};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    #[test]
    fn reports_edge_triggered_socket_readiness() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let _client = TcpStream::connect(address).unwrap();
        let descriptor = listener.as_raw_fd() as usize;
        let mut reactor = EpollReactor::new().unwrap();

        reactor
            .register(
                descriptor,
                Token(42),
                Interest {
                    readable: true,
                    writable: false,
                },
            )
            .unwrap();
        let events = reactor.poll(Some(Duration::from_secs(1))).unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            ReactorEvent::Ready(ready) if ready.token == Token(42) && ready.readable
        )));

        reactor
            .modify(
                descriptor,
                Token(43),
                Interest {
                    readable: true,
                    writable: false,
                },
            )
            .unwrap();
        reactor.deregister(descriptor).unwrap();
    }

    #[test]
    fn poll_wakes_for_timer_wheel_deadlines() {
        let mut reactor = EpollReactor::new().unwrap();
        reactor
            .schedule_timeout(Token(9), Duration::from_millis(5))
            .unwrap();
        let events = reactor.poll(Some(Duration::from_secs(1))).unwrap();
        assert!(events.contains(&ReactorEvent::Timeout(Token(9))));
    }

    #[test]
    fn wake_handle_interrupts_poll_and_keeps_its_descriptor_alive() {
        let mut reactor = EpollReactor::new().unwrap();
        let waker = reactor.waker();
        let thread_waker = waker.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            thread_waker.wake().unwrap();
        });

        assert!(reactor.poll(None).unwrap().is_empty());
        thread.join().unwrap();
        drop(reactor);
        waker.wake().unwrap();
    }
}
