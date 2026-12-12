use super::{Interest, Reactor, ReactorEvent, ReadyEvent, Token};
use crate::runtime::timer::TimerWheel;
use std::collections::HashMap;
use std::ffi::{c_int, c_long, c_short, c_uint, c_void};
use std::io;
use std::ptr;
use std::time::{Duration, Instant};

const EVFILT_READ: c_short = -1;
const EVFILT_WRITE: c_short = -2;
const EV_ADD: u16 = 0x0001;
const EV_DELETE: u16 = 0x0002;
const EV_CLEAR: u16 = 0x0020;
const EV_EOF: u16 = 0x8000;
const EV_ERROR: u16 = 0x4000;
const MAX_EVENTS: usize = 128;

#[repr(C)]
#[derive(Clone, Copy)]
struct Kevent {
    ident: usize,
    filter: c_short,
    flags: u16,
    fflags: c_uint,
    data: i64,
    udata: *mut c_void,
}

#[repr(C)]
struct Timespec {
    seconds: c_long,
    nanoseconds: c_long,
}

struct Registration {
    token: Token,
    interest: Interest,
}

unsafe extern "C" {
    fn kqueue() -> c_int;
    fn kevent(
        queue: c_int,
        changes: *const Kevent,
        change_count: c_int,
        events: *mut Kevent,
        event_count: c_int,
        timeout: *const Timespec,
    ) -> c_int;
    fn close(descriptor: c_int) -> c_int;
}

pub(crate) struct KqueueReactor {
    descriptor: c_int,
    registrations: HashMap<usize, Registration>,
    timers: TimerWheel,
}

impl KqueueReactor {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: kqueue takes no arguments and returns a new owned descriptor.
        let descriptor = unsafe { kqueue() };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            descriptor,
            registrations: HashMap::new(),
            timers: TimerWheel::new(Duration::from_millis(1), 256),
        })
    }

    fn apply_changes(&mut self, changes: &[Kevent]) -> io::Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let no_wait = Timespec {
            seconds: 0,
            nanoseconds: 0,
        };
        // SAFETY: `changes` is initialized and readable for `change_count` entries;
        // a null event list with a zero event count is valid when applying changes.
        let result = unsafe {
            kevent(
                self.descriptor,
                changes.as_ptr(),
                c_int::try_from(changes.len()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "too many kqueue changes")
                })?,
                ptr::null_mut(),
                0,
                &no_wait,
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn filter_change(descriptor: usize, filter: c_short, flags: u16) -> Kevent {
        Kevent {
            ident: descriptor,
            filter,
            flags,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        }
    }
}

