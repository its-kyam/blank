use super::{Interest, Reactor, ReactorEvent, ReadyEvent, Token};
use crate::runtime::timer::TimerWheel;
use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WAIT_TIMEOUT: u32 = 258;
const INFINITE: u32 = u32::MAX;
const WAKE_KEY: usize = usize::MAX;

type Handle = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateIoCompletionPort(
        file: Handle,
        existing_port: Handle,
        completion_key: usize,
        concurrency: u32,
    ) -> Handle;
    fn GetQueuedCompletionStatus(
        port: Handle,
        transferred: *mut u32,
        completion_key: *mut usize,
        overlapped: *mut *mut c_void,
        milliseconds: u32,
    ) -> i32;
    fn PostQueuedCompletionStatus(
        port: Handle,
        transferred: u32,
        completion_key: usize,
        overlapped: *mut c_void,
    ) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetLastError() -> u32;
}

struct CompletionPort(usize);

#[derive(Clone)]
pub(crate) struct IocpWaker {
    port: Arc<CompletionPort>,
}

struct Registration {
    token: Token,
    interest: Interest,
}

pub(crate) struct IocpReactor {
    port: Arc<CompletionPort>,
    registrations: HashMap<usize, Registration>,
    associations: HashMap<usize, Token>,
    descriptors: HashMap<Token, usize>,
    timers: TimerWheel,
}

impl IocpReactor {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: INVALID_HANDLE_VALUE requests a new completion port; the returned
        // handle is owned by this reactor and closed when its last Arc is dropped.
        let port = unsafe { CreateIoCompletionPort(usize::MAX as Handle, ptr::null_mut(), 0, 0) };
        if port.is_null() {
            return Err(last_os_error());
        }
        Ok(Self {
            port: Arc::new(CompletionPort(port as usize)),
            registrations: HashMap::new(),
            associations: HashMap::new(),
            descriptors: HashMap::new(),
            timers: TimerWheel::new(Duration::from_millis(1), 256),
        })
    }

    pub(crate) fn waker(&self) -> IocpWaker {
        IocpWaker {
            port: Arc::clone(&self.port),
        }
    }
}

