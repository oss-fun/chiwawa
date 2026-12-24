//! Opens files and sockets in turn on wasm32-wasip2 or wasm32-wasip3, and checks that each fd reaches what it was opened for.
//! Sockets come from both the WAMR and the WasmEdge `sock_open`.
#![cfg(any(target_env = "p2", target_env = "p3"))]

use chiwawa::{
    execution::module::*,
    execution::runtime::{Runtime, RuntimeConfig},
    execution::value::*,
    parser,
    structure::module::Module,
};
use rustc_hash::FxHashMap;
use std::rc::Rc;

/// An `open_*` export returns an fd, or the negated errno when the call fails.
/// The other exports return an errno.
const GUEST: &str = r#"(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $sock_open_wamr (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $sock_open_wasmedge (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_close" (func $sock_close (param i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 256) "tests/testdir/wasi_sock_open_0.txt")
  (data (i32.const 320) "tests/testdir/wasi_sock_open_1.txt")
  (data (i32.const 384) "tests/testdir/wasi_sock_open_2.txt")
  (data (i32.const 448) "tests/testdir/wasi_sock_open_3.txt")
  (data (i32.const 1024) "file 0\n")
  (data (i32.const 1040) "file 1\n")
  (data (i32.const 1056) "file 2\n")
  (data (i32.const 1072) "file 3\n")
  (data (i32.const 2048) "socket\n")
  (func $fd_or_errno (param $errno i32) (result i32)
    (if (result i32) (local.get $errno)
      (then (i32.sub (i32.const 0) (local.get $errno)))
      (else (i32.load (i32.const 0)))))
  (func $write (param $fd i32) (param $ptr i32) (result i32)
    (i32.store (i32.const 8) (local.get $ptr))
    (i32.store (i32.const 12) (i32.const 7))
    (call $fd_write (local.get $fd) (i32.const 8) (i32.const 1) (i32.const 16)))
  (func (export "open_file") (param $i i32) (result i32)
    (call $fd_or_errno
      (call $path_open (i32.const 3) (i32.const 0)
        (i32.add (i32.const 256) (i32.mul (local.get $i) (i32.const 64))) (i32.const 34)
        (i32.const 9) (i64.const -1) (i64.const -1) (i32.const 0) (i32.const 0))))
  (func (export "open_wamr") (param $family i32) (param $type i32) (result i32)
    (call $fd_or_errno
      (call $sock_open_wamr (i32.const 0) (local.get $family) (local.get $type) (i32.const 0))))
  (func (export "open_wasmedge") (param $family i32) (param $type i32) (result i32)
    (call $fd_or_errno
      (call $sock_open_wasmedge (local.get $family) (local.get $type) (i32.const 0))))
  (func (export "write_file") (param $fd i32) (param $i i32) (result i32)
    (call $write (local.get $fd) (i32.add (i32.const 1024) (i32.mul (local.get $i) (i32.const 16)))))
  (func (export "write_socket") (param $fd i32) (result i32)
    (call $write (local.get $fd) (i32.const 2048)))
  (func (export "fd_close") (param $fd i32) (result i32)
    (call $fd_close (local.get $fd)))
  (func (export "sock_close") (param $fd i32) (result i32)
    (call $sock_close (local.get $fd)))
)"#;

const EBADF: i32 = 8;

const WAMR_INET4: i32 = 0;
const WAMR_INET6: i32 = 1;
const WAMR_DGRAM: i32 = 0;
const WAMR_STREAM: i32 = 1;
const WASMEDGE_INET4: i32 = 1;
const WASMEDGE_INET6: i32 = 2;
const WASMEDGE_DGRAM: i32 = 1;
const WASMEDGE_STREAM: i32 = 2;

/// What the guest asks to open, in the order it asks.
enum Open {
    File(i32),
    Wamr(i32, i32),
    WasmEdge(i32, i32),
}

const OPENS: [Open; 8] = [
    Open::File(0),
    Open::Wamr(WAMR_INET4, WAMR_STREAM),
    Open::File(1),
    Open::WasmEdge(WASMEDGE_INET4, WASMEDGE_DGRAM),
    Open::File(2),
    Open::Wamr(WAMR_INET6, WAMR_DGRAM),
    Open::WasmEdge(WASMEDGE_INET6, WASMEDGE_STREAM),
    Open::File(3),
];

