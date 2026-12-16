//! Calls the socket functions on file descriptors that are not sockets.
//! An open descriptor gives ENOTSOCK (57), and a descriptor that is not open gives EBADF (8).

use chiwawa::{
    execution::module::*,
    execution::runtime::{Runtime, RuntimeConfig},
    execution::value::*,
    parser,
    structure::module::Module,
};
use rustc_hash::FxHashMap;
use std::rc::Rc;

/// Each export takes a file descriptor and returns the errno of one socket function.
const GUEST: &str = r#"(module
  (import "wasi_snapshot_preview1" "sock_accept" (func $sock_accept (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_recv" (func $sock_recv (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_send" (func $sock_send (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_shutdown" (func $sock_shutdown (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "accept") (param $fd i32) (result i32)
    (call $sock_accept (local.get $fd) (i32.const 0) (i32.const 64)))
  (func (export "recv") (param $fd i32) (result i32)
    (call $sock_recv (local.get $fd) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 64) (i32.const 68)))
  (func (export "send") (param $fd i32) (result i32)
    (call $sock_send (local.get $fd) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 64)))
  (func (export "shutdown") (param $fd i32) (result i32)
    (call $sock_shutdown (local.get $fd) (i32.const 1)))
)"#;

const ENOTSOCK: i32 = 57;
const EBADF: i32 = 8;

/// The preopened directory `.`, which is open and is not a socket.
const PREOPEN_FD: i32 = 3;
const CLOSED_FD: i32 = 99;

#[cfg(test)]
mod tests {
    use super::*;

    fn load_guest() -> Rc<ModuleInst> {
        let staged = "tests/wasi_sock_not_a_socket.wasm";
        std::fs::write(staged, wat::parse_str(GUEST).expect("assemble the guest"))
            .expect("stage the guest");
        let mut module = Module::new("test");
        let parsed = parser::parse_bytecode(&mut module, staged);
        let _ = std::fs::remove_file(staged);
        parsed.expect("parse the guest");

        let imports: ImportObjects = FxHashMap::default();
        ModuleInst::new(&module, imports, Vec::new()).unwrap()
    }

    fn call(inst: &Rc<ModuleInst>, name: &str, fd: i32) -> i32 {
        let func_addr = inst.get_export_func(name).unwrap();
        let mut runtime = Runtime::new(
            Rc::clone(inst),
            &func_addr,
            vec![Val::Num(Num::I32(fd))],
            RuntimeConfig::default(),
        )
        .unwrap();
        match runtime.run().unwrap().as_slice() {
            [Val::Num(Num::I32(errno))] => *errno,
            other => panic!("{name}({fd}) returned {other:?}"),
        }
    }

    #[test]
    fn test_sock_not_a_socket() {
        let inst = load_guest();
        let mut errnos = Vec::new();
        let mut expected = Vec::new();
        for name in ["accept", "recv", "send", "shutdown"] {
            for (fd, errno) in [(PREOPEN_FD, ENOTSOCK), (CLOSED_FD, EBADF)] {
                errnos.push((name, fd, call(&inst, name, fd)));
                expected.push((name, fd, errno));
            }
        }
        assert_eq!(errnos, expected);
    }
}
