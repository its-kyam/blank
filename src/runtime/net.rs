use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream};
use std::net::{ToSocketAddrs, UdpSocket as StdUdpSocket};
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use super::io::{IoControl, IoStatus};
use super::reactor::Interest;

struct Readiness {
    io: Arc<IoControl>,
    descriptor: usize,
    token: super::reactor::Token,
    status: Arc<IoStatus>,
    armed: bool,
}

impl Readiness {
    fn new(io: Arc<IoControl>, descriptor: usize) -> io::Result<Self> {
        Ok(Self {
            token: io.allocate_token()?,
            io,
            descriptor,
            status: Arc::new(IoStatus::default()),
            armed: false,
        })
    }

    fn arm(&mut self, interest: Interest, context: &Context<'_>) -> io::Result<()> {
        self.io.arm(
            self.descriptor,
            self.token,
            interest,
            Arc::clone(&self.status),
            context.waker().clone(),
        )?;
        self.armed = true;
        Ok(())
    }

    fn disarm(&mut self) {
        if self.armed {
            self.armed = false;
            let _ = self.io.deregister(self.descriptor, self.token);
        }
    }
}

impl Drop for Readiness {
    fn drop(&mut self) {
        self.disarm();
    }
}

pub(crate) struct TcpListener {
    inner: StdTcpListener,
    readiness: Readiness,
}

pub(crate) struct TcpStream {
    inner: StdTcpStream,
    readiness: Readiness,
}

pub(crate) struct UdpSocket {
    inner: StdUdpSocket,
    readiness: Readiness,
}

pub(crate) struct TcpAccept<'a> {
    listener: &'a mut TcpListener,
}

pub(crate) struct TcpRead<'a> {
    stream: &'a mut TcpStream,
    buffer: &'a mut [u8],
}

pub(crate) struct TcpWriteAll<'a> {
    stream: &'a mut TcpStream,
    buffer: &'a [u8],
    offset: usize,
}

pub(crate) struct TcpConnect {
    io: Arc<IoControl>,
    address: SocketAddr,
    stream: Option<StdTcpStream>,
    readiness: Option<Readiness>,
}

pub(crate) struct UdpRecvFrom<'a> {
    socket: &'a mut UdpSocket,
    buffer: &'a mut [u8],
}

pub(crate) struct UdpSendTo<'a> {
    socket: &'a mut UdpSocket,
    buffer: &'a [u8],
    address: SocketAddr,
}

impl TcpListener {
    pub(crate) fn bind(io: Arc<IoControl>, address: impl ToSocketAddrs) -> io::Result<Self> {
        let inner = StdTcpListener::bind(address)?;
        inner.set_nonblocking(true)?;
        let readiness = Readiness::new(io, inner.as_raw_fd() as usize)?;
        Ok(Self { inner, readiness })
    }

    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    pub(crate) fn accept(&mut self) -> TcpAccept<'_> {
        TcpAccept { listener: self }
    }
}

impl TcpStream {
    fn from_parts(inner: StdTcpStream, readiness: Readiness) -> Self {
        Self { inner, readiness }
    }

    pub(crate) fn read<'a>(&'a mut self, buffer: &'a mut [u8]) -> TcpRead<'a> {
        TcpRead {
            stream: self,
            buffer,
        }
    }

    pub(crate) fn write_all<'a>(&'a mut self, buffer: &'a [u8]) -> TcpWriteAll<'a> {
        TcpWriteAll {
            stream: self,
            buffer,
            offset: 0,
        }
    }
}

impl UdpSocket {
    pub(crate) fn bind(io: Arc<IoControl>, address: impl ToSocketAddrs) -> io::Result<Self> {
        let inner = StdUdpSocket::bind(address)?;
        inner.set_nonblocking(true)?;
        let readiness = Readiness::new(io, inner.as_raw_fd() as usize)?;
        Ok(Self { inner, readiness })
    }

    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    pub(crate) fn recv_from<'a>(&'a mut self, buffer: &'a mut [u8]) -> UdpRecvFrom<'a> {
        UdpRecvFrom {
            socket: self,
            buffer,
        }
    }

    pub(crate) fn send_to<'a>(
        &'a mut self,
        buffer: &'a [u8],
        address: SocketAddr,
    ) -> UdpSendTo<'a> {
        UdpSendTo {
            socket: self,
            buffer,
            address,
        }
    }
}

