//! The `wasi_snapshot_preview1` functions that Chiwawa imports from its host.

use super::passthrough::WasiIovec;

#[link(wasm_import_module = "wasi_snapshot_preview1")]
extern "C" {
    pub(crate) fn fd_write(
        fd: u32,
        iovs: *const WasiIovec,
        iovs_len: u32,
        nwritten: *mut u32,
    ) -> u16;
    pub(crate) fn fd_read(fd: u32, iovs: *const WasiIovec, iovs_len: u32, nread: *mut u32) -> u16;
    pub(crate) fn proc_exit(exit_code: u32) -> !;
    pub(crate) fn random_get(buf: *mut u8, buf_len: u32) -> u16;
    pub(crate) fn environ_sizes_get(environ_count: *mut u32, environ_buf_size: *mut u32) -> u16;
    pub(crate) fn environ_get(environ: *mut *mut u8, environ_buf: *mut u8) -> u16;
    pub(crate) fn clock_time_get(clock_id: u32, precision: u64, time: *mut u64) -> u16;
    pub(crate) fn clock_res_get(clock_id: u32, resolution: *mut u64) -> u16;
    pub(crate) fn sched_yield() -> u16;
    pub(crate) fn fd_close(fd: u32) -> u16;
    pub(crate) fn fd_sync(fd: u32) -> u16;
    pub(crate) fn fd_datasync(fd: u32) -> u16;
    pub(crate) fn fd_prestat_get(fd: u32, prestat: *mut u8) -> u16;
    pub(crate) fn fd_prestat_dir_name(fd: u32, path: *mut u8, path_len: u32) -> u16;
    pub(crate) fn fd_fdstat_get(fd: u32, stat: *mut u8) -> u16;
    pub(crate) fn fd_seek(fd: u32, offset: i64, whence: u32, newoffset: *mut u64) -> u16;
    pub(crate) fn fd_tell(fd: u32, offset: *mut u64) -> u16;
    pub(crate) fn fd_fdstat_set_flags(fd: u32, flags: u32) -> u16;
    pub(crate) fn fd_filestat_set_size(fd: u32, size: u64) -> u16;
    pub(crate) fn fd_filestat_get(fd: u32, filestat: *mut u8) -> u16;
    pub(crate) fn path_create_directory(fd: u32, path: *const u8, path_len: u32) -> u16;
    pub(crate) fn path_remove_directory(fd: u32, path: *const u8, path_len: u32) -> u16;
    pub(crate) fn path_unlink_file(fd: u32, path: *const u8, path_len: u32) -> u16;
    pub(crate) fn path_readlink(
        fd: u32,
        path: *const u8,
        path_len: u32,
        buf: *mut u8,
        buf_len: u32,
        retptr0: *mut u32,
    ) -> u16;
    pub(crate) fn path_filestat_get(
        fd: u32,
        flags: u32,
        path: *const u8,
        path_len: u32,
        filestat: *mut u8,
    ) -> u16;
    pub(crate) fn path_filestat_set_times(
        fd: u32,
        flags: u32,
        path: *const u8,
        path_len: u32,
        atim: u64,
        mtim: u64,
        fst_flags: u32,
    ) -> u16;
    pub(crate) fn path_open(
        fd: u32,
        dirflags: u32,
        path: *const u8,
        path_len: u32,
        oflags: u16,
        fs_rights_base: u64,
        fs_rights_inheriting: u64,
        fdflags: u16,
        opened_fd: *mut u32,
    ) -> u16;
    pub(crate) fn poll_oneoff(
        in_ptr: *const u8,
        out_ptr: *mut u8,
        nsubscriptions: u32,
        nevents: *mut u32,
    ) -> u16;
    pub(crate) fn fd_readdir(
        fd: u32,
        buf: *mut u8,
        buf_len: u32,
        cookie: u64,
        buf_used: *mut u32,
    ) -> u16;
    pub(crate) fn fd_pread(
        fd: u32,
        iovs: *const WasiIovec,
        iovs_len: u32,
        offset: u64,
        nread: *mut u32,
    ) -> u16;
    pub(crate) fn fd_pwrite(
        fd: u32,
        iovs: *const WasiIovec,
        iovs_len: u32,
        offset: u64,
        nwritten: *mut u32,
    ) -> u16;
    pub(crate) fn proc_raise(signal: u32) -> u16;
    pub(crate) fn fd_advise(fd: u32, offset: u64, len: u64, advice: u8) -> u16;
    pub(crate) fn fd_allocate(fd: i32, offset: u64, len: u64) -> u16;
    pub(crate) fn fd_fdstat_set_rights(
        fd: u32,
        fs_rights_base: u64,
        fs_rights_inheriting: u64,
    ) -> u16;
    pub(crate) fn fd_renumber(fd: i32, to: i32) -> u16;
    pub(crate) fn fd_filestat_set_times(fd: u32, atim: u64, mtim: u64, fst_flags: u32) -> u16;
    pub(crate) fn path_link(
        old_fd: u32,
        old_flags: u32,
        old_path: *const u8,
        old_path_len: u32,
        new_fd: u32,
        new_path: *const u8,
        new_path_len: u32,
    ) -> u16;
    pub(crate) fn path_rename(
        old_fd: u32,
        old_path: *const u8,
        old_path_len: u32,
        new_fd: u32,
        new_path: *const u8,
        new_path_len: u32,
    ) -> u16;
    pub(crate) fn path_symlink(
        old_path: *const u8,
        old_path_len: u32,
        fd: u32,
        new_path: *const u8,
        new_path_len: u32,
    ) -> u16;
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
