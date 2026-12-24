//! Sets and reads socket options and resolves names on wasm32-wasip2 or wasm32-wasip3, with the calls of both WAMR and WasmEdge.
//! An option that wasi-libc does not have gives ENOPROTOOPT (50).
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

/// The WAMR options whose setter takes one i32, and whose getter stores the value at address 0.
const WAMR_OPTIONS: [&str; 7] = [
    "reuse_addr",
    "keep_alive",
    "recv_buf_size",
    "send_buf_size",
    "ip_ttl",
    "broadcast",
    "reuse_port",
];

/// The WAMR timeouts, which the exports take in milliseconds and the imports take in microseconds.
const WAMR_TIMEOUTS: [&str; 2] = ["recv_timeout", "send_timeout"];

/// `open` returns an fd, or the negated errno when the call fails.
/// The other exports return an errno, except `load`.
const GUEST_HEAD: &str = r#"(module
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $sock_open (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_set_linger" (func $set_linger (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_setsockopt" (func $setsockopt (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_getsockopt" (func $getsockopt (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_addr_resolve" (func $addr_resolve (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_getaddrinfo" (func $getaddrinfo (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
"#;

const GUEST_BODY: &str = r#"
  (memory (export "memory") 1)
  (func (export "store") (param $at i32) (param $value i32) (result i32)
    (i32.store (local.get $at) (local.get $value))
    (i32.const 0))
  (func (export "load") (param $at i32) (result i32)
    (i32.load (local.get $at)))
  (func (export "open") (param $family i32) (param $type i32) (result i32)
    (local $errno i32)
    (local.set $errno (call $sock_open (i32.const 0) (local.get $family) (local.get $type) (i32.const 0)))
    (if (result i32) (local.get $errno)
      (then (i32.sub (i32.const 0) (local.get $errno)))
      (else (i32.load (i32.const 0)))))
  (func (export "fd_close") (param $fd i32) (result i32)
    (call $fd_close (local.get $fd)))
  (func (export "set_linger") (param $fd i32) (param $on i32) (result i32)
    (call $set_linger (local.get $fd) (local.get $on) (i32.const 1)))
  (func (export "setsockopt") (param $fd i32) (param $name i32) (param $len i32) (result i32)
    (call $setsockopt (local.get $fd) (i32.const 0) (local.get $name) (i32.const 32) (local.get $len)))
  (func (export "getsockopt") (param $fd i32) (param $name i32) (result i32)
    (i32.store (i32.const 28) (i32.const 16))
    (call $getsockopt (local.get $fd) (i32.const 0) (local.get $name) (i32.const 32) (i32.const 28)))
  (func (export "addr_resolve") (result i32)
    (call $addr_resolve (i32.const 256) (i32.const 320) (i32.const 384) (i32.const 512) (i32.const 8) (i32.const 0)))
  (func (export "getaddrinfo") (param $node_len i32) (param $service_len i32) (result i32)
    (call $getaddrinfo (i32.const 256) (local.get $node_len) (i32.const 320) (local.get $service_len)
      (i32.const 400) (i32.const 24) (i32.const 4) (i32.const 0)))
)"#;

fn guest() -> String {
    let mut wat = GUEST_HEAD.to_string();
    let mut funcs = String::new();
    for (name, value_type) in WAMR_OPTIONS
        .iter()
        .map(|name| (name, "i32"))
        .chain(WAMR_TIMEOUTS.iter().map(|name| (name, "i64")))
    {
        wat += &format!(
            r#"(import "wasi_snapshot_preview1" "sock_set_{name}" (func $set_{name} (param i32 {value_type}) (result i32)))
               (import "wasi_snapshot_preview1" "sock_get_{name}" (func $get_{name} (param i32 i32) (result i32)))"#
        );
        let value = match value_type {
            "i64" => "(i64.mul (i64.extend_i32_u (local.get $value)) (i64.const 1000))",
            _ => "(local.get $value)",
        };
        funcs += &format!(
            r#"(func (export "set_{name}") (param $fd i32) (param $value i32) (result i32)
                 (call $set_{name} (local.get $fd) {value}))
               (func (export "get_{name}") (param $fd i32) (result i32)
                 (i64.store (i32.const 0) (i64.const 0))
                 (call $get_{name} (local.get $fd) (i32.const 0)))"#
        );
    }
    wat + GUEST_BODY.replacen("(func", &(funcs + "(func"), 1).as_str()
}

const EBADF: i32 = 8;
const ENOPROTOOPT: i32 = 50;
const ENOTSOCK: i32 = 57;
const EAI_NONAME: i32 = 84;

/// The preopened directory `.`, which is open and is not a socket.
const PREOPEN_FD: i32 = 3;
const CLOSED_FD: i32 = 99;

const WAMR_DGRAM: i32 = 0;
const WAMR_STREAM: i32 = 1;

const WASMEDGE_REUSE_ADDR: i32 = 0;
const WASMEDGE_BROADCAST: i32 = 4;
const WASMEDGE_SEND_BUF_SIZE: i32 = 5;
const WASMEDGE_RECV_BUF_SIZE: i32 = 6;
const WASMEDGE_KEEP_ALIVE: i32 = 7;
const WASMEDGE_LINGER: i32 = 9;
const WASMEDGE_RECV_TIMEOUT: i32 = 11;
const WASMEDGE_SEND_TIMEOUT: i32 = 12;
const WASMEDGE_UNKNOWN: i32 = 99;

const OPTION_VALUE: i32 = 32;
const NODE: i32 = 256;
const SERVICE: i32 = 320;
const WAMR_HINTS: i32 = 384;
const WASMEDGE_HINTS: i32 = 400;
const WAMR_RESULTS: i32 = 512;
const WASMEDGE_RESULTS: i32 = 1024;

const LOOPBACKS: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::LOCALHOST),
    IpAddr::V6(Ipv6Addr::LOCALHOST),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Family {
    Any,
    Inet4,
    Inet6,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Type {
    Any,
    Datagram,
    Stream,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Guest {
        inst: Rc<ModuleInst>,
    }

    impl Guest {
        fn load(test: &str) -> Self {
            let staged = format!("tests/{test}.wasm");
            std::fs::write(
                &staged,
                wat::parse_str(guest()).expect("assemble the guest"),
            )
            .expect("stage the guest");
            let mut module = Module::new("test");
            let parsed = parser::parse_bytecode(&mut module, &staged);
            let _ = std::fs::remove_file(&staged);
            parsed.expect("parse the guest");

            let imports: ImportObjects = FxHashMap::default();
            let inst = ModuleInst::new(&module, imports, Vec::new()).unwrap();
            Self { inst }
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

        fn store(&self, at: i32, bytes: &[u8]) {
            for (i, word) in bytes.chunks(4).enumerate() {
                let mut padded = [0u8; 4];
                padded[..word.len()].copy_from_slice(word);
                self.call("store", &[at + 4 * i as i32, i32::from_le_bytes(padded)]);
            }
        }

        fn store_words(&self, at: i32, words: &[i32]) {
            for (i, &word) in words.iter().enumerate() {
                self.call("store", &[at + 4 * i as i32, word]);
            }
        }

        fn load_bytes(&self, at: i32, len: usize) -> Vec<u8> {
            let words = (0..len.div_ceil(4) as i32).map(|i| self.call("load", &[at + 4 * i]));
            let mut bytes: Vec<u8> = words.flat_map(i32::to_le_bytes).collect();
            bytes.truncate(len);
            bytes
        }

        fn word(&self, at: i32) -> i32 {
            self.call("load", &[at])
        }

        fn open(&self, ip: IpAddr, ty: i32) -> i32 {
            let fd = self.call("open", &[ip.is_ipv6() as i32, ty]);
            assert!(fd >= 0, "open a socket for {ip}: errno {}", -fd);
            fd
        }

        fn close(&self, fd: i32) {
            assert_eq!(self.call("fd_close", &[fd]), 0, "close {fd}");
        }

        /// The value that a WAMR getter gives, or its errno.
        fn get_wamr(&self, option: &str, fd: i32) -> Result<i32, i32> {
            match self.call(&format!("get_{option}"), &[fd]) {
                0 => Ok(self.word(0)),
                errno => Err(errno),
            }
        }

        fn set_wamr(&self, option: &str, fd: i32, value: i32) -> i32 {
            self.call(&format!("set_{option}"), &[fd, value])
        }

        fn set_wasmedge(&self, fd: i32, name: i32, value: &[i32]) -> i32 {
            self.store_words(OPTION_VALUE, value);
            self.call("setsockopt", &[fd, name, 4 * value.len() as i32])
        }

        /// The words of the value that `sock_getsockopt` gives, or its errno.
        fn get_wasmedge(&self, fd: i32, name: i32) -> Result<Vec<i32>, i32> {
            match self.call("getsockopt", &[fd, name]) {
                0 => {
                    let words = self.word(OPTION_VALUE - 4) / 4;
                    Ok((0..words)
                        .map(|i| self.word(OPTION_VALUE + 4 * i))
                        .collect())
                }
                errno => Err(errno),
            }
        }

        fn store_names(&self, node: &str, service: &str) {
            self.store(NODE, &[node.as_bytes(), &[0; 4]].concat());
            self.store(SERVICE, &[service.as_bytes(), &[0; 4]].concat());
        }

        /// The addresses and types that the WAMR `sock_addr_resolve` gives, or its errno.
        fn resolve_wamr(
            &self,
            node: &str,
            service: &str,
            hints: Option<(Family, Type)>,
        ) -> Result<Vec<(SocketAddr, Type)>, i32> {
            self.store_names(node, service);
            let (family, ty) = hints.unwrap_or((Family::Any, Type::Any));
            let family = match family {
                Family::Inet4 => 0,
                Family::Inet6 => 1,
                Family::Any => 2,
            };
            let ty = match ty {
                Type::Any => -1,
                Type::Datagram => 0,
                Type::Stream => 1,
            };
            self.store_words(WAMR_HINTS, &[ty, family, hints.is_some() as i32]);
            match self.call("addr_resolve", &[]) {
                0 => {}
                errno => return Err(errno),
            }
            let count = self.word(0);
            assert!((1..=8).contains(&count), "{count} results");
            Ok((0..count)
                .map(|i| {
                    let entry = self.load_bytes(WAMR_RESULTS + 28 * i, 28);
                    let u16_at = |at: usize| u16::from_le_bytes([entry[at], entry[at + 1]]);
                    let addr = match entry[0] {
                        0 => {
                            let octets: [u8; 4] = entry[4..8].try_into().unwrap();
                            SocketAddr::from((octets, u16_at(8)))
                        }
                        1 => {
                            let groups: [u16; 8] = std::array::from_fn(|i| u16_at(4 + 2 * i));
                            SocketAddr::from((groups, u16_at(20)))
                        }
                        kind => panic!("address kind {kind}"),
                    };
                    let ty = match entry[24] {
                        0 => Type::Datagram,
                        1 => Type::Stream,
                        ty => panic!("socket type {ty}"),
                    };
                    (addr, ty)
                })
                .collect())
        }

        /// The addresses and types that the WasmEdge `sock_getaddrinfo` gives, or its errno.
        fn resolve_wasmedge(
            &self,
            node: &str,
            service: &str,
            family: Family,
            ty: Type,
        ) -> Result<Vec<(SocketAddr, Type)>, i32> {
            self.store_names(node, service);
            let family = match family {
                Family::Any => 0,
                Family::Inet4 => 1,
                Family::Inet6 => 2,
            };
            let ty = match ty {
                Type::Any => 0,
                Type::Datagram => 1,
                Type::Stream => 2,
            };
            self.store(WASMEDGE_HINTS, &[0; 28]);
            self.store(WASMEDGE_HINTS, &[0, 0, family, ty]);
            for i in 0..4 {
                let entry = WASMEDGE_RESULTS + 128 * i;
                let next = if i < 3 { entry + 128 } else { 0 };
                self.store(entry, &[0; 28]);
                self.store_words(entry + 12, &[entry + 32, 0, 0, next]);
                self.store_words(entry + 32, &[0, 26, entry + 48]);
            }
            self.store_words(24, &[WASMEDGE_RESULTS]);
            match self.call("getaddrinfo", &[node.len() as i32, service.len() as i32]) {
                0 => {}
                errno => return Err(errno),
            }
            let count = self.word(0);
            assert!((1..=4).contains(&count), "{count} results");
            Ok((0..count)
                .map(|i| {
                    let entry = WASMEDGE_RESULTS + 128 * i;
                    let info = self.load_bytes(entry, 4);
                    let data = self.load_bytes(entry + 48, 26);
                    let port = u16::from_be_bytes([data[0], data[1]]);
                    let addr = match info[2] {
                        1 => {
                            let octets: [u8; 4] = data[2..6].try_into().unwrap();
                            SocketAddr::from((octets, port))
                        }
                        2 => {
                            let octets: [u8; 16] = data[6..22].try_into().unwrap();
                            SocketAddr::from((octets, port))
                        }
                        family => panic!("address family {family}"),
                    };
                    let ty = match info[3] {
                        1 => Type::Datagram,
                        2 => Type::Stream,
                        ty => panic!("socket type {ty}"),
                    };
                    (addr, ty)
                })
                .collect())
        }
    }

    #[test]
    fn test_sock_option_wamr() {
        let guest = Guest::load("wasi_sock_option_wamr");
        for ip in LOOPBACKS {
            let stream = guest.open(ip, WAMR_STREAM);
            for (option, value) in [
                ("reuse_addr", 1),
                ("keep_alive", 1),
                ("recv_buf_size", 65536),
                ("send_buf_size", 65536),
                ("ip_ttl", 42),
                ("recv_timeout", 1500),
                ("send_timeout", 250),
            ] {
                assert_eq!(guest.set_wamr(option, stream, value), 0, "set {option}");
                let stored = match option {
                    "recv_timeout" | "send_timeout" => value * 1000,
                    _ => value,
                };
                assert_eq!(guest.get_wamr(option, stream), Ok(stored), "get {option}");
            }
            assert_eq!(guest.set_wamr("reuse_addr", stream, 0), 0);
            assert_eq!(guest.get_wamr("reuse_addr", stream), Ok(0));

            for option in ["broadcast", "reuse_port"] {
                assert_eq!(guest.set_wamr(option, stream, 1), ENOPROTOOPT, "{option}");
                assert_eq!(guest.get_wamr(option, stream), Err(ENOPROTOOPT), "{option}");
            }
            assert_eq!(guest.call("set_linger", &[stream, 1]), ENOPROTOOPT);

            let datagram = guest.open(ip, WAMR_DGRAM);
            assert_eq!(guest.set_wamr("ip_ttl", datagram, 7), 0);
            assert_eq!(guest.get_wamr("ip_ttl", datagram), Ok(7));
            assert_eq!(guest.set_wamr("keep_alive", datagram, 1), ENOPROTOOPT);

            guest.close(stream);
            guest.close(datagram);
        }
        for (fd, errno) in [(PREOPEN_FD, ENOTSOCK), (CLOSED_FD, EBADF)] {
            assert_eq!(guest.set_wamr("reuse_addr", fd, 1), errno, "set on {fd}");
            assert_eq!(guest.get_wamr("reuse_addr", fd), Err(errno), "get on {fd}");
        }
    }

    #[test]
    fn test_sock_option_wasmedge() {
        let guest = Guest::load("wasi_sock_option_wasmedge");
        for ip in LOOPBACKS {
            let stream = guest.open(ip, WAMR_STREAM);
            let options: [(i32, &[i32]); 6] = [
                (WASMEDGE_REUSE_ADDR, &[1]),
                (WASMEDGE_KEEP_ALIVE, &[1]),
                (WASMEDGE_RECV_BUF_SIZE, &[65536]),
                (WASMEDGE_SEND_BUF_SIZE, &[65536]),
                (WASMEDGE_RECV_TIMEOUT, &[1, 0, 500_000, 0]),
                (WASMEDGE_SEND_TIMEOUT, &[0, 0, 250_000, 0]),
            ];
            for (name, value) in options {
                assert_eq!(guest.set_wasmedge(stream, name, value), 0, "set {name}");
                let stored = guest.get_wasmedge(stream, name);
                assert_eq!(stored.as_deref(), Ok(value), "get {name}");
            }
            assert_eq!(
                guest.set_wasmedge(stream, WASMEDGE_BROADCAST, &[1]),
                ENOPROTOOPT
            );
            assert_eq!(
                guest.set_wasmedge(stream, WASMEDGE_LINGER, &[1, 1]),
                ENOPROTOOPT
            );
            for name in [WASMEDGE_BROADCAST, WASMEDGE_LINGER, WASMEDGE_UNKNOWN] {
                assert_eq!(guest.get_wasmedge(stream, name), Err(ENOPROTOOPT), "{name}");
            }
            guest.close(stream);
        }
        for (fd, errno) in [(PREOPEN_FD, ENOTSOCK), (CLOSED_FD, EBADF)] {
            let set = guest.set_wasmedge(fd, WASMEDGE_REUSE_ADDR, &[1]);
            assert_eq!(set, errno, "set on {fd}");
            let stored = guest.get_wasmedge(fd, WASMEDGE_REUSE_ADDR);
            assert_eq!(stored, Err(errno), "get on {fd}");
        }
    }

    /// Checks one resolver, which takes the node, the service, the family, and the type.
    fn resolves(
        resolve: impl Fn(&str, &str, Family, Type) -> Result<Vec<(SocketAddr, Type)>, i32>,
    ) {
        let v4: SocketAddr = "127.0.0.1:80".parse().unwrap();
        let v6: SocketAddr = "[::1]:443".parse().unwrap();
        assert_eq!(
            resolve("127.0.0.1", "80", Family::Any, Type::Stream),
            Ok(vec![(v4, Type::Stream)])
        );
        assert_eq!(
            resolve("127.0.0.1", "80", Family::Inet4, Type::Datagram),
            Ok(vec![(v4, Type::Datagram)])
        );
        assert_eq!(
            resolve("::1", "443", Family::Inet6, Type::Stream),
            Ok(vec![(v6, Type::Stream)])
        );
        assert_eq!(
            resolve("127.0.0.1", "80", Family::Inet6, Type::Stream),
            Err(EAI_NONAME)
        );
        assert_eq!(
            resolve("127.0.0.1", "no-such-service", Family::Any, Type::Stream),
            Err(EAI_NONAME)
        );

        let found = resolve("localhost", "8080", Family::Any, Type::Datagram).unwrap();
        for (addr, ty) in found {
            assert!(addr.ip().is_loopback(), "localhost resolved to {addr}");
            assert_eq!((addr.port(), ty), (8080, Type::Datagram));
        }
    }

    #[test]
    fn test_sock_resolve_wamr() {
        let guest = Guest::load("wasi_sock_resolve_wamr");
        let found = guest.resolve_wamr("127.0.0.1", "80", None).unwrap();
        assert!(found.contains(&("127.0.0.1:80".parse().unwrap(), Type::Stream)));
        resolves(|node, service, family, ty| guest.resolve_wamr(node, service, Some((family, ty))));
    }

    #[test]
    fn test_sock_resolve_wasmedge() {
        let guest = Guest::load("wasi_sock_resolve_wasmedge");
        let found = guest.resolve_wasmedge("127.0.0.1", "80", Family::Any, Type::Any);
        let found = found.unwrap();
        assert!(found.contains(&("127.0.0.1:80".parse().unwrap(), Type::Stream)));
        resolves(|node, service, family, ty| guest.resolve_wasmedge(node, service, family, ty));
    }
}
