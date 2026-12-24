//! Socket extensions of WAMR and WasmEdge.
//!
//! A guest may use either extension. The host Chiwawa itself calls is chosen
//! at build time by the `socket-wamr` or `socket-wasmedge` feature.

#[cfg(all(feature = "socket-wamr", feature = "socket-wasmedge", not(docsrs)))]
compile_error!("socket-wamr and socket-wasmedge select different hosts; enable one");

#[cfg(all(
    any(feature = "socket-wamr", feature = "socket-wasmedge"),
    any(target_env = "p2", target_env = "p3")
))]
compile_error!(
    "the `socket-wamr` and `socket-wasmedge` features select WAMR or WasmEdge as the host, and wasm32-wasip2 and wasm32-wasip3 run on wasmtime, which does not supply those socket functions. \
     Build without the feature: a guest that uses either socket library runs on these targets, and Chiwawa sends its calls to wasi-libc. \
     Build for wasm32-wasip1 with the feature only when the host is WAMR or WasmEdge."
);

pub mod wamr;
pub mod wasmedge;

cfg_if::cfg_if! {
    if #[cfg(any(target_env = "p2", target_env = "p3"))] {
        pub(crate) mod p2_host;
        pub(crate) use p2_host::{sock_accept, sock_recv, sock_send, sock_shutdown};
    } else {
        mod p1_host;
        pub(crate) use p1_host::{sock_accept, sock_recv, sock_send, sock_shutdown};
    }
}

use crate::execution::mem::MemAddr;
use crate::execution::value::Val;
use crate::structure::module::SocketExt;
use crate::wasi::descriptors::Recorded;
use crate::wasi::passthrough::{collect_iovecs, guest_range, PassthroughWasiImpl, WasiIovec};
use crate::wasi::{Args, WasiError, WasiResult};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum AddressFamily {
    Inet4,
    Inet6,
    Unspec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SocketType {
    Stream,
    Datagram,
    Any,
}

/// The options a guest can set.
/// A host returns `ENOPROTOOPT` for one it does not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SockOpt {
    ReuseAddr,
    KeepAlive,
    Broadcast,
    RecvBufSize,
    SendBufSize,
    RecvTimeout,
    SendTimeout,
    Linger,
    ReusePort,
    IpTtl,
    MulticastTtl,
    MulticastLoopV4,
    MulticastLoopV6,
    /// A socket can hold several memberships, one per group.
    AddMembership,
    DropMembership,
}

/// The value of a [`SockOpt`]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum OptValue {
    Bool(bool),
    Size(u32),
    Timeout(u64),
    Linger {
        on: bool,
        secs: i32,
    },
    Ttl(u8),
    /// A membership is a multicast group and the interface that joins it.
    Membership {
        group: IpAddr,
        interface: u32,
    },
}

impl SockOpt {
    pub(crate) fn blank(self) -> OptValue {
        match self {
            SockOpt::ReuseAddr
            | SockOpt::KeepAlive
            | SockOpt::Broadcast
            | SockOpt::ReusePort
            | SockOpt::MulticastLoopV4
            | SockOpt::MulticastLoopV6 => OptValue::Bool(false),
            SockOpt::IpTtl | SockOpt::MulticastTtl => OptValue::Ttl(0),
            SockOpt::AddMembership | SockOpt::DropMembership => OptValue::Membership {
                group: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                interface: 0,
            },
            SockOpt::RecvBufSize | SockOpt::SendBufSize => OptValue::Size(0),
            SockOpt::RecvTimeout | SockOpt::SendTimeout => OptValue::Timeout(0),
            SockOpt::Linger => OptValue::Linger { on: false, secs: 0 },
        }
    }
}

/// One name-resolution result.
pub(crate) struct Resolved {
    pub addr: SocketAddr,
    pub ty: SocketType,
}

/// The most results a guest may ask a resolution for.
pub(crate) const RESOLVE_LIMIT: usize = 32;

/// A code from an ABI's table, or EINVAL.
pub(crate) fn decode<T: Copy>(table: &[(i32, T)], code: i32) -> WasiResult<T> {
    table
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, v)| *v)
        .ok_or(WasiError::Inval)
}

pub(crate) fn encode<T: Copy + PartialEq>(table: &[(i32, T)], value: T) -> i32 {
    table.iter().find(|(_, v)| *v == value).unwrap().0
}

