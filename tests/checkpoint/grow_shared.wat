;; Spins until the after-restore hook grows the shared memory and sets the flag at address 0, and then prints "grown".
(module
  (import "wasi_snapshot_preview1" "fd_write"
    (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1 2 shared)

  ;; Memory layout: 0..4 flag, 8..16 iovec, 16..20 bytes written, 32..38 the line.
  (data (i32.const 32) "grown\n")

  ;; The restored thread writes to the page that the hook added.
  (func (export "_start")
    (loop $wait
      (br_if $wait (i32.eqz (i32.load (i32.const 0)))))
    (i32.store (i32.const 65536) (i32.const 1))
    (i32.store (i32.const 8) (i32.const 32))
    (i32.store (i32.const 12) (i32.const 6))
    (drop (call $fd_write (i32.const 1) (i32.const 8) (i32.const 1) (i32.const 16))))

  ;; A growth that fails traps, so the restored run exits with an error.
  (func (export "chiwawa_after_restore")
    (if (i32.eq (memory.grow (i32.const 1)) (i32.const -1))
      (then unreachable))
    (i32.store (i32.const 0) (i32.const 1)))
)