fn path(i: i32) -> String {
    format!("tests/testdir/wasi_sock_open_{i}.txt")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_guest() -> Rc<ModuleInst> {
        let staged = "tests/wasi_sock_open.wasm";
        std::fs::write(staged, wat::parse_str(GUEST).expect("assemble the guest"))
            .expect("stage the guest");
        let mut module = Module::new("test");
        let parsed = parser::parse_bytecode(&mut module, staged);
        let _ = std::fs::remove_file(staged);
        parsed.expect("parse the guest");

        let imports: ImportObjects = FxHashMap::default();
        ModuleInst::new(&module, imports, Vec::new()).unwrap()
    }

    fn call(inst: &Rc<ModuleInst>, name: &str, args: &[i32]) -> i32 {
        let func_addr = inst.get_export_func(name).unwrap();
        let args = args.iter().map(|&a| Val::Num(Num::I32(a))).collect();
        let mut runtime =
            Runtime::new(Rc::clone(inst), &func_addr, args, RuntimeConfig::default()).unwrap();
        match runtime.run().unwrap().as_slice() {
            [Val::Num(Num::I32(result))] => *result,
            other => panic!("{name} returned {other:?}"),
        }
    }

    /// Fails with the first difference from what the guest should see.
    fn run(inst: &Rc<ModuleInst>) -> Result<(), String> {
        let mut files = Vec::new();
        let mut sockets = Vec::new();
        for open in &OPENS {
            let (what, fd) = match *open {
                Open::File(i) => (format!("open file {i}"), call(inst, "open_file", &[i])),
                Open::Wamr(family, ty) => (
                    format!("WAMR sock_open({family}, {ty})"),
                    call(inst, "open_wamr", &[family, ty]),
                ),
                Open::WasmEdge(family, ty) => (
                    format!("WasmEdge sock_open({family}, {ty})"),
                    call(inst, "open_wasmedge", &[family, ty]),
                ),
            };
            if fd < 0 {
                return Err(format!("{what}: errno {}", -fd));
            }
            match *open {
                Open::File(i) => files.push((i, fd)),
                Open::Wamr(..) => sockets.push(("sock_close", fd)),
                Open::WasmEdge(..) => sockets.push(("fd_close", fd)),
            }
        }

        let mut fds: Vec<i32> = files.iter().map(|&(_, fd)| fd).collect();
        fds.extend(sockets.iter().map(|&(_, fd)| fd));
        let count = fds.len();
        fds.sort_unstable();
        fds.dedup();
        if fds.len() != count {
            return Err(format!("fd numbers repeat: {files:?} {sockets:?}"));
        }

        for &(_, fd) in &sockets {
            call(inst, "write_socket", &[fd]);
        }
        for &(_, fd) in &sockets {
            for other in (fd - 8..fd + 8).filter(|n| fds.binary_search(n).is_err()) {
                let what = format!("close {other}, which the guest did not open");
                expect(call(inst, "fd_close", &[other]), EBADF, &what)?;
            }
        }
        for &(close, fd) in &sockets {
            expect(call(inst, close, &[fd]), 0, &format!("{close}({fd})"))?;
        }
        for &(close, fd) in &sockets {
            expect(
                call(inst, close, &[fd]),
                EBADF,
                &format!("{close}({fd}) again"),
            )?;
        }
        for &(i, fd) in &files {
            expect(
                call(inst, "write_file", &[fd, i]),
                0,
                &format!("write file {i}"),
            )?;
            expect(call(inst, "fd_close", &[fd]), 0, &format!("close file {i}"))?;
        }
        for &(i, _) in &files {
            let written = std::fs::read_to_string(path(i)).map_err(|e| e.to_string())?;
            if written != format!("file {i}\n") {
                return Err(format!("file {i} holds {written:?}"));
            }
        }
        Ok(())
    }

    fn expect(errno: i32, expected: i32, what: &str) -> Result<(), String> {
        if errno == expected {
            Ok(())
        } else {
            Err(format!("{what}: errno {errno}, expected {expected}"))
        }
    }

    #[test]
    fn test_sock_open() {
        let inst = load_guest();
        let outcome = run(&inst);
        for open in &OPENS {
            if let Open::File(i) = open {
                let _ = std::fs::remove_file(path(*i));
            }
        }
        outcome.unwrap();
    }
}
