//! The socket functions of a p2 build, where wasi-libc opens the sockets and the Preview 1 adapter opens the files.
//!
//! wasi-libc and the adapter number their fds separately, so a wasi-libc fd gets a host number above every adapter fd.

use super::{AddressFamily, Backend, SocketType};
use crate::wasi::host::{self, fd_fdstat_get};
use crate::wasi::passthrough::WasiIovec;
use crate::wasi::{WasiError, WasiResult};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

/// The host number of wasi-libc fd 0, which is above the highest fd that the adapter gives.
const SOCKET_FDS: i32 = 1 << 16;

const AF_INET: i32 = 1;
const AF_INET6: i32 = 2;
const SOCK_DGRAM: i32 = 5;
const SOCK_STREAM: i32 = 6;
const SOL_SOCKET: i32 = 0x7fffffff;
const SO_TYPE: i32 = 3;
const SOCK_NONBLOCK: i32 = 0x4000;

const FDFLAGS_NONBLOCK: u32 = 1 << 2;

extern "C" {
    fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut i32, len: *mut u32) -> i32;
    fn bind(fd: i32, addr: *const SockAddr, len: u32) -> i32;
    fn connect(fd: i32, addr: *const SockAddr, len: u32) -> i32;
    fn listen(fd: i32, backlog: i32) -> i32;
    fn accept4(fd: i32, addr: *mut SockAddr, len: *mut u32, flags: i32) -> i32;
    fn getsockname(fd: i32, addr: *mut SockAddr, len: *mut u32) -> i32;
    fn getpeername(fd: i32, addr: *mut SockAddr, len: *mut u32) -> i32;
}

/// The `sockaddr_in` or `sockaddr_in6` of wasi-libc, which `family` tells apart.
#[repr(C, align(16))]
struct SockAddr {
    family: u16,
    /// The port is in network byte order.
    port: [u8; 2],
    /// The IPv4 address of a `sockaddr_in`, or the flow information of a `sockaddr_in6`.
    v4_or_flowinfo: [u8; 4],
    v6: [u8; 16],
    scope_id: u32,
}

const SOCKADDR_IN_SIZE: u32 = 16;
const SOCKADDR_IN6_SIZE: u32 = std::mem::size_of::<SockAddr>() as u32;

impl SockAddr {
    const EMPTY: Self = Self {
        family: 0,
        port: [0; 2],
        v4_or_flowinfo: [0; 4],
        v6: [0; 16],
        scope_id: 0,
    };

    fn encode(addr: &SocketAddr) -> (Self, u32) {
        let port = addr.port().to_be_bytes();
        match addr {
            SocketAddr::V4(v4) => (
                Self {
                    family: AF_INET as u16,
                    port,
                    v4_or_flowinfo: v4.ip().octets(),
                    ..Self::EMPTY
                },
                SOCKADDR_IN_SIZE,
            ),
            SocketAddr::V6(v6) => (
                Self {
                    family: AF_INET6 as u16,
                    port,
                    v6: v6.ip().octets(),
                    ..Self::EMPTY
                },
                SOCKADDR_IN6_SIZE,
            ),
        }
    }

    fn decode(&self) -> WasiResult<SocketAddr> {
        let port = u16::from_be_bytes(self.port);
        match self.family as i32 {
            AF_INET => Ok((Ipv4Addr::from(self.v4_or_flowinfo), port).into()),
            AF_INET6 => Ok((Ipv6Addr::from(self.v6), port).into()),
            _ => Err(WasiError::AfNoSupport),
        }
    }
}

fn host_number(libc_fd: i32) -> i32 {
    SOCKET_FDS + libc_fd
}

/// The wasi-libc fd behind a host number, or `None` for an adapter fd.
fn libc_number(host_fd: i32) -> Option<i32> {
    host_fd.checked_sub(SOCKET_FDS).filter(|fd| *fd >= 0)
}

/// Whether a wasi-libc fd is a socket, because its table also holds the stdio and files of Chiwawa.
fn is_socket(libc_fd: i32) -> bool {
    let (mut ty, mut len) = (0, std::mem::size_of::<i32>() as u32);
    unsafe { getsockopt(libc_fd, SOL_SOCKET, SO_TYPE, &mut ty, &mut len) == 0 }
}

/// The errno of the last failed wasi-libc call, whose numbers are the Preview 1 numbers.
fn last_errno() -> u16 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(WasiError::Io.to_errno()) as u16
}

fn check(result: i32) -> WasiResult<i32> {
    match result {
        -1 => Err(WasiError::from_errno(last_errno())),
        value => Ok(value),
    }
}

fn libc_socket(host_fd: i32) -> WasiResult<i32> {
    match libc_number(host_fd) {
        Some(libc_fd) if is_socket(libc_fd) => Ok(libc_fd),
        Some(_) => Err(WasiError::BadF),
        None => Err(WasiError::from_errno(not_a_socket(host_fd as u32))),
    }
}

