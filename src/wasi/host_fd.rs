//! The host functions that take any fd, which on a p2 or p3 build belongs to the Preview 1 adapter or to wasi-libc.

cfg_if::cfg_if! {
    if #[cfg(any(target_env = "p2", target_env = "p3"))] {
        pub(crate) use super::socket::p2_host::{
            fd_close, fd_fdstat_get, fd_fdstat_set_flags, fd_read, fd_write, poll_oneoff,
        };
    } else {
        pub(crate) use super::host::{
            fd_close, fd_fdstat_get, fd_fdstat_set_flags, fd_read, fd_write, poll_oneoff,
        };
    }
}
