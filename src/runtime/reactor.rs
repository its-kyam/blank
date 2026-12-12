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

#[cfg(target_os = "linux")]
pub(crate) use epoll::{EpollReactor, EpollWaker};

#[cfg(target_os = "linux")]
pub(crate) fn new_reactor() -> io::Result<Box<dyn Reactor>> {
    Ok(Box::new(EpollReactor::new()?))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn new_reactor() -> io::Result<Box<dyn Reactor>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Blank's reactor backend is not implemented for this platform yet",
    ))
}
