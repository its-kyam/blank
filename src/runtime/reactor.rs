use std::io;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Token(pub(crate) u64);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Interest {
    pub(crate) readable: bool,
    pub(crate) writable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReadyEvent {
    pub(crate) token: Token,
    pub(crate) readable: bool,
    pub(crate) writable: bool,
    pub(crate) closed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReactorEvent {
    Ready(ReadyEvent),
    Timeout(Token),
}

pub(crate) trait Reactor {
    fn register(&mut self, descriptor: usize, token: Token, interest: Interest) -> io::Result<()>;

    fn modify(&mut self, descriptor: usize, token: Token, interest: Interest) -> io::Result<()>;

    fn deregister(&mut self, descriptor: usize) -> io::Result<()>;

    fn schedule_timeout(&mut self, token: Token, after: Duration) -> io::Result<()>;

    fn cancel_timeout(&mut self, token: Token);

    fn poll(&mut self, max_wait: Option<Duration>) -> io::Result<Vec<ReactorEvent>>;
}

#[cfg(target_os = "linux")]
mod epoll;
#[cfg(target_os = "windows")]
mod iocp;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod kqueue;

#[cfg(target_os = "linux")]
pub(crate) use epoll::{EpollReactor, EpollWaker};
#[cfg(target_os = "windows")]
pub(crate) use iocp::IocpReactor;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
pub(crate) use kqueue::KqueueReactor;

#[cfg(target_os = "linux")]
pub(crate) fn new_reactor() -> io::Result<Box<dyn Reactor>> {
    Ok(Box::new(EpollReactor::new()?))
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
pub(crate) fn new_reactor() -> io::Result<Box<dyn Reactor>> {
    Ok(Box::new(KqueueReactor::new()?))
}

#[cfg(target_os = "windows")]
pub(crate) fn new_reactor() -> io::Result<Box<dyn Reactor>> {
    Ok(Box::new(IocpReactor::new()?))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
pub(crate) fn new_reactor() -> io::Result<Box<dyn Reactor>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Blank's reactor backend is not implemented for this platform yet",
    ))
}
