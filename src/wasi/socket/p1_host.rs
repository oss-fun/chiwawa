//! The socket functions of a p1 build, which its host provides.

pub(crate) use crate::wasi::host::fd_close;
use crate::wasi::passthrough::WasiIovec;

#[link(wasm_import_module = "wasi_snapshot_preview1")]
extern "C" {
    pub(crate) fn sock_accept(fd: u32, flags: u32, fd_ptr: *mut u32) -> u16;
    pub(crate) fn sock_recv(
        fd: u32,
        ri_data: *const WasiIovec,
        ri_data_len: u32,
        ri_flags: u32,
        ro_datalen: *mut u32,
        ro_flags: *mut u32,
    ) -> u16;
    pub(crate) fn sock_send(
        fd: u32,
        si_data: *const WasiIovec,
        si_data_len: u32,
        si_flags: u32,
        so_datalen: *mut u32,
    ) -> u16;
    pub(crate) fn sock_shutdown(fd: u32, how: u32) -> u16;
}
