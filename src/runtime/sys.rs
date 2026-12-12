use std::ffi::{c_int, c_uint, c_void};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};

const AF_INET: c_int = 2;
const AF_INET6: c_int = 10;
const SOCK_STREAM: c_int = 1;
const SOCK_NONBLOCK: c_int = 0x800;
const SOCK_CLOEXEC: c_int = 0x80000;
const IPPROTO_TCP: c_int = 6;
const EINPROGRESS: i32 = 115;
const SOL_SOCKET: c_int = 1;
const SO_ERROR: c_int = 4;

#[repr(C)]
struct SockAddrIn {
    family: u16,
    port: u16,
    address: u32,
    zero: [u8; 8],
}

#[repr(C)]
struct SockAddrIn6 {
    family: u16,
    port: u16,
    flow_info: u32,
    address: [u8; 16],
    scope_id: u32,
}

unsafe extern "C" {
    fn socket(domain: c_int, socket_type: c_int, protocol: c_int) -> c_int;
    fn connect(descriptor: c_int, address: *const c_void, length: c_uint) -> c_int;
    fn getsockopt(
        descriptor: c_int,
        level: c_int,
        option: c_int,
        value: *mut c_void,
        length: *mut c_uint,
    ) -> c_int;
}

pub(super) fn tcp_connect(address: SocketAddr) -> io::Result<(TcpStream, bool)> {
    let domain = if address.is_ipv4() { AF_INET } else { AF_INET6 };
    // SAFETY: socket accepts the provided Linux domain/type/protocol values and returns
    // either a new owned descriptor or -1.
    let descriptor = unsafe {
        socket(
            domain,
            SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
            IPPROTO_TCP,
        )
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `descriptor` was returned as a new owned socket and is transferred to
    // TcpStream, which closes it on drop.
    let stream = unsafe { TcpStream::from_raw_fd(descriptor) };
    let result = match address {
        SocketAddr::V4(address) => {
            let socket_address = SockAddrIn {
                family: AF_INET as u16,
                port: address.port().to_be(),
                address: u32::from_ne_bytes(address.ip().octets()),
                zero: [0; 8],
            };
            // SAFETY: `socket_address` has the Linux sockaddr_in layout and remains
            // alive for the syscall; its length is the exact struct size.
            unsafe {
                connect(
                    stream.as_raw_fd(),
                    (&socket_address as *const SockAddrIn).cast::<c_void>(),
                    std::mem::size_of::<SockAddrIn>() as c_uint,
                )
            }
        }
        SocketAddr::V6(address) => {
            let socket_address = SockAddrIn6 {
                family: AF_INET6 as u16,
                port: address.port().to_be(),
                flow_info: address.flowinfo().to_be(),
                address: address.ip().octets(),
                scope_id: address.scope_id(),
            };
            // SAFETY: `socket_address` has the Linux sockaddr_in6 layout and remains
            // alive for the syscall; its length is the exact struct size.
            unsafe {
                connect(
                    stream.as_raw_fd(),
                    (&socket_address as *const SockAddrIn6).cast::<c_void>(),
                    std::mem::size_of::<SockAddrIn6>() as c_uint,
                )
            }
        }
    };

    if result == 0 {
        return Ok((stream, true));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(EINPROGRESS) {
        Ok((stream, false))
    } else {
        Err(error)
    }
}

pub(super) fn tcp_connect_result(stream: &TcpStream) -> io::Result<()> {
    let mut socket_error: c_int = 0;
    let mut length = std::mem::size_of::<c_int>() as c_uint;
    // SAFETY: the pointers reference live writable values of the sizes specified by
    // `length`, and the descriptor is owned by the borrowed TcpStream.
    let result = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_ERROR,
            (&mut socket_error as *mut c_int).cast::<c_void>(),
            &mut length,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if socket_error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(socket_error))
    }
}
