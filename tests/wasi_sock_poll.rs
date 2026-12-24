//! Polls sockets with `poll_oneoff` on wasm32-wasip2 or wasm32-wasip3, alone and together with a timeout and with other fds.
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

/// `open` and `accept` return an fd, or the negated errno when the call fails.
/// The other exports return an errno, except `load`.
/// Address 64 holds the WAMR address, address 256 the subscriptions, and address 1024 the events.
const GUEST: &str = r#"(module
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "poll_oneoff" (func $poll_oneoff (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_send" (func $sock_send (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_accept" (func $sock_accept (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_listen" (func $sock_listen (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $sock_open (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_bind" (func $sock_bind (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_connect" (func $sock_connect (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_addr_local" (func $sock_addr_local (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func $result_or_errno (param $errno i32) (result i32)
    (if (result i32) (local.get $errno)
      (then (i32.sub (i32.const 0) (local.get $errno)))
      (else (i32.load (i32.const 0)))))
  (func (export "store") (param $at i32) (param $value i32) (result i32)
    (i32.store (local.get $at) (local.get $value))
    (i32.const 0))
  (func (export "load") (param $at i32) (result i32)
    (i32.load (local.get $at)))
  (func (export "open") (param $family i32) (param $type i32) (result i32)
    (call $result_or_errno
      (call $sock_open (i32.const 0) (local.get $family) (local.get $type) (i32.const 0))))
  (func (export "bind") (param $fd i32) (result i32)
    (call $sock_bind (local.get $fd) (i32.const 64)))
  (func (export "connect") (param $fd i32) (result i32)
    (call $sock_connect (local.get $fd) (i32.const 64)))
  (func (export "local") (param $fd i32) (result i32)
    (call $sock_addr_local (local.get $fd) (i32.const 64)))
  (func (export "listen") (param $fd i32) (result i32)
    (call $sock_listen (local.get $fd) (i32.const 5)))
  (func (export "accept") (param $fd i32) (result i32)
    (call $result_or_errno (call $sock_accept (local.get $fd) (i32.const 0) (i32.const 0))))
  (func (export "fd_close") (param $fd i32) (result i32)
    (call $fd_close (local.get $fd)))
  (func (export "send") (param $fd i32) (param $len i32) (result i32)
    (i32.store (i32.const 8) (i32.const 2048))
    (i32.store (i32.const 12) (local.get $len))
    (call $sock_send (local.get $fd) (i32.const 8) (i32.const 1) (i32.const 0) (i32.const 0)))
  (func (export "poll") (param $count i32) (result i32)
    (call $poll_oneoff (i32.const 256) (i32.const 1024) (local.get $count) (i32.const 0)))
)"#;

const EBADF: i32 = 8;

const EVENTTYPE_CLOCK: u8 = 0;
const EVENTTYPE_FD_READ: u8 = 1;
const EVENTTYPE_FD_WRITE: u8 = 2;
const CLOCK_MONOTONIC: u8 = 1;

const CLOSED_FD: i32 = 99;
/// A number in the range of the socket fds, which no socket has.
const CLOSED_SOCKET_FD: i32 = (1 << 16) + 99;

const WAMR_ADDRESS: i32 = 64;
const SUBSCRIPTIONS: i32 = 256;
const EVENTS: i32 = 1024;
const BUFFER: i32 = 2048;

const WAMR_DGRAM: i32 = 0;
const WAMR_STREAM: i32 = 1;

const LOOPBACKS: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::LOCALHOST),
    IpAddr::V6(Ipv6Addr::LOCALHOST),
];

/// Each subscription starts with its userdata.
#[derive(Clone, Copy)]
enum Subscription {
    /// A timeout in milliseconds on the monotonic clock.
    Timeout(u64, u64),
    Read(u64, i32),
    Write(u64, i32),
}

impl Subscription {
    fn userdata(&self) -> u64 {
        match *self {
            Subscription::Timeout(userdata, _)
            | Subscription::Read(userdata, _)
            | Subscription::Write(userdata, _) => userdata,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Event {
    userdata: u64,
    errno: i32,
    ty: u8,
}

fn event(userdata: u64, ty: u8) -> Event {
    Event {
        userdata,
        errno: 0,
        ty,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Guest {
        inst: Rc<ModuleInst>,
        /// The guest runs with checkpoints enabled, which changes how the host waits for input.
        checkpoints: bool,
    }

    impl Guest {
        fn load(test: &str, checkpoints: bool) -> Self {
            let staged = format!("tests/{test}.wasm");
            std::fs::write(&staged, wat::parse_str(GUEST).expect("assemble the guest"))
                .expect("stage the guest");
            let mut module = Module::new("test");
            let parsed = parser::parse_bytecode(&mut module, &staged);
            let _ = std::fs::remove_file(&staged);
            parsed.expect("parse the guest");

            let imports: ImportObjects = FxHashMap::default();
            let inst = ModuleInst::new(&module, imports, Vec::new()).unwrap();
            Self { inst, checkpoints }
        }

        fn call(&self, name: &str, args: &[i32]) -> i32 {
            let func_addr = self.inst.get_export_func(name).unwrap();
            let args = args.iter().map(|&a| Val::Num(Num::I32(a))).collect();
            let mut runtime = Runtime::new(
                Rc::clone(&self.inst),
                &func_addr,
                args,
                RuntimeConfig {
                    enable_checkpoint: self.checkpoints,
                    ..RuntimeConfig::default()
                },
            )
            .unwrap();
            match runtime.run().unwrap().as_slice() {
                [Val::Num(Num::I32(result))] => *result,
                other => panic!("{name} returned {other:?}"),
            }
        }

        fn ok(&self, name: &str, args: &[i32]) -> i32 {
            let result = self.call(name, args);
            assert!(result >= 0, "{name}{args:?}: errno {}", -result);
            result
        }

        fn store(&self, at: i32, bytes: &[u8]) {
            for (i, word) in bytes.chunks(4).enumerate() {
                let mut padded = [0u8; 4];
                padded[..word.len()].copy_from_slice(word);
                self.call("store", &[at + 4 * i as i32, i32::from_le_bytes(padded)]);
            }
        }

        fn load_bytes(&self, at: i32, len: usize) -> Vec<u8> {
            let words = (0..len.div_ceil(4) as i32).map(|i| self.call("load", &[at + 4 * i]));
            let mut bytes: Vec<u8> = words.flat_map(i32::to_le_bytes).collect();
            bytes.truncate(len);
            bytes
        }

        fn store_wamr_addr(&self, addr: SocketAddr) {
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
            self.store(WAMR_ADDRESS, &bytes);
        }

        fn load_wamr_addr(&self) -> SocketAddr {
            let bytes = self.load_bytes(WAMR_ADDRESS, 24);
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

        fn open(&self, ip: IpAddr, ty: i32) -> i32 {
            self.ok("open", &[ip.is_ipv6() as i32, ty])
        }

        fn bound(&self, ip: IpAddr, ty: i32) -> (i32, SocketAddr) {
            let fd = self.open(ip, ty);
            self.store_wamr_addr(SocketAddr::new(ip, 0));
            assert_eq!(self.call("bind", &[fd]), 0, "bind {ip}");
            (fd, self.local_addr(fd))
        }

        fn local_addr(&self, fd: i32) -> SocketAddr {
            assert_eq!(self.call("local", &[fd]), 0, "local address of {fd}");
            self.load_wamr_addr()
        }

        fn connect(&self, fd: i32, addr: SocketAddr) {
            self.store_wamr_addr(addr);
            assert_eq!(self.call("connect", &[fd]), 0, "connect to {addr}");
        }

        fn send(&self, fd: i32, bytes: &[u8]) {
            self.store(BUFFER, bytes);
            assert_eq!(self.call("send", &[fd, bytes.len() as i32]), 0, "send");
        }

        /// Polls the subscriptions, and returns the events or the errno of `poll_oneoff`.
        fn poll(&self, subscriptions: &[Subscription]) -> Result<Vec<Event>, i32> {
            for (i, subscription) in subscriptions.iter().enumerate() {
                let mut bytes = [0u8; 48];
                bytes[..8].copy_from_slice(&subscription.userdata().to_le_bytes());
                match *subscription {
                    Subscription::Timeout(_, millis) => {
                        bytes[16] = CLOCK_MONOTONIC;
                        bytes[24..32].copy_from_slice(&(millis * 1_000_000).to_le_bytes());
                    }
                    Subscription::Read(_, fd) => {
                        bytes[8] = EVENTTYPE_FD_READ;
                        bytes[16..20].copy_from_slice(&fd.to_le_bytes());
                    }
                    Subscription::Write(_, fd) => {
                        bytes[8] = EVENTTYPE_FD_WRITE;
                        bytes[16..20].copy_from_slice(&fd.to_le_bytes());
                    }
                }
                self.store(SUBSCRIPTIONS + 48 * i as i32, &bytes);
            }
            match self.call("poll", &[subscriptions.len() as i32]) {
                0 => {}
                errno => return Err(errno),
            }
            let count = self.load_bytes(0, 4)[0] as usize;
            assert!(count <= subscriptions.len(), "{count} events");
            Ok((0..count)
                .map(|i| {
                    let event = self.load_bytes(EVENTS + 32 * i as i32, 32);
                    Event {
                        userdata: u64::from_le_bytes(event[..8].try_into().unwrap()),
                        errno: u16::from_le_bytes([event[8], event[9]]) as i32,
                        ty: event[10],
                    }
                })
                .collect())
        }

        fn close(&self, fds: &[i32]) {
            for &fd in fds {
                assert_eq!(self.call("fd_close", &[fd]), 0, "close {fd}");
            }
        }
    }

    #[test]
    #[cfg_attr(
        target_env = "p3",
        ignore = "`poll` of wasi-libc on wasm32-wasip3 reports an accepted socket as readable before data arrives"
    )]
    fn test_sock_poll_stream() {
        poll_stream(false);
    }

    #[test]
    #[cfg_attr(
        target_env = "p3",
        ignore = "`poll` of wasi-libc on wasm32-wasip3 reports an accepted socket as readable before data arrives"
    )]
    fn test_sock_poll_stream_with_checkpoints() {
        poll_stream(true);
    }

    fn poll_stream(checkpoints: bool) {
        let guest = Guest::load("wasi_sock_poll_stream", checkpoints);
        for ip in LOOPBACKS {
            let (listener, addr) = guest.bound(ip, WAMR_STREAM);
            assert_eq!(guest.call("listen", &[listener]), 0);
            let wait = [
                Subscription::Read(1, listener),
                Subscription::Timeout(2, 20),
            ];
            assert_eq!(guest.poll(&wait), Ok(vec![event(2, EVENTTYPE_CLOCK)]));

            let client = guest.open(ip, WAMR_STREAM);
            guest.connect(client, addr);
            assert_eq!(guest.poll(&wait), Ok(vec![event(1, EVENTTYPE_FD_READ)]));
            let accepted = guest.ok("accept", &[listener]);

            let wait = [
                Subscription::Timeout(3, 20),
                Subscription::Read(4, accepted),
                Subscription::Write(5, client),
            ];
            assert_eq!(guest.poll(&wait), Ok(vec![event(5, EVENTTYPE_FD_WRITE)]));
            guest.send(client, b"ping");
            assert_eq!(
                guest.poll(&wait),
                Ok(vec![
                    event(4, EVENTTYPE_FD_READ),
                    event(5, EVENTTYPE_FD_WRITE)
                ])
            );
            assert_eq!(
                guest.poll(&[Subscription::Read(6, accepted)]),
                Ok(vec![event(6, EVENTTYPE_FD_READ)])
            );
            guest.close(&[listener, client, accepted]);
        }
    }

    #[test]
    fn test_sock_poll_datagram() {
        poll_datagram(false);
    }

    #[test]
    fn test_sock_poll_datagram_with_checkpoints() {
        poll_datagram(true);
    }

    fn poll_datagram(checkpoints: bool) {
        let guest = Guest::load("wasi_sock_poll_datagram", checkpoints);
        for ip in LOOPBACKS {
            let (receiver, addr) = guest.bound(ip, WAMR_DGRAM);
            let sender = guest.open(ip, WAMR_DGRAM);
            guest.connect(sender, addr);
            let wait = [
                Subscription::Read(1, receiver),
                Subscription::Timeout(2, 20),
            ];
            assert_eq!(guest.poll(&wait), Ok(vec![event(2, EVENTTYPE_CLOCK)]));
            guest.send(sender, b"ping");
            assert_eq!(guest.poll(&wait), Ok(vec![event(1, EVENTTYPE_FD_READ)]));
            guest.close(&[receiver, sender]);
        }
    }

    #[test]
    fn test_sock_poll_other_fds() {
        poll_other_fds(false);
    }

    #[test]
    fn test_sock_poll_other_fds_with_checkpoints() {
        poll_other_fds(true);
    }

    fn poll_other_fds(checkpoints: bool) {
        let guest = Guest::load("wasi_sock_poll_other_fds", checkpoints);
        let ip = LOOPBACKS[0];
        let (socket, _) = guest.bound(ip, WAMR_DGRAM);
        let bad_fd = |userdata| Event {
            userdata,
            errno: EBADF,
            ty: EVENTTYPE_FD_READ,
        };
        for closed in [CLOSED_FD, CLOSED_SOCKET_FD] {
            let wait = [
                Subscription::Read(1, socket),
                Subscription::Read(2, closed),
                Subscription::Timeout(3, 5000),
            ];
            assert_eq!(guest.poll(&wait), Ok(vec![bad_fd(2)]), "fd {closed}");
        }
        guest.close(&[socket]);

        let wait = [
            Subscription::Read(4, socket),
            Subscription::Timeout(5, 5000),
        ];
        assert_eq!(guest.poll(&wait), Ok(vec![bad_fd(4)]), "closed socket");
        let timeout = [Subscription::Timeout(6, 20)];
        assert_eq!(guest.poll(&timeout), Ok(vec![event(6, EVENTTYPE_CLOCK)]));
    }
}