impl TcpConnect {
    pub(crate) fn new(io: Arc<IoControl>, address: SocketAddr) -> Self {
        Self {
            io,
            address,
            stream: None,
            readiness: None,
        }
    }

    fn disarm(&mut self) {
        if let Some(readiness) = &mut self.readiness {
            readiness.disarm();
        }
    }

    fn finish(&mut self) -> TcpStream {
        let stream = self.stream.take().expect("connected stream is present");
        let readiness = self.readiness.take().expect("stream readiness is present");
        TcpStream::from_parts(stream, readiness)
    }
}

impl Future for TcpAccept<'_> {
    type Output = io::Result<(TcpStream, SocketAddr)>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let listener = &mut self.get_mut().listener;
        if let Some(error) = listener.readiness.status.take_error() {
            listener.readiness.disarm();
            return Poll::Ready(Err(error));
        }

        match listener.inner.accept() {
            Ok((stream, address)) => {
                listener.readiness.disarm();
                if let Err(error) = stream.set_nonblocking(true) {
                    return Poll::Ready(Err(error));
                }
                let readiness = match Readiness::new(
                    Arc::clone(&listener.readiness.io),
                    stream.as_raw_fd() as usize,
                ) {
                    Ok(readiness) => readiness,
                    Err(error) => return Poll::Ready(Err(error)),
                };
                Poll::Ready(Ok((TcpStream::from_parts(stream, readiness), address)))
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                match listener.readiness.arm(
                    Interest {
                        readable: true,
                        writable: false,
                    },
                    context,
                ) {
                    Ok(()) => Poll::Pending,
                    Err(error) => Poll::Ready(Err(error)),
                }
            }
            Err(error) => {
                listener.readiness.disarm();
                Poll::Ready(Err(error))
            }
        }
    }
}

impl Drop for TcpAccept<'_> {
    fn drop(&mut self) {
        self.listener.readiness.disarm();
    }
}

impl Future for TcpRead<'_> {
    type Output = io::Result<usize>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(error) = this.stream.readiness.status.take_error() {
            this.stream.readiness.disarm();
            return Poll::Ready(Err(error));
        }

        match this.stream.inner.read(this.buffer) {
            Ok(bytes_read) => {
                this.stream.readiness.disarm();
                Poll::Ready(Ok(bytes_read))
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                match this.stream.readiness.arm(
                    Interest {
                        readable: true,
                        writable: false,
                    },
                    context,
                ) {
                    Ok(()) => Poll::Pending,
                    Err(error) => Poll::Ready(Err(error)),
                }
            }
            Err(error) => {
                this.stream.readiness.disarm();
                Poll::Ready(Err(error))
            }
        }
    }
}

impl Drop for TcpRead<'_> {
    fn drop(&mut self) {
        self.stream.readiness.disarm();
    }
}

impl Future for TcpWriteAll<'_> {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(error) = this.stream.readiness.status.take_error() {
            this.stream.readiness.disarm();
            return Poll::Ready(Err(error));
        }

        while this.offset < this.buffer.len() {
            match this.stream.inner.write(&this.buffer[this.offset..]) {
                Ok(0) => {
                    this.stream.readiness.disarm();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write the complete buffer",
                    )));
                }
                Ok(bytes_written) => this.offset += bytes_written,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return match this.stream.readiness.arm(
                        Interest {
                            readable: false,
                            writable: true,
                        },
                        context,
                    ) {
                        Ok(()) => Poll::Pending,
                        Err(error) => Poll::Ready(Err(error)),
                    };
                }
                Err(error) => {
                    this.stream.readiness.disarm();
                    return Poll::Ready(Err(error));
                }
            }
        }

        this.stream.readiness.disarm();
        Poll::Ready(Ok(()))
    }
}

impl Drop for TcpWriteAll<'_> {
    fn drop(&mut self) {
        self.stream.readiness.disarm();
    }
}

impl Future for TcpConnect {
    type Output = io::Result<TcpStream>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(error) = this
            .readiness
            .as_ref()
            .and_then(|readiness| readiness.status.take_error())
        {
            this.disarm();
            return Poll::Ready(Err(error));
        }

