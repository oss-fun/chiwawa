//! Connects two sockets of one guest on wasm32-wasip2 or wasm32-wasip3, and checks the addresses and errnos that the guest sees.
//! The guest uses the address formats of both WAMR and WasmEdge, with IPv4 and IPv6.
#![cfg(any(target_env = "p2", target_env = "p3"))]

use chiwawa::{
    execution::module::*,
    execution::runtime::{Runtime, RuntimeConfig},
    execution::value::*,
    parser,
    structure::module::Module,
};
use rustc_hash::FxHashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::rc::Rc;

/// An `open_*` or `accept*` export returns an fd, or the negated errno when the call fails.
/// The other exports return an errno, except `load`.
/// Address 64 holds the socket address, and address 56 holds the WasmEdge port.
const GUEST: &str = r#"(module
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $open_wamr (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_bind" (func $bind_wamr (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_connect" (func $connect_wamr (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_addr_local" (func $local_wamr (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_addr_remote" (func $peer_wamr (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $open_wasmedge (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_bind" (func $bind_wasmedge (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_connect" (func $connect_wasmedge (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_getlocaladdr" (func $local_wasmedge (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_getpeeraddr" (func $peer_wasmedge (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_listen" (func $listen (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_accept" (func $accept (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_accept" (func $accept_v1 (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 48) "\40\00\00\00\80\00\00\00")
  (func $fd_or_errno (param $errno i32) (result i32)
    (if (result i32) (local.get $errno)
      (then (i32.sub (i32.const 0) (local.get $errno)))
      (else (i32.load (i32.const 0)))))
  (func (export "store") (param $at i32) (param $value i32) (result i32)
    (i32.store (local.get $at) (local.get $value))
    (i32.const 0))
  (func (export "load") (param $at i32) (result i32)
    (i32.load (local.get $at)))
  (func (export "open_wamr") (param $family i32) (param $type i32) (result i32)
    (call $fd_or_errno
      (call $open_wamr (i32.const 0) (local.get $family) (local.get $type) (i32.const 0))))
  (func (export "bind_wamr") (param $fd i32) (result i32)
    (call $bind_wamr (local.get $fd) (i32.const 64)))
  (func (export "connect_wamr") (param $fd i32) (result i32)
    (call $connect_wamr (local.get $fd) (i32.const 64)))
  (func (export "local_wamr") (param $fd i32) (result i32)
    (call $local_wamr (local.get $fd) (i32.const 64)))
  (func (export "peer_wamr") (param $fd i32) (result i32)
    (call $peer_wamr (local.get $fd) (i32.const 64)))
  (func (export "open_wasmedge") (param $family i32) (param $type i32) (result i32)
    (call $fd_or_errno
      (call $open_wasmedge (local.get $family) (local.get $type) (i32.const 0))))
  (func (export "bind_wasmedge") (param $fd i32) (result i32)
    (call $bind_wasmedge (local.get $fd) (i32.const 48) (i32.load (i32.const 56))))
  (func (export "connect_wasmedge") (param $fd i32) (result i32)
    (call $connect_wasmedge (local.get $fd) (i32.const 48) (i32.load (i32.const 56))))
  (func (export "local_wasmedge") (param $fd i32) (result i32)
    (call $local_wasmedge (local.get $fd) (i32.const 48) (i32.const 56)))
  (func (export "peer_wasmedge") (param $fd i32) (result i32)
    (call $peer_wasmedge (local.get $fd) (i32.const 48) (i32.const 56)))
  (func (export "listen") (param $fd i32) (result i32)
    (call $listen (local.get $fd) (i32.const 5)))
  (func (export "accept") (param $fd i32) (param $fdflags i32) (result i32)
    (call $fd_or_errno (call $accept (local.get $fd) (local.get $fdflags) (i32.const 0))))
  (func (export "accept_v1") (param $fd i32) (result i32)
    (call $fd_or_errno (call $accept_v1 (local.get $fd) (i32.const 0))))
  (func (export "fd_close") (param $fd i32) (result i32)
    (call $fd_close (local.get $fd)))
)"#;

const EADDRINUSE: i32 = 3;
const EBADF: i32 = 8;
const ECONNREFUSED: i32 = 14;
const EINVAL: i32 = 28;
const ENOTCONN: i32 = 53;
const ENOTSOCK: i32 = 57;
const ENOTSUP: i32 = 58;

const FDFLAGS_APPEND: i32 = 1;
const FDFLAGS_NONBLOCK: i32 = 4;

/// The preopened directory `.`, which is open and is not a socket.
const PREOPEN_FD: i32 = 3;
const CLOSED_FD: i32 = 99;

const ADDRESS: i32 = 64;
const WASMEDGE_PORT: i32 = 56;

const LOOPBACKS: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::LOCALHOST),
    IpAddr::V6(Ipv6Addr::LOCALHOST),
];

#[derive(Clone, Copy, Debug)]
enum Abi {
    Wamr,
    WasmEdge,
}

#[derive(Clone, Copy)]
enum Type {
    Datagram,
    Stream,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Guest {
        inst: Rc<ModuleInst>,
        abi: Abi,
    }

    impl Guest {
        fn load(abi: Abi, test: &str) -> Self {
            let staged = format!("tests/{test}.wasm");
            std::fs::write(&staged, wat::parse_str(GUEST).expect("assemble the guest"))
                .expect("stage the guest");
            let mut module = Module::new("test");
            let parsed = parser::parse_bytecode(&mut module, &staged);
            let _ = std::fs::remove_file(&staged);
            parsed.expect("parse the guest");

            let imports: ImportObjects = FxHashMap::default();
            let inst = ModuleInst::new(&module, imports, Vec::new()).unwrap();
            Self { inst, abi }
        }

        fn call(&self, name: &str, args: &[i32]) -> i32 {
            let func_addr = self.inst.get_export_func(name).unwrap();
            let args = args.iter().map(|&a| Val::Num(Num::I32(a))).collect();
            let mut runtime = Runtime::new(
                Rc::clone(&self.inst),
                &func_addr,
                args,
                RuntimeConfig::default(),
            )
            .unwrap();
            match runtime.run().unwrap().as_slice() {
                [Val::Num(Num::I32(result))] => *result,
                other => panic!("{name} returned {other:?}"),
            }
        }

        fn call_abi(&self, name: &str, args: &[i32]) -> i32 {
            match self.abi {
                Abi::Wamr => self.call(&format!("{name}_wamr"), args),
                Abi::WasmEdge => self.call(&format!("{name}_wasmedge"), args),
            }
        }

        fn store(&self, at: i32, bytes: &[u8]) {
            for (i, word) in bytes.chunks_exact(4).enumerate() {
                let word = i32::from_le_bytes(word.try_into().unwrap());
                self.call("store", &[at + 4 * i as i32, word]);
            }
        }

        fn load_bytes<const N: usize>(&self, at: i32) -> [u8; N] {
            let mut bytes = [0; N];
            for (i, word) in bytes.chunks_exact_mut(4).enumerate() {
                word.copy_from_slice(&self.call("load", &[at + 4 * i as i32]).to_le_bytes());
            }
            bytes
        }

        fn store_addr(&self, addr: SocketAddr) {
            match self.abi {
                Abi::Wamr => {
                    let mut bytes = [0u8; 24];
                    let port = addr.port().to_le_bytes();
                    match addr.ip() {
                        IpAddr::V4(ip) => {
                            bytes[4..8].copy_from_slice(&ip.octets());
                            bytes[8..10].copy_from_slice(&port);
                        }
                        IpAddr::V6(ip) => {
                            bytes[0] = 1;
                            for (group, to) in ip.segments().iter().zip(bytes[4..].chunks_mut(2)) {
                                to.copy_from_slice(&group.to_le_bytes());
                            }
                            bytes[20..22].copy_from_slice(&port);
                        }
                    }
                    self.store(ADDRESS, &bytes);
                }
                Abi::WasmEdge => {
                    let mut bytes = [0u8; 20];
                    match addr.ip() {
                        IpAddr::V4(ip) => {
                            bytes[0] = 1;
                            bytes[2..6].copy_from_slice(&ip.octets());
                        }
                        IpAddr::V6(ip) => {
                            bytes[0] = 2;
                            bytes[2..18].copy_from_slice(&ip.octets());
                        }
                    }
                    self.store(ADDRESS, &bytes);
                    self.store(WASMEDGE_PORT, &(addr.port() as u32).to_le_bytes());
                }
            }
        }

        fn load_addr(&self) -> SocketAddr {
            match self.abi {
                Abi::Wamr => {
                    let bytes: [u8; 24] = self.load_bytes(ADDRESS);
                    let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
                    match bytes[0] {
                        0 => {
                            let octets: [u8; 4] = bytes[4..8].try_into().unwrap();
                            SocketAddr::from((octets, u16_at(8)))
                        }
                        1 => {
                            let groups: [u16; 8] = std::array::from_fn(|i| u16_at(4 + 2 * i));
                            SocketAddr::from((groups, u16_at(20)))
                        }
                        kind => panic!("address kind {kind}"),
                    }
                }
                Abi::WasmEdge => {
                    let bytes: [u8; 20] = self.load_bytes(ADDRESS);
                    let port = u32::from_le_bytes(self.load_bytes(WASMEDGE_PORT)) as u16;
                    match bytes[0] {
                        1 => {
                            let octets: [u8; 4] = bytes[2..6].try_into().unwrap();
                            SocketAddr::from((octets, port))
                        }
                        2 => {
                            let octets: [u8; 16] = bytes[2..18].try_into().unwrap();
                            SocketAddr::from((octets, port))
                        }
                        family => panic!("address family {family}"),
                    }
                }
            }
        }

        fn open(&self, ip: IpAddr, ty: Type) -> i32 {
            let first_code = match self.abi {
                Abi::Wamr => 0,
                Abi::WasmEdge => 1,
            };
            let family = first_code + ip.is_ipv6() as i32;
            let ty = first_code + matches!(ty, Type::Stream) as i32;
            self.opened(self.call_abi("open", &[family, ty]))
        }

        fn opened(&self, fd: i32) -> i32 {
            assert!(fd >= 0, "{:?}: errno {}", self.abi, -fd);
            fd
        }

        fn bind(&self, fd: i32, addr: SocketAddr) -> i32 {
            self.store_addr(addr);
            self.call_abi("bind", &[fd])
        }

        fn connect(&self, fd: i32, addr: SocketAddr) -> i32 {
            self.store_addr(addr);
            self.call_abi("connect", &[fd])
        }

        fn local_addr(&self, fd: i32) -> Result<SocketAddr, i32> {
            self.addr("local", fd)
        }

        fn peer_addr(&self, fd: i32) -> Result<SocketAddr, i32> {
            self.addr("peer", fd)
        }

        fn addr(&self, name: &str, fd: i32) -> Result<SocketAddr, i32> {
            match self.call_abi(name, &[fd]) {
                0 => Ok(self.load_addr()),
                errno => Err(errno),
            }
        }

        fn close(&self, fd: i32) {
            assert_eq!(self.call("fd_close", &[fd]), 0, "close {fd}");
        }

        fn listener(&self, ip: IpAddr) -> (i32, SocketAddr) {
            let fd = self.open(ip, Type::Stream);
            assert_eq!(self.bind(fd, SocketAddr::new(ip, 0)), 0, "bind {ip}");
            let addr = self.local_addr(fd).expect("read the bound address");
            assert_eq!(addr.ip(), ip);
            assert_ne!(addr.port(), 0);
            assert_eq!(self.call("listen", &[fd]), 0, "listen {ip}");
            (fd, addr)
        }
    }

    fn connects_and_accepts(guest: &Guest, ip: IpAddr) {
        let (listener, addr) = guest.listener(ip);
        let accepts: [(&str, &[i32]); 3] = [
            ("accept", &[listener, 0]),
            ("accept", &[listener, FDFLAGS_NONBLOCK]),
            ("accept_v1", &[listener]),
        ];
        let mut fds = vec![listener];
        for (name, args) in accepts {
            let client = guest.open(ip, Type::Stream);
            assert_eq!(guest.connect(client, addr), 0, "connect to {addr}");
            let accepted = guest.opened(guest.call(name, args));

            assert_eq!(guest.peer_addr(client), Ok(addr));
            let client_addr = guest.local_addr(client);
            assert!(client_addr.is_ok(), "{client_addr:?}");
            assert_eq!(guest.peer_addr(accepted), client_addr);
            assert_eq!(guest.local_addr(accepted), Ok(addr));
            fds.extend([client, accepted]);
        }

        let mut distinct = fds.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), fds.len(), "fd numbers repeat: {fds:?}");
        for &fd in &fds {
            guest.close(fd);
        }
        for &fd in &fds {
            assert_eq!(guest.peer_addr(fd), Err(EBADF), "peer of closed {fd}");
        }
    }

    fn reports_errnos(guest: &Guest, ip: IpAddr) {
        let any_port = SocketAddr::new(ip, 0);
        let (listener, addr) = guest.listener(ip);
        assert_eq!(guest.bind(listener, any_port), EINVAL, "bind again");

        let other = guest.open(ip, Type::Stream);
        assert_eq!(guest.peer_addr(other), Err(ENOTCONN));
        assert_eq!(guest.bind(other, addr), EADDRINUSE);

        let client = guest.open(ip, Type::Stream);
        assert_eq!(guest.connect(client, addr), 0);
        assert_eq!(
            guest.call("accept", &[listener, FDFLAGS_APPEND]),
            -EINVAL,
            "accept with a flag that no socket has"
        );
        guest.close(listener);

        let refused = guest.open(ip, Type::Stream);
        assert_eq!(guest.connect(refused, addr), ECONNREFUSED);

        let datagram = guest.open(ip, Type::Datagram);
        assert_eq!(guest.bind(datagram, any_port), 0);
        assert_eq!(guest.call("accept", &[datagram, 0]), -ENOTSUP);

        for fd in [other, client, refused, datagram] {
            guest.close(fd);
        }
    }

    fn rejects_other_fds(guest: &Guest, ip: IpAddr) {
        let addr = SocketAddr::new(ip, 0);
        for (fd, errno) in [(PREOPEN_FD, ENOTSOCK), (CLOSED_FD, EBADF)] {
            assert_eq!(guest.bind(fd, addr), errno, "bind {fd}");
            assert_eq!(guest.connect(fd, addr), errno, "connect {fd}");
            assert_eq!(guest.call("listen", &[fd]), errno, "listen {fd}");
            assert_eq!(guest.local_addr(fd), Err(errno), "local address of {fd}");
            assert_eq!(guest.peer_addr(fd), Err(errno), "peer address of {fd}");
        }
    }

    fn check(abi: Abi, test: &str) {
        let guest = Guest::load(abi, test);
        for ip in LOOPBACKS {
            connects_and_accepts(&guest, ip);
            reports_errnos(&guest, ip);
            rejects_other_fds(&guest, ip);
        }
    }

    #[test]
    fn test_sock_connect_wamr() {
        check(Abi::Wamr, "wasi_sock_connect_wamr");
    }

    #[test]
    fn test_sock_connect_wasmedge() {
        check(Abi::WasmEdge, "wasi_sock_connect_wasmedge");
    }
}
