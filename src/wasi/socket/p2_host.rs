//! The `sock_*` functions of a p2 build.
//!
//! The Preview 1 adapter has no sockets, so an open fd reports `ENOTSOCK`.

use crate::wasi::host::fd_fdstat_get;
use crate::wasi::passthrough::WasiIovec;
use crate::wasi::WasiError;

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