/// What a host's socket extension provides.
pub(crate) trait Backend {
    fn open(family: AddressFamily, ty: SocketType) -> WasiResult<i32>;
    fn bind(fd: i32, addr: &SocketAddr) -> WasiResult<()>;
    fn connect(fd: i32, addr: &SocketAddr) -> WasiResult<()>;
    fn listen(fd: i32, backlog: i32) -> WasiResult<()>;
    fn local_addr(fd: i32) -> WasiResult<SocketAddr>;
    fn peer_addr(fd: i32) -> WasiResult<SocketAddr>;
    /// Returns the byte count and the sender.
    fn recv_from(fd: i32, iovs: &[WasiIovec], flags: u32) -> WasiResult<(u32, SocketAddr)>;
    fn send_to(fd: i32, iovs: &[WasiIovec], flags: u32, to: &SocketAddr) -> WasiResult<u32>;
    /// Resolves `node` and `service`: at most `max` results, and how many
    /// the host found.
    fn resolve(
        node: &str,
        service: &str,
        family: AddressFamily,
        ty: SocketType,
        max: usize,
    ) -> WasiResult<(Vec<Resolved>, usize)>;
    fn set_opt(fd: i32, opt: SockOpt, value: OptValue) -> WasiResult<()>;
    fn get_opt(fd: i32, opt: SockOpt) -> WasiResult<OptValue>;
}

cfg_if::cfg_if! {
    if #[cfg(feature = "socket-wamr")] {
        pub(crate) type Host = wamr::host::Wamr;
    } else if #[cfg(feature = "socket-wasmedge")] {
        pub(crate) type Host = wasmedge::host::WasmEdge;
    } else if #[cfg(any(target_env = "p2", target_env = "p3"))] {
        pub(crate) type Host = p2_host::WasiLibc;
    } else {
        pub(crate) type Host = NoHost;

        /// The backend of a build without a host feature.
        pub(crate) struct NoHost;

        impl Backend for NoHost {
            fn open(_family: AddressFamily, _ty: SocketType) -> WasiResult<i32> {
                Err(WasiError::NotSup)
            }
            fn bind(_fd: i32, _addr: &SocketAddr) -> WasiResult<()> {
                Err(WasiError::NotSup)
            }
            fn connect(_fd: i32, _addr: &SocketAddr) -> WasiResult<()> {
                Err(WasiError::NotSup)
            }
            fn listen(_fd: i32, _backlog: i32) -> WasiResult<()> {
                Err(WasiError::NotSup)
            }
            fn local_addr(_fd: i32) -> WasiResult<SocketAddr> {
                Err(WasiError::NotSup)
            }
            fn peer_addr(_fd: i32) -> WasiResult<SocketAddr> {
                Err(WasiError::NotSup)
            }
            fn recv_from(
                _fd: i32,
                _iovs: &[WasiIovec],
                _flags: u32,
            ) -> WasiResult<(u32, SocketAddr)> {
                Err(WasiError::NotSup)
            }
            fn send_to(
                _fd: i32,
                _iovs: &[WasiIovec],
                _flags: u32,
                _to: &SocketAddr,
            ) -> WasiResult<u32> {
                Err(WasiError::NotSup)
            }
            fn resolve(
                _node: &str,
                _service: &str,
                _family: AddressFamily,
                _ty: SocketType,
                _max: usize,
            ) -> WasiResult<(Vec<Resolved>, usize)> {
                Err(WasiError::NotSup)
            }
            fn set_opt(_fd: i32, _opt: SockOpt, _value: OptValue) -> WasiResult<()> {
                Err(WasiError::NotSup)
            }
            fn get_opt(_fd: i32, _opt: SockOpt) -> WasiResult<OptValue> {
                Err(WasiError::NotSup)
            }
        }
    }
}

/// Handles a socket extension call.
pub(crate) fn call(
    ext: SocketExt,
    wasi: &PassthroughWasiImpl,
    memory: &MemAddr,
    params: &[Val],
) -> WasiResult<()> {
    match ext {
        SocketExt::OpenWamr => wamr::guest::open(memory, params),
        SocketExt::BindWamr => wamr::guest::bind(memory, params),
        SocketExt::ConnectWamr => wamr::guest::connect(memory, params),
        SocketExt::AddrLocal => wamr::guest::addr_local(memory, params),
        SocketExt::AddrRemote => wamr::guest::addr_remote(memory, params),
        SocketExt::RecvFromWamr => wamr::guest::recv_from(memory, params),
        SocketExt::SendToWamr => wamr::guest::send_to(memory, params),
        SocketExt::Listen => listen(params),
        SocketExt::Close => wamr::guest::close(wasi, params),
        SocketExt::AddrResolve => wamr::guest::addr_resolve(memory, params),
        SocketExt::GetAddrInfo => wasmedge::guest::getaddrinfo(memory, params),
        SocketExt::OpenWasmEdge => wasmedge::guest::open(memory, params),
        SocketExt::BindWasmEdge => wasmedge::guest::bind(memory, params),
        SocketExt::ConnectWasmEdge => wasmedge::guest::connect(memory, params),
        SocketExt::AcceptV1 => wasmedge::guest::accept_v1(wasi, memory, params),
        SocketExt::RecvFromV1 => wasmedge::guest::recv_from_v1(memory, params),
        SocketExt::RecvFromV2 => wasmedge::guest::recv_from_v2(memory, params),
        SocketExt::SendToWasmEdge => wasmedge::guest::send_to(memory, params),
        SocketExt::GetLocalAddrV1 => wasmedge::guest::local_addr_v1(memory, params),
        SocketExt::GetLocalAddrV2 => wasmedge::guest::local_addr_v2(memory, params),
        SocketExt::GetPeerAddrV1 => wasmedge::guest::peer_addr_v1(memory, params),
        SocketExt::GetPeerAddrV2 => wasmedge::guest::peer_addr_v2(memory, params),
        SocketExt::SetOptWamr(opt) => wamr::guest::set_opt(opt, memory, params),
        SocketExt::GetOptWamr(opt) => wamr::guest::get_opt(opt, memory, params),
        SocketExt::SetSockOpt => wasmedge::guest::setsockopt(memory, params),
        SocketExt::GetSockOpt => wasmedge::guest::getsockopt(memory, params),
    }
}