impl IocpWaker {
    pub(crate) fn wake(&self) -> io::Result<()> {
        // SAFETY: the completion port is owned by the shared handle and remains open
        // for the duration of this call; a null OVERLAPPED marks an explicit wake.
        let result = unsafe {
            PostQueuedCompletionStatus(self.port.0 as Handle, 0, WAKE_KEY, ptr::null_mut())
        };
        if result == 0 {
            Err(last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Reactor for IocpReactor {
    fn register(&mut self, descriptor: usize, token: Token, interest: Interest) -> io::Result<()> {
        if self.registrations.contains_key(&descriptor) || self.descriptors.contains_key(&token) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "descriptor or token is already registered",
            ));
        }
        if token.0 as usize == WAKE_KEY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "completion token is reserved for reactor wakeups",
            ));
        }
        if let Some(associated_token) = self.associations.get(&descriptor) {
            if *associated_token != token {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "an associated descriptor cannot change its completion key",
                ));
            }
        } else {
            let handle = descriptor as Handle;
            // SAFETY: the completion port and handle are valid syscall arguments;
            // Windows associates the handle and records the supplied completion key.
            let port = unsafe {
                CreateIoCompletionPort(handle, self.port.0 as Handle, token.0 as usize, 0)
            };
            if port.is_null() {
                return Err(last_os_error());
            }
            if port as usize != self.port.0 {
                return Err(io::Error::other(
                    "descriptor was associated with a different completion port",
                ));
            }
            self.associations.insert(descriptor, token);
        }
        self.registrations
            .insert(descriptor, Registration { token, interest });
        self.descriptors.insert(token, descriptor);
        Ok(())
    }

    fn modify(&mut self, descriptor: usize, token: Token, interest: Interest) -> io::Result<()> {
        let Some(registration) = self.registrations.get_mut(&descriptor) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "descriptor is not registered",
            ));
        };
        if registration.token != token {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "completion-port keys cannot be changed after association",
            ));
        }
        registration.interest = interest;
        Ok(())
    }

    fn deregister(&mut self, descriptor: usize) -> io::Result<()> {
        if let Some(registration) = self.registrations.remove(&descriptor) {
            self.descriptors.remove(&registration.token);
        }
        Ok(())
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
            let milliseconds = timeout.map_or(INFINITE, duration_to_milliseconds);
            let mut transferred = 0u32;
            let mut completion_key = 0usize;
            let mut overlapped = ptr::null_mut();
            // SAFETY: output pointers reference live stack variables and the completion
            // port is kept open by the reactor for the entire blocking call.
            let succeeded = unsafe {
                GetQueuedCompletionStatus(
                    self.port.0 as Handle,
                    &mut transferred,
                    &mut completion_key,
                    &mut overlapped,
                    milliseconds,
                )
            };

            let mut events = Vec::new();
            let mut woke = false;
            if succeeded == 0 {
                let error = last_os_error();
                if error.raw_os_error() != Some(WAIT_TIMEOUT as i32) && overlapped.is_null() {
                    return Err(error);
                }
                if error.raw_os_error() != Some(WAIT_TIMEOUT as i32) {
                    self.push_completion(completion_key, true, &mut events);
                }
            } else if completion_key == WAKE_KEY {
                woke = true;
            } else {
                self.push_completion(completion_key, false, &mut events);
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

impl IocpReactor {
    fn push_completion(&self, completion_key: usize, failed: bool, events: &mut Vec<ReactorEvent>) {
        let token = Token(completion_key as u64);
        let Some(descriptor) = self.descriptors.get(&token) else {
            return;
        };
        let Some(registration) = self.registrations.get(descriptor) else {
            return;
        };
        events.push(ReactorEvent::Ready(ReadyEvent {
            token,
            readable: registration.interest.readable,
            writable: registration.interest.writable,
            closed: failed,
        }));
    }
}

fn duration_to_milliseconds(duration: Duration) -> u32 {
    duration
        .as_nanos()
        .div_ceil(1_000_000)
        .min((INFINITE - 1) as u128) as u32
}

fn last_os_error() -> io::Error {
    // SAFETY: GetLastError has no preconditions and returns this thread's last Win32 error.
    let code = unsafe { GetLastError() };
    io::Error::from_raw_os_error(code as i32)
}

impl Drop for CompletionPort {
    fn drop(&mut self) {
        // SAFETY: the shared completion-port wrapper owns this handle and closes it
        // exactly once after the reactor and all wake handles have been dropped.
        let _ = unsafe { CloseHandle(self.0 as Handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn timeout_waits_are_rounded_up_to_milliseconds() {
        assert_eq!(duration_to_milliseconds(Duration::ZERO), 0);
        assert_eq!(duration_to_milliseconds(Duration::from_nanos(1)), 1);
        assert_eq!(duration_to_milliseconds(Duration::from_millis(3)), 3);
    }

    #[test]
    fn expired_timer_is_returned_without_waiting() {
        let mut reactor = IocpReactor::new().unwrap();
        let token = Token(17);
        reactor.schedule_timeout(token, Duration::ZERO).unwrap();
        assert_eq!(
            reactor.poll(Some(Duration::ZERO)).unwrap(),
            vec![ReactorEvent::Timeout(token)]
        );
    }

    #[test]
    fn explicit_wakeup_interrupts_an_indefinite_poll() {
        let mut reactor = IocpReactor::new().unwrap();
        let waker = reactor.waker();
        let wake_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            waker.wake().unwrap();
        });
        assert!(reactor.poll(None).unwrap().is_empty());
        wake_thread.join().unwrap();
    }
}
