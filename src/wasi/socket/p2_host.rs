//! The socket functions of a p2 build, where wasi-libc opens the sockets and the Preview 1 adapter opens the files.
//!
//! wasi-libc and the adapter number their fds separately, so a wasi-libc fd gets a host number above every adapter fd.

use super::{AddressFamily, Backend, SocketType};
use crate::wasi::host::{self, fd_fdstat_get};
use crate::wasi::passthrough::WasiIovec;
use crate::wasi::{WasiError, WasiResult};

/// The host number of wasi-libc fd 0, which is above the highest fd that the adapter gives.
const SOCKET_FDS: i32 = 1 << 16;

const AF_INET: i32 = 1;
const AF_INET6: i32 = 2;
const SOCK_DGRAM: i32 = 5;
const SOCK_STREAM: i32 = 6;
const SOL_SOCKET: i32 = 0x7fffffff;
const SO_TYPE: i32 = 3;

extern "C" {
    fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut i32, len: *mut u32) -> i32;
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

/// The sockets of wasi-libc.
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
        match unsafe { socket(domain, ty, 0) } {
            -1 => Err(WasiError::from_errno(last_errno())),
            fd => Ok(host_number(fd)),
        }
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

/// # Safety
/// The function reads no pointer, and is unsafe only to match the import in `p1_host.rs`.
pub(crate) unsafe fn sock_accept(fd: u32, _flags: u32, _fd_ptr: *mut u32) -> u16 {
    not_a_socket(fd)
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
