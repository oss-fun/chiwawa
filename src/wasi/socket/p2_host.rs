//! The socket functions of a p2 or p3 build, where wasi-libc opens the sockets and the Preview 1 adapter opens the files.
//!
//! wasi-libc and the adapter number their fds separately, so a wasi-libc fd gets a host number above every adapter fd.

use super::{AddressFamily, Backend, OptValue, Resolved, SockOpt, SocketType};
use crate::execution::migration;
use crate::wasi::host;
use crate::wasi::passthrough::WasiIovec;
use crate::wasi::{WasiError, WasiResult};
use std::ffi::{c_char, CString};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Instant;

/// The host number of wasi-libc fd 0, which is above the highest fd that the adapter gives.
const SOCKET_FDS: i32 = 1 << 16;

/// With the `threads` feature, each wait for input goes to wasi-libc, because an adapter call that waits stops all threads of the component.
const WAITS_IN_LIBC: bool = cfg!(feature = "threads");

const AF_UNSPEC: i32 = 0;
const AF_INET: i32 = 1;
const AF_INET6: i32 = 2;
const SOCK_DGRAM: i32 = 5;
const SOCK_STREAM: i32 = 6;
const SOL_SOCKET: i32 = 0x7fffffff;
const SO_REUSEADDR: i32 = 2;
const SO_TYPE: i32 = 3;
const SO_SNDBUF: i32 = 7;
const SO_RCVBUF: i32 = 8;
const SO_KEEPALIVE: i32 = 9;
const SO_RCVTIMEO: i32 = 66;
const SO_SNDTIMEO: i32 = 67;
const IPPROTO_IP: i32 = 0;
const IP_TTL: i32 = 2;
const IPPROTO_IPV6: i32 = 41;
const IPV6_UNICAST_HOPS: i32 = 16;

const EAI_BADFLAGS: i32 = -1;
const EAI_NONAME: i32 = -2;
const EAI_AGAIN: i32 = -3;
const EAI_FAMILY: i32 = -6;
const EAI_SOCKTYPE: i32 = -7;
const EAI_SERVICE: i32 = -8;
const EAI_MEMORY: i32 = -10;
const EAI_SYSTEM: i32 = -11;

const POLLIN: i16 = 0x1;
const POLLOUT: i16 = 0x2;
const POLLHUP: i16 = 0x2000;
const POLLNVAL: i16 = 0x4000;

const SUBSCRIPTION_SIZE: usize = 48;
const EVENT_SIZE: usize = 32;
const EVENTTYPE_CLOCK: u8 = 0;
const EVENTTYPE_FD_READ: u8 = 1;
const EVENTTYPE_FD_WRITE: u8 = 2;
const SUBCLOCKFLAGS_ABSTIME: u16 = 1;
const EVENTRWFLAGS_HANGUP: u16 = 1;
const STDIN_FD: u32 = 0;
const STDERR_FD: u32 = 2;
const WAIT_SLICE_MILLIS: u64 = 100;
const NANOS_PER_MILLI: u64 = 1_000_000;

/// The longest option value is a `timeval`, which holds seconds and microseconds as two i64.
const OPT_VALUE_MAX: usize = 16;
const MICROS_PER_SEC: u64 = 1_000_000;
const MICROS_PER_MILLI: u64 = 1000;
const SOCK_NONBLOCK: i32 = 0x4000;
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;

/// wasi-libc gives `O_NONBLOCK` the value of the Preview 1 flag `FDFLAGS_NONBLOCK`.
const O_NONBLOCK: i32 = FDFLAGS_NONBLOCK as i32;
const FDFLAGS_NONBLOCK: u32 = 1 << 2;

/// The Preview 1 rights of a socket: read, set flags, write, poll, shut down, and accept.
const SOCKET_RIGHTS: u64 = 1 << 1 | 1 << 3 | 1 << 6 | 1 << 27 | 1 << 28 | 1 << 29;