/// `sock_listen(fd, backlog)`: the same signature on both hosts, and no
/// guest memory to read, so it needs no per-ABI frontend.
fn listen(params: &[Val]) -> WasiResult<()> {
    Recorded::listen(param_i32(params, 0)?, param_i32(params, 1)?)
}

pub(crate) fn param_i64(params: &[Val], i: usize) -> WasiResult<i64> {
    Args(params).i64(i)
}

pub(crate) fn param_i32(params: &[Val], i: usize) -> WasiResult<i32> {
    Args(params).i32(i)
}

/// The iovec array that parameters 1 and 2 describe, with host pointers.
pub(crate) fn iovecs(memory: &MemAddr, params: &[Val]) -> WasiResult<Vec<WasiIovec>> {
    let mem = memory.get_memory_direct_access();
    collect_iovecs(
        mem,
        param_i32(params, 1)? as u32,
        param_i32(params, 2)? as u32,
    )
}

pub(crate) fn read_array<const N: usize>(memory: &MemAddr, ptr: i32) -> WasiResult<[u8; N]> {
    let mem = memory.get_memory_direct_access();
    guest_range(ptr as u32 as usize, N)
        .and_then(|r| mem.data.get(r))
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(WasiError::Fault)
}

pub(crate) fn read_bytes(memory: &MemAddr, ptr: i32, len: usize) -> WasiResult<Vec<u8>> {
    let mem = memory.get_memory_direct_access();
    guest_range(ptr as u32 as usize, len)
        .and_then(|r| mem.data.get(r))
        .map(<[u8]>::to_vec)
        .ok_or(WasiError::Fault)
}

pub(crate) fn write_bytes(memory: &MemAddr, ptr: i32, bytes: &[u8]) -> WasiResult<()> {
    guest_range(ptr as u32 as usize, bytes.len())
        .filter(|r| r.end <= memory.data_len())
        .ok_or(WasiError::Fault)?;
    memory.store_bytes(ptr, bytes);
    Ok(())
}

/// The NUL-terminated string at `ptr`.
pub(crate) fn read_cstr(memory: &MemAddr, ptr: i32) -> WasiResult<String> {
    let mem = memory.get_memory_direct_access();
    let start = ptr as u32 as usize;
    let rest = mem.data.get(start..).ok_or(WasiError::Fault)?;
    let len = rest.iter().position(|&b| b == 0).ok_or(WasiError::Fault)?;
    String::from_utf8(rest[..len].to_vec()).map_err(|_| WasiError::Inval)
}

/// The `len` bytes at `ptr` as text, less any trailing NUL.
pub(crate) fn read_str(memory: &MemAddr, ptr: i32, len: usize) -> WasiResult<String> {
    let mut bytes = read_bytes(memory, ptr, len)?;
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|_| WasiError::Inval)
}

/// Reads a `#[repr(C)]` record with no implicit padding from guest memory.
pub(crate) fn read_struct<T: Copy>(memory: &MemAddr, ptr: i32) -> WasiResult<T> {
    let bytes = read_bytes(memory, ptr, std::mem::size_of::<T>())?;
    Ok(unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const T) })
}

/// Writes a `#[repr(C)]` record with no implicit padding to guest memory.
pub(crate) fn write_struct<T: Copy>(memory: &MemAddr, ptr: i32, value: &T) -> WasiResult<()> {
    let bytes = unsafe {
        std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>())
    };
    write_bytes(memory, ptr, bytes)
}