impl Reactor for KqueueReactor {
    fn register(&mut self, descriptor: usize, token: Token, interest: Interest) -> io::Result<()> {
        if !interest.readable && !interest.writable {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "at least one kqueue interest is required",
            ));
        }
        if self.registrations.contains_key(&descriptor) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "descriptor is already registered",
            ));
        }

        let mut changes = Vec::with_capacity(2);
        if interest.readable {
            changes.push(Self::filter_change(
                descriptor,
                EVFILT_READ,
                EV_ADD | EV_CLEAR,
            ));
        }
        if interest.writable {
            changes.push(Self::filter_change(
                descriptor,
                EVFILT_WRITE,
                EV_ADD | EV_CLEAR,
            ));
        }
        self.apply_changes(&changes)?;
        self.registrations
            .insert(descriptor, Registration { token, interest });
        Ok(())
    }

    fn modify(&mut self, descriptor: usize, token: Token, interest: Interest) -> io::Result<()> {
        let Some(current) = self.registrations.get(&descriptor) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "descriptor is not registered",
            ));
        };

        let mut changes = Vec::with_capacity(2);
        for (filter, was_interested, is_interested) in [
            (EVFILT_READ, current.interest.readable, interest.readable),
            (EVFILT_WRITE, current.interest.writable, interest.writable),
        ] {
            if is_interested {
                changes.push(Self::filter_change(descriptor, filter, EV_ADD | EV_CLEAR));
            } else if was_interested {
                changes.push(Self::filter_change(descriptor, filter, EV_DELETE));
            }
        }
        self.apply_changes(&changes)?;
        self.registrations
            .insert(descriptor, Registration { token, interest });
        Ok(())
    }

    fn deregister(&mut self, descriptor: usize) -> io::Result<()> {
        let Some(registration) = self.registrations.remove(&descriptor) else {
            return Ok(());
        };
        let mut changes = Vec::with_capacity(2);
        if registration.interest.readable {
            changes.push(Self::filter_change(descriptor, EVFILT_READ, EV_DELETE));
        }
        if registration.interest.writable {
            changes.push(Self::filter_change(descriptor, EVFILT_WRITE, EV_DELETE));
        }
        self.apply_changes(&changes)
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
            let requested_wait =
                wait_deadline.map(|deadline| deadline.saturating_duration_since(now));
            let timer_wait = self
                .timers
                .next_deadline()
                .map(|deadline| deadline.saturating_duration_since(now));
            let timeout = match (requested_wait, timer_wait) {
                (Some(requested), Some(timer)) => Some(requested.min(timer)),
                (Some(requested), None) => Some(requested),
                (None, timer) => timer,
            };
            let timeout = timeout.map(duration_to_timespec);
            let timeout_ptr = timeout
                .as_ref()
                .map_or(ptr::null(), |value| value as *const Timespec);
            let mut ready = [Kevent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: ptr::null_mut(),
            }; MAX_EVENTS];
            // SAFETY: `ready` provides writable storage for MAX_EVENTS events, the
            // queue descriptor is owned by this reactor, and the optional timeout lives
            // until the call returns.
            let count = unsafe {
                kevent(
                    self.descriptor,
                    ptr::null(),
                    0,
                    ready.as_mut_ptr(),
                    MAX_EVENTS as c_int,
                    timeout_ptr,
                )
            };
            if count < 0 {
                return Err(io::Error::last_os_error());
            }

            let mut grouped = HashMap::<Token, ReadyEvent>::new();
            for event in ready.into_iter().take(count as usize) {
                let Some(registration) = self.registrations.get(&event.ident) else {
                    continue;
                };
                let entry = grouped.entry(registration.token).or_insert(ReadyEvent {
                    token: registration.token,
                    readable: false,
                    writable: false,
                    closed: false,
                });
                match event.filter {
                    EVFILT_READ => entry.readable = true,
                    EVFILT_WRITE => entry.writable = true,
                    _ => {}
                }
                entry.closed |= event.flags & (EV_EOF | EV_ERROR) != 0;
            }

            let mut events = grouped
                .into_values()
                .map(ReactorEvent::Ready)
                .collect::<Vec<_>>();
            events.extend(
                self.timers
                    .advance(Instant::now())
                    .into_iter()
                    .map(|token| ReactorEvent::Timeout(Token(token))),
            );
            if !events.is_empty()
                || wait_deadline.is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Ok(events);
            }
        }
    }
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec {
        seconds: duration.as_secs().min(c_long::MAX as u64) as c_long,
        nanoseconds: duration.subsec_nanos() as c_long,
    }
}

impl Drop for KqueueReactor {
    fn drop(&mut self) {
        // SAFETY: this reactor owns the descriptor created by kqueue and closes it
        // exactly once when dropped.
        let _ = unsafe { close(self.descriptor) };
    }
}

#[cfg(test)]
mod tests {
    use super::{Interest, KqueueReactor, Reactor, ReactorEvent, Token};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    #[test]
    fn reports_edge_triggered_socket_readiness() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let _client = TcpStream::connect(address).unwrap();
        let descriptor = listener.as_raw_fd() as usize;
        let mut reactor = KqueueReactor::new().unwrap();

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
        reactor.deregister(descriptor).unwrap();
    }
}