extern "C" {
    fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut u8, len: *mut u32) -> i32;
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const u8, len: u32) -> i32;
    fn getaddrinfo(
        node: *const c_char,
        service: *const c_char,
        hints: *const AddrInfo,
        list: *mut *mut AddrInfo,
    ) -> i32;
    fn freeaddrinfo(list: *mut AddrInfo);
    fn poll(fds: *mut PollFd, count: u32, timeout_millis: i32) -> i32;
    fn bind(fd: i32, addr: *const SockAddr, len: u32) -> i32;
    fn connect(fd: i32, addr: *const SockAddr, len: u32) -> i32;
    fn listen(fd: i32, backlog: i32) -> i32;
    fn accept4(fd: i32, addr: *mut SockAddr, len: *mut u32, flags: i32) -> i32;
    fn getsockname(fd: i32, addr: *mut SockAddr, len: *mut u32) -> i32;
    fn getpeername(fd: i32, addr: *mut SockAddr, len: *mut u32) -> i32;
    fn recvfrom(
        fd: i32,
        buf: *mut u8,
        len: usize,
        flags: i32,
        addr: *mut SockAddr,
        addr_len: *mut u32,
    ) -> isize;
    fn sendto(
        fd: i32,
        buf: *const u8,
        len: usize,
        flags: i32,
        addr: *const SockAddr,
        addr_len: u32,
    ) -> isize;
    fn shutdown(fd: i32, how: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn readv(fd: i32, iovs: *const WasiIovec, count: i32) -> isize;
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

#[repr(C)]
struct AddrInfo {
    flags: i32,
    family: i32,
    socktype: i32,
    protocol: i32,
    addr_len: u32,
    addr: *const u8,
    canonname: *const c_char,
    next: *mut AddrInfo,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

/// A wait is the way that `poll_oneoff` answers one subscription.
enum Wait {
    /// The timeout is in nanoseconds from the call.
    Clock(u64),
    /// The index names the `PollFd` that waits for the fd.
    Poll(usize),
    /// The event needs no wait, and the value is its errno.
    Ready(u16),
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

/// The type of a wasi-libc socket, or `None` for the stdio and files of Chiwawa, which the same table holds.
fn socket_type(libc_fd: i32) -> Option<i32> {
    let (mut ty, mut len) = (0, std::mem::size_of::<i32>() as u32);
    let value = (&mut ty as *mut i32).cast();
    let found = unsafe { getsockopt(libc_fd, SOL_SOCKET, SO_TYPE, value, &mut len) == 0 };
    found.then_some(ty)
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
        Some(libc_fd) if socket_type(libc_fd).is_some() => Ok(libc_fd),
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

fn errno(result: WasiResult<()>) -> u16 {
    match result {
        Ok(()) => 0,
        Err(e) => e.to_errno() as u16,
    }
}

/// wasi-libc has no receive flag and no send flag.
fn no_flags(flags: u32) -> WasiResult<()> {
    match flags {
        0 => Ok(()),
        _ => Err(WasiError::NotSup),
    }
}

/// `poll` of wasi-libc, which waits in slices and stops with `EINTR` at the checkpoint trigger when `migration::trigger_interrupts_waits` is true.
fn poll_fds(fds: &mut [PollFd], timeout_millis: Option<u64>) -> WasiResult<i32> {
    let poll_for = |fds: &mut [PollFd], millis: i32| {
        check(unsafe { poll(fds.as_mut_ptr(), fds.len() as u32, millis) })
    };
    if !migration::trigger_interrupts_waits() {
        let millis = timeout_millis.map_or(-1, |millis| millis.min(i32::MAX as u64) as i32);
        return poll_for(fds, millis);
    }
    let start = Instant::now();
    loop {
        let left =
            timeout_millis.map(|millis| millis.saturating_sub(start.elapsed().as_millis() as u64));
        let slice = left.map_or(WAIT_SLICE_MILLIS, |left| left.min(WAIT_SLICE_MILLIS));
        let ready = poll_for(fds, slice as i32)?;
        if ready != 0 || left.is_some_and(|left| left <= WAIT_SLICE_MILLIS) {
            return Ok(ready);
        }
        if migration::trigger_exists() {
            return Err(WasiError::Intr);
        }
    }
}

/// Waits in slices until a blocking fd of wasi-libc is readable, and gives `EAGAIN` when the timeout comes first.
fn wait_readable(libc_fd: i32, timeout_millis: fn(i32) -> Option<u64>) -> WasiResult<()> {
    if !migration::trigger_interrupts_waits() {
        return Ok(());
    }
    let flags = unsafe { fcntl(libc_fd, F_GETFL) };
    if flags >= 0 && flags & O_NONBLOCK != 0 {
        return Ok(());
    }
    let mut fds = [PollFd {
        fd: libc_fd,
        events: POLLIN,
        revents: 0,
    }];
    match poll_fds(&mut fds, timeout_millis(libc_fd))? {
        0 => Err(WasiError::Again),
        _ => Ok(()),
    }
}

/// The receive timeout of a socket in milliseconds, or `None` for a socket that waits without a limit.
fn receive_timeout(libc_fd: i32) -> Option<u64> {
    match WasiLibc::get_opt(host_number(libc_fd), SockOpt::RecvTimeout) {
        Ok(OptValue::Timeout(micros)) if micros != 0 => Some(micros.div_ceil(MICROS_PER_MILLI)),
        _ => None,
    }
}

fn receive(libc_fd: i32, iovs: &[WasiIovec], from: Option<&mut SockAddr>) -> WasiResult<u32> {
    wait_readable(libc_fd, receive_timeout)?;
    let capacity = iovs.iter().map(|iov| iov.buf_len as usize).sum();
    let mut bytes = vec![0u8; capacity];
    let mut from_len = SOCKADDR_IN6_SIZE;
    let (from, from_len) = match from {
        Some(from) => (from as *mut SockAddr, &mut from_len as *mut u32),
        None => (std::ptr::null_mut(), std::ptr::null_mut()),
    };
    let received = unsafe { recvfrom(libc_fd, bytes.as_mut_ptr(), capacity, 0, from, from_len) };
    let count = check(received as i32)? as usize;
    let mut rest = &bytes[..count];
    for iov in iovs {
        let (head, tail) = rest.split_at(rest.len().min(iov.buf_len as usize));
        if !head.is_empty() {
            unsafe { std::ptr::copy_nonoverlapping(head.as_ptr(), iov.buf as *mut u8, head.len()) };
        }
        rest = tail;
    }
    Ok(count as u32)
}

/// Sends the bytes of all iovecs in one call, to `to` or to the peer of a connected socket.
fn transmit(libc_fd: i32, iovs: &[WasiIovec], to: Option<&SocketAddr>) -> WasiResult<u32> {
    let mut bytes = Vec::new();
    for iov in iovs.iter().filter(|iov| iov.buf_len != 0) {
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts(iov.buf, iov.buf_len as usize)
        });
    }
    let to = to.map(SockAddr::encode);
    let (to, to_len) = match &to {
        Some((addr, len)) => (addr as *const SockAddr, *len),
        None => (std::ptr::null(), 0),
    };
    let sent = unsafe { sendto(libc_fd, bytes.as_ptr(), bytes.len(), 0, to, to_len) };
    check(sent as i32).map(|count| count as u32)
}

/// Calls `call` with each level and name that wasi-libc has for the option, until one fits the address family of the socket.
fn with_opt_name<T>(
    opt: SockOpt,
    mut call: impl FnMut(i32, i32) -> WasiResult<T>,
) -> WasiResult<T> {
    let names: &[(i32, i32)] = match opt {
        SockOpt::ReuseAddr => &[(SOL_SOCKET, SO_REUSEADDR)],
        SockOpt::KeepAlive => &[(SOL_SOCKET, SO_KEEPALIVE)],
        SockOpt::RecvBufSize => &[(SOL_SOCKET, SO_RCVBUF)],
        SockOpt::SendBufSize => &[(SOL_SOCKET, SO_SNDBUF)],
        SockOpt::RecvTimeout => &[(SOL_SOCKET, SO_RCVTIMEO)],
        SockOpt::SendTimeout => &[(SOL_SOCKET, SO_SNDTIMEO)],
        SockOpt::IpTtl => &[(IPPROTO_IP, IP_TTL), (IPPROTO_IPV6, IPV6_UNICAST_HOPS)],
        _ => &[],
    };
    let mut result = Err(WasiError::NoProtoOpt);
    for &(level, name) in names {
        result = call(level, name);
        if !matches!(result, Err(WasiError::AfNoSupport)) {
            break;
        }
    }
    result
}

fn resolve_error(code: i32) -> WasiError {
    match code {
        EAI_BADFLAGS => WasiError::AiBadFlag,
        EAI_NONAME => WasiError::AiNoName,
        EAI_AGAIN => WasiError::AiAgain,
        EAI_FAMILY => WasiError::AiFamily,
        EAI_SOCKTYPE => WasiError::AiSockType,
        EAI_SERVICE => WasiError::AiService,
        EAI_MEMORY => WasiError::AiMemory,
        EAI_SYSTEM => WasiError::from_errno(last_errno()),
        _ => WasiError::AiFail,
    }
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
    /// A stream socket gives its peer as the sender, because wasi-libc gives no sender for a stream.
    fn recv_from(fd: i32, iovs: &[WasiIovec], flags: u32) -> WasiResult<(u32, SocketAddr)> {
        let socket = libc_socket(fd)?;
        no_flags(flags)?;
        if socket_type(socket) == Some(SOCK_STREAM) {
            let count = receive(socket, iovs, None)?;
            let no_peer = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
            return Ok((count, Self::peer_addr(fd).unwrap_or(no_peer)));
        }
        let mut from = SockAddr::EMPTY;
        let count = receive(socket, iovs, Some(&mut from))?;
        Ok((count, from.decode()?))
    }
    fn send_to(fd: i32, iovs: &[WasiIovec], flags: u32, to: &SocketAddr) -> WasiResult<u32> {
        let socket = libc_socket(fd)?;
        no_flags(flags)?;
        transmit(socket, iovs, Some(to))
    }
    /// wasi-libc ignores the type in the hints, so a result takes the type that the guest asks for.
    fn resolve(
        node: &str,
        service: &str,
        family: AddressFamily,
        ty: SocketType,
        max: usize,
    ) -> WasiResult<(Vec<Resolved>, usize)> {
        let node = CString::new(node).map_err(|_| WasiError::Inval)?;
        let service = CString::new(service).map_err(|_| WasiError::Inval)?;
        let or_null = |name: &CString| match name.as_bytes() {
            [] => std::ptr::null(),
            _ => name.as_ptr(),
        };
        let hints = AddrInfo {
            flags: 0,
            family: match family {
                AddressFamily::Inet4 => AF_INET,
                AddressFamily::Inet6 => AF_INET6,
                AddressFamily::Unspec => AF_UNSPEC,
            },
            socktype: 0,
            protocol: 0,
            addr_len: 0,
            addr: std::ptr::null(),
            canonname: std::ptr::null(),
            next: std::ptr::null_mut(),
        };
        let mut list = std::ptr::null_mut();
        match unsafe { getaddrinfo(or_null(&node), or_null(&service), &hints, &mut list) } {
            0 => {}
            code => return Err(resolve_error(code)),
        }
        let mut found: Vec<Resolved> = Vec::new();
        let mut next = list;
        while let Some(info) = unsafe { next.as_ref() } {
            next = info.next;
            let mut addr = SockAddr::EMPTY;
            let len = info.addr_len.min(SOCKADDR_IN6_SIZE) as usize;
            if !info.addr.is_null() {
                let to = (&mut addr as *mut SockAddr).cast();
                unsafe { std::ptr::copy_nonoverlapping(info.addr, to, len) };
            }
            let Ok(addr) = addr.decode() else {
                continue;
            };
            let ty = match (ty, info.socktype) {
                (SocketType::Any, SOCK_DGRAM) => SocketType::Datagram,
                (SocketType::Any, _) => SocketType::Stream,
                (asked, _) => asked,
            };
            if !found
                .iter()
                .any(|known| known.addr == addr && known.ty == ty)
            {
                found.push(Resolved { addr, ty });
            }
        }
        unsafe { freeaddrinfo(list) };
        if found.is_empty() {
            return Err(WasiError::AiNoName);
        }
        let total = found.len();
        found.truncate(max);
        Ok((found, total))
    }
    fn set_opt(fd: i32, opt: SockOpt, value: OptValue) -> WasiResult<()> {
        let socket = libc_socket(fd)?;
        let mut bytes = [0u8; OPT_VALUE_MAX];
        let len = match value {
            OptValue::Bool(on) => {
                bytes[..4].copy_from_slice(&(on as i32).to_le_bytes());
                4
            }
            OptValue::Size(size) => {
                bytes[..4].copy_from_slice(&size.to_le_bytes());
                4
            }
            OptValue::Ttl(ttl) => {
                bytes[..4].copy_from_slice(&(ttl as i32).to_le_bytes());
                4
            }
            OptValue::Timeout(micros) => {
                bytes[..8].copy_from_slice(&(micros / MICROS_PER_SEC).to_le_bytes());
                bytes[8..].copy_from_slice(&(micros % MICROS_PER_SEC).to_le_bytes());
                16
            }
            OptValue::Linger { .. } | OptValue::Membership { .. } => {
                return Err(WasiError::NoProtoOpt)
            }
        };
        with_opt_name(opt, |level, name| {
            check(unsafe { setsockopt(socket, level, name, bytes.as_ptr(), len) })
        })
        .map(drop)
    }
    fn get_opt(fd: i32, opt: SockOpt) -> WasiResult<OptValue> {
        let socket = libc_socket(fd)?;
        let mut bytes = [0u8; OPT_VALUE_MAX];
        with_opt_name(opt, |level, name| {
            let mut len = OPT_VALUE_MAX as u32;
            check(unsafe { getsockopt(socket, level, name, bytes.as_mut_ptr(), &mut len) })
        })?;
        let int = i32::from_le_bytes(bytes[..4].try_into().unwrap());
        let long = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        match opt.blank() {
            OptValue::Bool(_) => Ok(OptValue::Bool(int != 0)),
            OptValue::Size(_) => Ok(OptValue::Size(int as u32)),
            OptValue::Ttl(_) => Ok(OptValue::Ttl(int as u8)),
            OptValue::Timeout(_) => Ok(OptValue::Timeout(long(0) * MICROS_PER_SEC + long(8))),
            OptValue::Linger { .. } | OptValue::Membership { .. } => Err(WasiError::NoProtoOpt),
        }
    }
}

/// # Safety
/// The function reads no pointer, and is unsafe only to match the import in `p1_host.rs`.
pub(crate) unsafe fn fd_close(fd: u32) -> u16 {
    match libc_number(fd as i32) {
        Some(libc_fd) if socket_type(libc_fd).is_none() => WasiError::BadF.to_errno() as u16,
        Some(libc_fd) if close(libc_fd) == 0 => 0,
        Some(_) => last_errno(),
        None => host::fd_close(fd),
    }
}

fn not_a_socket(fd: u32) -> u16 {
    let mut stat = [0u64; 3];
    match unsafe { host::fd_fdstat_get(fd, stat.as_mut_ptr().cast()) } {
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
    wait_readable(listener, |_| None)?;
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
/// `ri_data` must point to `ri_data_len` iovecs, and `ro_datalen` and `ro_flags` must be valid for writes at any alignment.
pub(crate) unsafe fn sock_recv(
    fd: u32,
    ri_data: *const WasiIovec,
    ri_data_len: u32,
    ri_flags: u32,
    ro_datalen: *mut u32,
    ro_flags: *mut u32,
) -> u16 {
    let iovs = std::slice::from_raw_parts(ri_data, ri_data_len as usize);
    let received = libc_socket(fd as i32).and_then(|socket| {
        no_flags(ri_flags)?;
        receive(socket, iovs, None)
    });
    errno(received.map(|count| {
        ro_datalen.write_unaligned(count);
        ro_flags.cast::<u16>().write_unaligned(0);
    }))
}

/// # Safety
/// `si_data` must point to `si_data_len` iovecs, and `so_datalen` must be valid for a write at any alignment.
pub(crate) unsafe fn sock_send(
    fd: u32,
    si_data: *const WasiIovec,
    si_data_len: u32,
    si_flags: u32,
    so_datalen: *mut u32,
) -> u16 {
    let iovs = std::slice::from_raw_parts(si_data, si_data_len as usize);
    let sent = libc_socket(fd as i32).and_then(|socket| {
        no_flags(si_flags)?;
        transmit(socket, iovs, None)
    });
    errno(sent.map(|count| so_datalen.write_unaligned(count)))
}

/// # Safety
/// The function reads no pointer, and is unsafe only to match the import in `p1_host.rs`.
pub(crate) unsafe fn sock_shutdown(fd: u32, how: u32) -> u16 {
    let shut = libc_socket(fd as i32).and_then(|socket| check(shutdown(socket, how as i32)));
    errno(shut.map(drop))
}

/// # Safety
/// `iovs` must point to `iovs_len` iovecs, and `nread` must be valid for a write at any alignment.
pub(crate) unsafe fn fd_read(
    fd: u32,
    iovs: *const WasiIovec,
    iovs_len: u32,
    nread: *mut u32,
) -> u16 {
    if libc_number(fd as i32).is_none() {
        if fd == STDIN_FD {
            if let Err(e) = wait_readable(fd as i32, |_| None) {
                return e.to_errno() as u16;
            }
            if WAITS_IN_LIBC {
                let read = check(readv(fd as i32, iovs, iovs_len as i32) as i32);
                return errno(read.map(|count| nread.write_unaligned(count as u32)));
            }
        }
        return host::fd_read(fd, iovs, iovs_len, nread);
    }
    let iovs = std::slice::from_raw_parts(iovs, iovs_len as usize);
    let received = libc_socket(fd as i32).and_then(|socket| receive(socket, iovs, None));
    errno(received.map(|count| nread.write_unaligned(count)))
}

/// # Safety
/// `iovs` must point to `iovs_len` iovecs, and `nwritten` must be valid for a write at any alignment.
pub(crate) unsafe fn fd_write(
    fd: u32,
    iovs: *const WasiIovec,
    iovs_len: u32,
    nwritten: *mut u32,
) -> u16 {
    if libc_number(fd as i32).is_none() {
        return host::fd_write(fd, iovs, iovs_len, nwritten);
    }
    let iovs = std::slice::from_raw_parts(iovs, iovs_len as usize);
    let sent = libc_socket(fd as i32).and_then(|socket| transmit(socket, iovs, None));
    errno(sent.map(|count| nwritten.write_unaligned(count)))
}

/// # Safety
/// `stat` must be valid for a write of the 24 bytes of a Preview 1 `fdstat`.
pub(crate) unsafe fn fd_fdstat_get(fd: u32, stat: *mut u8) -> u16 {
    let Some(libc_fd) = libc_number(fd as i32) else {
        return host::fd_fdstat_get(fd, stat);
    };
    let Some(ty) = socket_type(libc_fd) else {
        return WasiError::BadF.to_errno() as u16;
    };
    let flags = (fcntl(libc_fd, F_GETFL) & O_NONBLOCK) as u16;
    let mut fdstat = [0u8; 24];
    fdstat[0] = ty as u8;
    fdstat[2..4].copy_from_slice(&flags.to_le_bytes());
    fdstat[8..16].copy_from_slice(&SOCKET_RIGHTS.to_le_bytes());
    fdstat[16..24].copy_from_slice(&SOCKET_RIGHTS.to_le_bytes());
    stat.copy_from_nonoverlapping(fdstat.as_ptr(), fdstat.len());
    0
}

/// # Safety
/// The function reads no pointer, and is unsafe only to match the import in `p1_host.rs`.
pub(crate) unsafe fn fd_fdstat_set_flags(fd: u32, flags: u32) -> u16 {
    if libc_number(fd as i32).is_none() {
        return host::fd_fdstat_set_flags(fd, flags);
    }
    let set = libc_socket(fd as i32).and_then(|socket| match flags & !FDFLAGS_NONBLOCK {
        0 => check(fcntl(socket, F_SETFL, flags as i32)),
        _ => Err(WasiError::Inval),
    });
    errno(set.map(drop))
}

/// The timeout of a clock subscription in nanoseconds from the call, or the errno of its clock.
unsafe fn relative_timeout(subscription: &[u8]) -> Result<u64, u16> {
    let u64_at = |at: usize| u64::from_le_bytes(subscription[at..at + 8].try_into().unwrap());
    let timeout = u64_at(24);
    let flags = u16::from_le_bytes([subscription[40], subscription[41]]);
    if flags & SUBCLOCKFLAGS_ABSTIME == 0 {
        return Ok(timeout);
    }
    let clock_id = u32::from_le_bytes(subscription[16..20].try_into().unwrap());
    let mut now = 0;
    match host::clock_time_get(clock_id, 0, &mut now) {
        0 => Ok(timeout.saturating_sub(now)),
        errno => Err(errno),
    }
}

/// How to wait for an fd: wasi-libc polls a socket and the stdio, and a file of the adapter is always ready.
unsafe fn wait_for_fd(fd: u32, events: i16, fds: &mut Vec<PollFd>) -> Wait {
    let libc_fd = match libc_number(fd as i32) {
        Some(_) => libc_socket(fd as i32),
        None if fd <= STDERR_FD => Ok(fd as i32),
        None => {
            let mut stat = [0u8; 24];
            return Wait::Ready(host::fd_fdstat_get(fd, stat.as_mut_ptr()));
        }
    };
    match libc_fd {
        Ok(fd) => {
            fds.push(PollFd {
                fd,
                events,
                revents: 0,
            });
            Wait::Poll(fds.len() - 1)
        }
        Err(e) => Wait::Ready(e.to_errno() as u16),
    }
}

/// A call with a socket, with `WAITS_IN_LIBC`, or with `migration::trigger_interrupts_waits` becomes a `poll` of wasi-libc, and each other call goes to the adapter.
///
/// # Safety
/// `in_ptr` must point to `nsubscriptions` subscriptions, `out_ptr` must be valid for a write of as many events, and `nevents` for a write at any alignment.
pub(crate) unsafe fn poll_oneoff(
    in_ptr: *const u8,
    out_ptr: *mut u8,
    nsubscriptions: u32,
    nevents: *mut u32,
) -> u16 {
    let subscriptions =
        std::slice::from_raw_parts(in_ptr, nsubscriptions as usize * SUBSCRIPTION_SIZE);
    let tag = |subscription: &[u8]| subscription[8];
    let fd = |subscription: &[u8]| u32::from_le_bytes(subscription[16..20].try_into().unwrap());
    let names_socket = |subscription: &[u8]| {
        matches!(tag(subscription), EVENTTYPE_FD_READ | EVENTTYPE_FD_WRITE)
            && libc_number(fd(subscription) as i32).is_some()
    };
    let for_libc = nsubscriptions != 0
        && (WAITS_IN_LIBC
            || migration::trigger_interrupts_waits()
            || subscriptions
                .chunks_exact(SUBSCRIPTION_SIZE)
                .any(names_socket));
    if !for_libc {
        return host::poll_oneoff(in_ptr, out_ptr, nsubscriptions, nevents);
    }

    let mut fds = Vec::new();
    let mut waits = Vec::new();
    for subscription in subscriptions.chunks_exact(SUBSCRIPTION_SIZE) {
        waits.push(match tag(subscription) {
            EVENTTYPE_CLOCK => match relative_timeout(subscription) {
                Ok(nanos) => Wait::Clock(nanos),
                Err(errno) => Wait::Ready(errno),
            },
            EVENTTYPE_FD_READ => wait_for_fd(fd(subscription), POLLIN, &mut fds),
            EVENTTYPE_FD_WRITE => wait_for_fd(fd(subscription), POLLOUT, &mut fds),
            _ => Wait::Ready(WasiError::Inval.to_errno() as u16),
        });
    }

    let shortest = waits.iter().filter_map(|wait| match wait {
        Wait::Clock(nanos) => Some(*nanos),
        _ => None,
    });
    let timeout_millis = match shortest.min() {
        _ if waits.iter().any(|wait| matches!(wait, Wait::Ready(_))) => Some(0),
        Some(nanos) => Some(nanos.div_ceil(NANOS_PER_MILLI)),
        None => None,
    };
    if let Err(e) = poll_fds(&mut fds, timeout_millis) {
        return e.to_errno() as u16;
    }
    let no_fd_is_ready = fds.iter().all(|fd| fd.revents == 0)
        && !waits.iter().any(|wait| matches!(wait, Wait::Ready(_)));

    let mut count = 0;
    for (subscription, wait) in subscriptions.chunks_exact(SUBSCRIPTION_SIZE).zip(&waits) {
        let (errno, hangup) = match *wait {
            Wait::Ready(errno) => (errno, false),
            Wait::Clock(nanos)
                if no_fd_is_ready
                    && timeout_millis
                        .is_some_and(|millis| nanos <= millis.saturating_mul(NANOS_PER_MILLI)) =>
            {
                (0, false)
            }
            Wait::Poll(index) if fds[index].revents & POLLNVAL != 0 => {
                (WasiError::BadF.to_errno() as u16, false)
            }
            Wait::Poll(index) if fds[index].revents != 0 => (0, fds[index].revents & POLLHUP != 0),
            _ => continue,
        };
        let mut event = [0u8; EVENT_SIZE];
        event[..8].copy_from_slice(&subscription[..8]);
        event[8..10].copy_from_slice(&errno.to_le_bytes());
        event[10] = tag(subscription);
        if tag(subscription) == EVENTTYPE_FD_READ && errno == 0 {
            event[16..24].copy_from_slice(&1u64.to_le_bytes());
        }
        event[24..26].copy_from_slice(&(hangup as u16 * EVENTRWFLAGS_HANGUP).to_le_bytes());
        out_ptr
            .add(count * EVENT_SIZE)
            .copy_from_nonoverlapping(event.as_ptr(), EVENT_SIZE);
        count += 1;
    }
    nevents.write_unaligned(count as u32);
    0
}