        if this.stream.is_none() {
            match super::sys::tcp_connect(this.address) {
                Ok((stream, true)) => {
                    let readiness =
                        match Readiness::new(Arc::clone(&this.io), stream.as_raw_fd() as usize) {
                            Ok(readiness) => readiness,
                            Err(error) => return Poll::Ready(Err(error)),
                        };
                    this.stream = Some(stream);
                    this.readiness = Some(readiness);
                    return Poll::Ready(Ok(this.finish()));
                }
                Ok((stream, false)) => {
                    let readiness =
                        match Readiness::new(Arc::clone(&this.io), stream.as_raw_fd() as usize) {
                            Ok(readiness) => readiness,
                            Err(error) => return Poll::Ready(Err(error)),
                        };
                    this.stream = Some(stream);
                    this.readiness = Some(readiness);
                }
                Err(error) => return Poll::Ready(Err(error)),
            }
        }

        if this
            .readiness
            .as_ref()
            .is_some_and(|readiness| readiness.status.take_ready())
        {
            let result = super::sys::tcp_connect_result(
                this.stream.as_ref().expect("connecting stream is present"),
            );
            if let Err(error) = result {
                this.disarm();
                return Poll::Ready(Err(error));
            }
            this.disarm();
            return Poll::Ready(Ok(this.finish()));
        }

        let readiness = this
            .readiness
            .as_mut()
            .expect("connecting stream readiness is present");
        match readiness.arm(
            Interest {
                readable: false,
                writable: true,
            },
            context,
        ) {
            Ok(()) => Poll::Pending,
            Err(error) => Poll::Ready(Err(error)),
        }
    }
}

impl Drop for TcpConnect {
    fn drop(&mut self) {
        self.disarm();
    }
}

impl Future for UdpRecvFrom<'_> {
    type Output = io::Result<(usize, SocketAddr)>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(error) = this.socket.readiness.status.take_error() {
            this.socket.readiness.disarm();
            return Poll::Ready(Err(error));
        }
        match this.socket.inner.recv_from(this.buffer) {
            Ok(result) => {
                this.socket.readiness.disarm();
                Poll::Ready(Ok(result))
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                match this.socket.readiness.arm(
                    Interest {
                        readable: true,
                        writable: false,
                    },
                    context,
                ) {
                    Ok(()) => Poll::Pending,
                    Err(error) => Poll::Ready(Err(error)),
                }
            }
            Err(error) => {
                this.socket.readiness.disarm();
                Poll::Ready(Err(error))
            }
        }
    }
}

impl Drop for UdpRecvFrom<'_> {
    fn drop(&mut self) {
        self.socket.readiness.disarm();
    }
}

impl Future for UdpSendTo<'_> {
    type Output = io::Result<usize>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(error) = this.socket.readiness.status.take_error() {
            this.socket.readiness.disarm();
            return Poll::Ready(Err(error));
        }
        match this.socket.inner.send_to(this.buffer, this.address) {
            Ok(bytes_sent) => {
                this.socket.readiness.disarm();
                Poll::Ready(Ok(bytes_sent))
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                match this.socket.readiness.arm(
                    Interest {
                        readable: false,
                        writable: true,
                    },
                    context,
                ) {
                    Ok(()) => Poll::Pending,
                    Err(error) => Poll::Ready(Err(error)),
                }
            }
            Err(error) => {
                this.socket.readiness.disarm();
                Poll::Ready(Err(error))
            }
        }
    }
}

