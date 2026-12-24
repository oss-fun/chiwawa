//! Sends and receives on sockets of one guest on wasm32-wasip2 or wasm32-wasip3, and checks the bytes and errnos that the guest sees.
//! The guest uses `sock_send`, `sock_recv`, `fd_write`, `fd_read`, and the datagram calls of both WAMR and WasmEdge.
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

/// An export that opens, accepts, sends, or receives returns an fd or a byte count, or the negated errno.
/// The other exports return an errno, except `load`.
/// Each transfer uses two buffers, at addresses 1024 and 1100, whose lengths the caller gives.
/// Address 64 holds the WAMR address. Address 128 holds the WasmEdge address, and address 104 holds its port.
const GUEST: &str = r#"(module
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_get" (func $fd_fdstat_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_set_flags" (func $fd_fdstat_set_flags (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_recv" (func $sock_recv (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_send" (func $sock_send (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_shutdown" (func $sock_shutdown (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_accept" (func $sock_accept (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_listen" (func $sock_listen (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $sock_open (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_bind" (func $sock_bind (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_connect" (func $sock_connect (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_addr_local" (func $sock_addr_local (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_set_recv_timeout" (func $sock_set_recv_timeout (param i32 i64) (result i32)))
  (import "wasi_snapshot_preview1" "sock_send_to" (func $send_to_wamr (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_recv_from" (func $recv_from_wamr (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_send_to" (func $send_to_wasmedge (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_recv_from" (func $recv_from_wasmedge (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "poll_oneoff" (func $poll_oneoff (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 96) "\80\00\00\00\80\00\00\00")
  (func $result_or_errno (param $errno i32) (result i32)
    (if (result i32) (local.get $errno)
      (then (i32.sub (i32.const 0) (local.get $errno)))
      (else (i32.load (i32.const 0)))))
  (func $set_buffers (param $first i32) (param $second i32)
    (i32.store (i32.const 8) (i32.const 1024))
    (i32.store (i32.const 12) (local.get $first))
    (i32.store (i32.const 16) (i32.const 1100))
    (i32.store (i32.const 20) (local.get $second)))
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
  (func (export "shutdown") (param $fd i32) (param $how i32) (result i32)
    (call $sock_shutdown (local.get $fd) (local.get $how)))
  (func (export "fdstat") (param $fd i32) (result i32)
    (call $fd_fdstat_get (local.get $fd) (i32.const 32)))
  (func (export "set_flags") (param $fd i32) (param $flags i32) (result i32)
    (call $fd_fdstat_set_flags (local.get $fd) (local.get $flags)))
  (func (export "set_recv_timeout") (param $fd i32) (param $millis i32) (result i32)
    (call $sock_set_recv_timeout (local.get $fd)
      (i64.mul (i64.extend_i32_u (local.get $millis)) (i64.const 1000))))
  (func (export "wait_readable") (param $fd i32) (result i32)
    (local $errno i32)
    (i32.store8 (i32.const 2056) (i32.const 1))
    (i32.store (i32.const 2064) (local.get $fd))
    (local.set $errno
      (call $poll_oneoff (i32.const 2048) (i32.const 2112) (i32.const 1) (i32.const 2160)))
    (if (result i32) (local.get $errno)
      (then (local.get $errno))
      (else (i32.load16_u (i32.const 2120)))))
  (func (export "send") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (call $result_or_errno
      (call $sock_send (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 0) (i32.const 0))))
  (func (export "recv") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (call $result_or_errno
      (call $sock_recv (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 0) (i32.const 0) (i32.const 4))))
  (func (export "recv_peek") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (call $result_or_errno
      (call $sock_recv (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 1) (i32.const 0) (i32.const 4))))
  (func (export "write") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (call $result_or_errno
      (call $fd_write (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 0))))
  (func (export "read") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (call $result_or_errno
      (call $fd_read (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 0))))
  (func (export "send_to_wamr") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (call $result_or_errno
      (call $send_to_wamr (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 0) (i32.const 64) (i32.const 0))))
  (func (export "recv_from_wamr") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (call $result_or_errno
      (call $recv_from_wamr (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 0) (i32.const 64) (i32.const 0))))
  (func (export "send_to_wasmedge") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (call $result_or_errno
      (call $send_to_wasmedge (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 96)
        (i32.load (i32.const 104)) (i32.const 0) (i32.const 0))))
  (func (export "recv_from_wasmedge") (param $fd i32) (param $first i32) (param $second i32) (result i32)
    (call $set_buffers (local.get $first) (local.get $second))
    (i32.store (i32.const 104) (i32.const 0))
    (call $result_or_errno
      (call $recv_from_wasmedge (local.get $fd) (i32.const 8) (i32.const 2) (i32.const 96)
        (i32.const 0) (i32.const 104) (i32.const 0) (i32.const 4))))
)"#;

const EAGAIN: i32 = 6;
const EINVAL: i32 = 28;
const ENOTSUP: i32 = 58;
const EPIPE: i32 = 64;

const FILETYPE_SOCKET_DGRAM: u8 = 5;
const FILETYPE_SOCKET_STREAM: u8 = 6;
const FDFLAGS_APPEND: i32 = 1;
const FDFLAGS_NONBLOCK: i32 = 4;
const SHUT_WR: i32 = 2;

const FDSTAT: i32 = 32;
const WAMR_ADDRESS: i32 = 64;
const WASMEDGE_PORT: i32 = 104;
const WASMEDGE_ADDRESS: i32 = 128;
const FIRST_BUFFER: i32 = 1024;
const SECOND_BUFFER: i32 = 1100;

const WAMR_DGRAM: i32 = 0;
const WAMR_STREAM: i32 = 1;

const LOOPBACKS: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::LOCALHOST),
    IpAddr::V6(Ipv6Addr::LOCALHOST),
];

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

        fn store_wasmedge_addr(&self, addr: SocketAddr) {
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
            self.store(WASMEDGE_ADDRESS, &bytes);
            self.store(WASMEDGE_PORT, &(addr.port() as u32).to_le_bytes());
        }

        fn load_wasmedge_addr(&self) -> SocketAddr {
            let bytes = self.load_bytes(WASMEDGE_ADDRESS, 20);
            let port = self.load_bytes(WASMEDGE_PORT, 2);
            let port = u16::from_le_bytes([port[0], port[1]]);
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

        /// Returns the listener, the client, and the socket that the listener accepted.
        fn stream_pair(&self, ip: IpAddr) -> [i32; 3] {
            let (listener, addr) = self.bound(ip, WAMR_STREAM);
            assert_eq!(self.call("listen", &[listener]), 0);
            let client = self.open(ip, WAMR_STREAM);
            self.connect(client, addr);
            [listener, client, self.ok("accept", &[listener])]
        }

        /// Sends `first` and `second` as the two buffers of one call.
        fn send(&self, name: &str, fd: i32, first: &[u8], second: &[u8]) -> i32 {
            self.store(FIRST_BUFFER, first);
            self.store(SECOND_BUFFER, second);
            self.call(name, &[fd, first.len() as i32, second.len() as i32])
        }

        /// Receives into two buffers of the given lengths, and returns what each one got.
        fn recv(&self, name: &str, fd: i32, first: usize, second: usize) -> (Vec<u8>, Vec<u8>) {
            self.store(FIRST_BUFFER, &vec![0; first]);
            self.store(SECOND_BUFFER, &vec![0; second]);
            let count = self.ok(name, &[fd, first as i32, second as i32]) as usize;
            assert!(count <= first + second, "{name} returned {count}");
            (
                self.load_bytes(FIRST_BUFFER, count.min(first)),
                self.load_bytes(SECOND_BUFFER, count.saturating_sub(first)),
            )
        }

        /// The file type and the flags that `fd_fdstat_get` gives.
        fn fdstat(&self, fd: i32) -> (u8, i32) {
            assert_eq!(self.call("fdstat", &[fd]), 0, "fdstat of {fd}");
            let stat = self.load_bytes(FDSTAT, 4);
            (stat[0], u16::from_le_bytes([stat[2], stat[3]]) as i32)
        }

        fn close(&self, fds: &[i32]) {
            for &fd in fds {
                assert_eq!(self.call("fd_close", &[fd]), 0, "close {fd}");
            }
        }
    }

    fn halves(bytes: &[u8], first: usize) -> (Vec<u8>, Vec<u8>) {
        (bytes[..first].to_vec(), bytes[first..].to_vec())
    }

    #[test]
    fn test_sock_send_stream() {
        send_stream(false);
    }

    #[test]
    fn test_sock_send_stream_with_checkpoints() {
        send_stream(true);
    }

    fn send_stream(checkpoints: bool) {
        let guest = Guest::load("wasi_sock_send_stream", checkpoints);
        let message = b"hello, world";
        for ip in LOOPBACKS {
            let [listener, client, accepted] = guest.stream_pair(ip);
            let receives = ["recv", "read", "recv_from_wamr", "recv_from_wasmedge"];
            for (send, recv) in ["send", "write", "send", "write"].into_iter().zip(receives) {
                let sent = guest.send(send, client, &message[..7], &message[7..]);
                assert_eq!(sent, message.len() as i32, "{send} to {ip}");
                let received = guest.recv(recv, accepted, 5, 64);
                assert_eq!(received, halves(message, 5), "{recv} from {ip}");

                assert_eq!(guest.send(send, accepted, b"", b"reply"), 5);
                assert_eq!(guest.recv(recv, client, 64, 0), halves(b"reply", 5));
            }
            guest.close(&[listener, client, accepted]);
        }
    }

    #[test]
    fn test_sock_send_datagram() {
        send_datagram(false);
    }

    #[test]
    fn test_sock_send_datagram_with_checkpoints() {
        send_datagram(true);
    }

    fn send_datagram(checkpoints: bool) {
        let guest = Guest::load("wasi_sock_send_datagram", checkpoints);
        let message = b"datagram";
        for ip in LOOPBACKS {
            let (receiver, addr) = guest.bound(ip, WAMR_DGRAM);
            let sender = guest.open(ip, WAMR_DGRAM);
            assert_eq!(guest.fdstat(receiver), (FILETYPE_SOCKET_DGRAM, 0));

            guest.store_wamr_addr(addr);
            let sent = guest.send("send_to_wamr", sender, &message[..4], &message[4..]);
            assert_eq!(sent, message.len() as i32, "WAMR sock_send_to {addr}");
            let sender_addr = SocketAddr::new(ip, guest.local_addr(sender).port());
            let received = guest.recv("recv_from_wamr", receiver, 3, 64);
            assert_eq!(received, halves(message, 3));
            assert_eq!(guest.load_wamr_addr(), sender_addr);

            guest.store_wasmedge_addr(addr);
            let sent = guest.send("send_to_wasmedge", sender, &message[..4], &message[4..]);
            assert_eq!(sent, message.len() as i32, "WasmEdge sock_send_to {addr}");
            let received = guest.recv("recv_from_wasmedge", receiver, 3, 64);
            assert_eq!(received, halves(message, 3));
            assert_eq!(guest.load_wasmedge_addr(), sender_addr);

            guest.connect(sender, addr);
            for (send, recv) in [("send", "recv"), ("write", "read")] {
                assert_eq!(guest.send(send, sender, message, b""), message.len() as i32);
                assert_eq!(guest.recv(recv, receiver, 64, 0), halves(message, 8));
            }
            guest.close(&[receiver, sender]);
        }
    }

    #[test]
    fn test_sock_send_nonblocking() {
        send_nonblocking(false);
    }

    #[test]
    fn test_sock_send_nonblocking_with_checkpoints() {
        send_nonblocking(true);
    }

    fn send_nonblocking(checkpoints: bool) {
        let guest = Guest::load("wasi_sock_send_nonblocking", checkpoints);
        for ip in LOOPBACKS {
            let [listener, client, accepted] = guest.stream_pair(ip);
            assert_eq!(guest.fdstat(accepted), (FILETYPE_SOCKET_STREAM, 0));

            assert_eq!(guest.call("set_flags", &[accepted, FDFLAGS_NONBLOCK]), 0);
            assert_eq!(
                guest.fdstat(accepted),
                (FILETYPE_SOCKET_STREAM, FDFLAGS_NONBLOCK)
            );
            for recv in ["recv", "read", "recv_from_wamr", "recv_from_wasmedge"] {
                assert_eq!(guest.call(recv, &[accepted, 64, 0]), -EAGAIN, "{recv}");
            }

            assert_eq!(guest.send("send", client, b"late", b""), 4);
            assert_eq!(guest.call("wait_readable", &[accepted]), 0);
            assert_eq!(guest.recv("recv", accepted, 64, 0), halves(b"late", 4));

            let append = guest.call("set_flags", &[accepted, FDFLAGS_APPEND]);
            assert_eq!(append, EINVAL, "set a flag that no socket has");
            assert_eq!(guest.call("set_flags", &[accepted, 0]), 0);
            assert_eq!(guest.fdstat(accepted), (FILETYPE_SOCKET_STREAM, 0));
            guest.close(&[listener, client, accepted]);
        }
    }

    #[test]
    #[cfg_attr(
        target_env = "p3",
        ignore = "on wasm32-wasip3, a receive of wasi-libc gives ETIMEDOUT, not EAGAIN, at the receive timeout"
    )]
    fn test_sock_send_timeout() {
        send_timeout(false);
    }

    #[test]
    #[cfg_attr(
        target_env = "p3",
        ignore = "on wasm32-wasip3, a receive of wasi-libc gives ETIMEDOUT, not EAGAIN, at the receive timeout"
    )]
    fn test_sock_send_timeout_with_checkpoints() {
        send_timeout(true);
    }

    fn send_timeout(checkpoints: bool) {
        let guest = Guest::load("wasi_sock_send_timeout", checkpoints);
        let [listener, client, accepted] = guest.stream_pair(LOOPBACKS[0]);
        assert_eq!(guest.call("set_recv_timeout", &[accepted, 50]), 0);
        for recv in ["recv", "read", "recv_from_wamr", "recv_from_wasmedge"] {
            assert_eq!(guest.call(recv, &[accepted, 64, 0]), -EAGAIN, "{recv}");
        }
        assert_eq!(guest.send("send", client, b"late", b""), 4);
        assert_eq!(guest.recv("recv", accepted, 64, 0), halves(b"late", 4));
        guest.close(&[listener, client, accepted]);
    }

    #[test]
    fn test_sock_send_shutdown() {
        send_shutdown(false);
    }

    #[test]
    fn test_sock_send_shutdown_with_checkpoints() {
        send_shutdown(true);
    }

    fn send_shutdown(checkpoints: bool) {
        let guest = Guest::load("wasi_sock_send_shutdown", checkpoints);
        for ip in LOOPBACKS {
            let [listener, client, accepted] = guest.stream_pair(ip);
            assert_eq!(guest.send("send", client, b"last", b""), 4);
            assert_eq!(guest.call("recv_peek", &[accepted, 64, 0]), -ENOTSUP);
            assert_eq!(guest.call("shutdown", &[client, SHUT_WR]), 0);
            assert_eq!(guest.send("send", client, b"more", b""), -EPIPE);
            assert_eq!(guest.send("write", client, b"more", b""), -EPIPE);

            assert_eq!(guest.recv("recv", accepted, 64, 0), halves(b"last", 4));
            assert_eq!(guest.call("recv", &[accepted, 64, 0]), 0, "end of stream");
            assert_eq!(guest.call("read", &[accepted, 64, 0]), 0, "end of stream");
            assert_eq!(guest.send("send", accepted, b"back", b""), 4);
            assert_eq!(guest.recv("read", client, 64, 0), halves(b"back", 4));
            guest.close(&[listener, client, accepted]);
        }
    }
}