fn read_addr(
    host_fd: i32,
    read: unsafe extern "C" fn(i32, *mut SockAddr, *mut u32) -> i32,
) -> WasiResult<SocketAddr> {
    let (mut addr, mut len) = (SockAddr::EMPTY, SOCKADDR_IN6_SIZE);
    check(unsafe { read(libc_socket(host_fd)?, &mut addr, &mut len) })?;
    addr.decode()
}

pub(crate) struct WasiLibc;

impl Backend for WasiLibc {
    fn open(family: AddressFamily, ty: SocketType) -> WasiResult<i32> {
        let domain = match family {
            AddressFamily::Inet4 => AF_INET,
            AddressFamily::Inet6 => AF_INET6,
            AddressFamily::Unspec => return Err(WasiError::AfNoSupport),
        };
        let ty = match ty {
            SocketType::Datagram => SOCK_DGRAM,
            SocketType::Stream => SOCK_STREAM,
            SocketType::Any => return Err(WasiError::Inval),
        };
        check(unsafe { socket(domain, ty, 0) }).map(host_number)
    }
    fn bind(fd: i32, addr: &SocketAddr) -> WasiResult<()> {
        let (addr, len) = SockAddr::encode(addr);
        check(unsafe { bind(libc_socket(fd)?, &addr, len) }).map(drop)
    }
    fn connect(fd: i32, addr: &SocketAddr) -> WasiResult<()> {
        let (addr, len) = SockAddr::encode(addr);
        check(unsafe { connect(libc_socket(fd)?, &addr, len) }).map(drop)
    }
    fn listen(fd: i32, backlog: i32) -> WasiResult<()> {
        check(unsafe { listen(libc_socket(fd)?, backlog) }).map(drop)
    }
    fn local_addr(fd: i32) -> WasiResult<SocketAddr> {
        read_addr(fd, getsockname)
    }
    fn peer_addr(fd: i32) -> WasiResult<SocketAddr> {
        read_addr(fd, getpeername)
    }
}

/// # Safety
/// The function reads no pointer, and is unsafe only to match the import in `p1_host.rs`.
pub(crate) unsafe fn fd_close(fd: u32) -> u16 {
    match libc_number(fd as i32) {
        Some(libc_fd) if !is_socket(libc_fd) => WasiError::BadF.to_errno() as u16,
        Some(libc_fd) if close(libc_fd) == 0 => 0,
        Some(_) => last_errno(),
        None => host::fd_close(fd),
    }
}

fn not_a_socket(fd: u32) -> u16 {
    let mut stat = [0u64; 3];
    match unsafe { fd_fdstat_get(fd, stat.as_mut_ptr().cast()) } {
        0 => WasiError::NotSock.to_errno() as u16,
        errno => errno,
    }
}

fn accept(fd: i32, fdflags: u32) -> WasiResult<i32> {
    let listener = libc_socket(fd)?;
    let flags = match fdflags {
        0 => 0,
        FDFLAGS_NONBLOCK => SOCK_NONBLOCK,
        _ => return Err(WasiError::Inval),
    };
    let (no_addr, no_len) = (std::ptr::null_mut(), std::ptr::null_mut());
    check(unsafe { accept4(listener, no_addr, no_len, flags) }).map(host_number)
}

/// # Safety
/// `fd_ptr` must be valid for a write of four bytes, at any alignment.
pub(crate) unsafe fn sock_accept(fd: u32, flags: u32, fd_ptr: *mut u32) -> u16 {
    match accept(fd as i32, flags) {
        Ok(accepted) => {
            fd_ptr.write_unaligned(accepted as u32);
            0
        }
        Err(e) => e.to_errno() as u16,
    }
}

/// # Safety
/// The function reads no pointer, and is unsafe only to match the import in `p1_host.rs`.
pub(crate) unsafe fn sock_recv(
    fd: u32,
    _ri_data: *const WasiIovec,
    _ri_data_len: u32,
    _ri_flags: u32,
    _ro_datalen: *mut u32,
    _ro_flags: *mut u32,
) -> u16 {
    not_a_socket(fd)
}

/// # Safety
/// The function reads no pointer, and is unsafe only to match the import in `p1_host.rs`.
pub(crate) unsafe fn sock_send(
    fd: u32,
    _si_data: *const WasiIovec,
    _si_data_len: u32,
    _si_flags: u32,
    _so_datalen: *mut u32,
) -> u16 {
    not_a_socket(fd)
}

/// # Safety
/// The function reads no pointer, and is unsafe only to match the import in `p1_host.rs`.
pub(crate) unsafe fn sock_shutdown(fd: u32, _how: u32) -> u16 {
    not_a_socket(fd)
}