impl Drop for UdpSendTo<'_> {
    fn drop(&mut self) {
        self.socket.readiness.disarm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::executor::{Executor, TaskJoinHandle};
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

    fn wait_join<T>(join: TaskJoinHandle<T>) -> Result<T, crate::runtime::executor::TaskJoinError> {
        let (sender, receiver) = mpsc::channel();
        let waker = Waker::from(Arc::new(NotifyWake(sender)));
        let mut context = Context::from_waker(&waker);
        let mut join = std::pin::pin!(join);
        loop {
            match Pin::new(&mut join).poll(&mut context) {
                Poll::Ready(result) => return result,
                Poll::Pending => receiver.recv_timeout(Duration::from_secs(2)).unwrap(),
            }
        }
    }

    #[test]
    fn tcp_listener_accepts_and_exchanges_data() {
        let executor = Executor::new(2).unwrap();
        let mut listener = executor
            .tcp_listener("127.0.0.1:0")
            .expect("listener should bind");
        let address = listener.local_addr().unwrap();
        let server = executor.spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut buffer = [0; 4];
            let count = stream.read(&mut buffer).await?;
            stream.write_all(&buffer[..count]).await?;
            Ok::<_, io::Error>(buffer[..count].to_vec())
        });

        let mut client = StdTcpStream::connect(address).unwrap();
        client.write_all(b"ping").unwrap();
        let mut response = [0; 4];
        client.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"ping");
        assert_eq!(wait_join(server).unwrap().unwrap(), b"ping");
    }

    #[test]
    fn tcp_listener_accepts_one_thousand_concurrent_connections() {
        const CONNECTION_COUNT: usize = 1_024;

        let executor = Executor::new(4).unwrap();
        let mut listener = executor.tcp_listener("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = executor.spawn(async move {
            let mut accepted = Vec::with_capacity(CONNECTION_COUNT);
            for _ in 0..CONNECTION_COUNT {
                accepted.push(listener.accept().await?.0);
            }
            Ok::<_, io::Error>(accepted.len())
        });

        let clients = (0..CONNECTION_COUNT)
            .map(|_| StdTcpStream::connect(address).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            wait_join(server).unwrap().unwrap(),
            CONNECTION_COUNT,
            "all open client connections should be accepted"
        );
        drop(clients);
    }

    #[test]
    fn tcp_connect_completes_through_reactor_readiness() {
        let executor = Executor::new(2).unwrap();
        let listener = executor.tcp_listener("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = executor.spawn(async move {
            let mut listener = listener;
            let (mut stream, _) = listener.accept().await?;
            let mut buffer = [0; 4];
            let count = stream.read(&mut buffer).await?;
            stream.write_all(&buffer[..count]).await?;
            Ok::<_, io::Error>(buffer[..count].to_vec())
        });
        let connect = executor.tcp_connect(address).unwrap();
        let client = executor.spawn(async move {
            let mut stream = connect.await?;
            stream.write_all(b"echo").await?;
            let mut buffer = [0; 4];
            let count = stream.read(&mut buffer).await?;
            Ok::<_, io::Error>(buffer[..count].to_vec())
        });

        assert_eq!(wait_join(client).unwrap().unwrap(), b"echo");
        assert_eq!(wait_join(server).unwrap().unwrap(), b"echo");
    }

    #[test]
    fn cancelled_accept_can_be_armed_again() {
        let executor = Executor::new(1).unwrap();
        let mut listener = executor.tcp_listener("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut cancelled = Box::pin(listener.accept());
        assert!(cancelled.as_mut().poll(&mut context).is_pending());
        drop(cancelled);

        let _client = StdTcpStream::connect(address).unwrap();
        let mut accept = std::pin::pin!(listener.accept());
        assert!(matches!(
            accept.as_mut().poll(&mut context),
            Poll::Ready(Ok(_))
        ));
    }

    #[test]
    fn tcp_connect_reports_connection_refusal() {
        let executor = Executor::new(1).unwrap();
        let probe = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let address = probe.local_addr().unwrap();
        drop(probe);
        let connect = executor.tcp_connect(address).unwrap();
        let join = executor.spawn(async move { connect.await.map(|_| ()) });

        let error = wait_join(join).unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn udp_sockets_send_and_receive_datagrams() {
        let executor = Executor::new(2).unwrap();
        let receiver = executor.udp_socket("127.0.0.1:0").unwrap();
        let address = receiver.local_addr().unwrap();
        let receiver = executor.spawn(async move {
            let mut receiver = receiver;
            let mut buffer = [0; 16];
            let (count, _) = receiver.recv_from(&mut buffer).await?;
            Ok::<_, io::Error>(buffer[..count].to_vec())
        });
        let sender = executor.udp_socket("127.0.0.1:0").unwrap();
        let sender = executor.spawn(async move {
            let mut sender = sender;
            sender.send_to(b"datagram", address).await
        });

        assert_eq!(wait_join(sender).unwrap().unwrap(), 8);
        assert_eq!(wait_join(receiver).unwrap().unwrap(), b"datagram");
    }
}
