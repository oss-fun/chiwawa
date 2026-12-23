;; Opens a listener and a datagram socket, prints 1, 2, ..., 2000 on their own lines, and then checks the two sockets.
;; A checkpoint lands during the count, so the checks run on the sockets that the restore opened.
;; The guest uses the socket calls of WAMR.
;; A check that fails prints 900000 + 1000 * (its position in `_start`) + (the errno, or 1 for a wrong value), and traps.
(module
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_set_flags" (func $fd_fdstat_set_flags (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $sock_open (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_bind" (func $sock_bind (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_listen" (func $sock_listen (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_connect" (func $sock_connect (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_addr_local" (func $sock_addr_local (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_addr_remote" (func $sock_addr_remote (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_accept" (func $sock_accept (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_send" (func $sock_send (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_recv" (func $sock_recv (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_set_reuse_addr" (func $sock_set_reuse_addr (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_get_reuse_addr" (func $sock_get_reuse_addr (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $listener (mut i32) (i32.const 0))
  (global $datagram (mut i32) (i32.const 0))
  (global $port (mut i32) (i32.const 0))
  (global $position (mut i32) (i32.const 0))

  ;; The iovec of a printed line is at 0..8, its count of bytes written at 8..12, the digit buffer at 16..48, and the last line at 64..80.
  ;; 128..152 holds a socket address: the IPv4 address is at 132, and the port is at 136.
  ;; 160, 164, and 168 hold the fds of the listener or datagram socket, the client, and the accepted socket.
  ;; 176..184 is the iovec of the byte to send at 192, and 200..208 is the iovec of the received byte at 208.
  ;; 184 holds a byte count, 188 the receive flags, and 212 the value of an option.
  (data (i32.const 64) "socket restored\n")
  (data (i32.const 132) "\7f\00\00\01")
  (data (i32.const 176) "\c0\00\00\00\01\00\00\00")
  (data (i32.const 192) "\2a")
  (data (i32.const 200) "\d0\00\00\00\01\00\00\00")

  (func $print (param $n i32)
    (local $p i32)
    (local.set $p (i32.const 47))
    (i32.store8 (local.get $p) (i32.const 10))
    (loop $digits
      (local.set $p (i32.sub (local.get $p) (i32.const 1)))
      (i32.store8 (local.get $p)
        (i32.add (i32.const 48) (i32.rem_u (local.get $n) (i32.const 10))))
      (local.set $n (i32.div_u (local.get $n) (i32.const 10)))
      (br_if $digits (local.get $n)))
    (i32.store (i32.const 0) (local.get $p))
    (i32.store (i32.const 4) (i32.sub (i32.const 48) (local.get $p)))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8))))

  (func $spin (param $k i32)
    (loop $l
      (local.set $k (i32.sub (local.get $k) (i32.const 1)))
      (br_if $l (local.get $k))))

  (func $must (param $errno i32)
    (global.set $position (i32.add (global.get $position) (i32.const 1)))
    (if (local.get $errno)
      (then
        (call $print (i32.add (i32.const 900000)
          (i32.add (i32.mul (global.get $position) (i32.const 1000)) (local.get $errno))))
        (unreachable))))

  (func (export "_start")
    (local $i i32)
    ;; The listener is a nonblocking TCP socket with SO_REUSEADDR, on a loopback port that the host selects.
    (call $must (call $sock_open (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 160)))
    (global.set $listener (i32.load (i32.const 160)))
    (call $must (call $sock_set_reuse_addr (global.get $listener) (i32.const 1)))
    (call $must (call $fd_fdstat_set_flags (global.get $listener) (i32.const 4)))
    (call $must (call $sock_bind (global.get $listener) (i32.const 128)))
    (call $must (call $sock_listen (global.get $listener) (i32.const 5)))
    (call $must (call $sock_addr_local (global.get $listener) (i32.const 128)))
    (global.set $port (i32.load16_u (i32.const 136)))
    ;; The datagram socket is connected to the port of the listener.
    (call $must (call $sock_open (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 160)))
    (global.set $datagram (i32.load (i32.const 160)))
    (call $must (call $sock_connect (global.get $datagram) (i32.const 128)))

    (loop $count
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (call $print (local.get $i))
      (call $spin (i32.const 50000))
      (br_if $count (i32.lt_u (local.get $i) (i32.const 2000))))

    ;; The datagram socket has the same peer.
    (i32.store16 (i32.const 136) (i32.const 0))
    (call $must (call $sock_addr_remote (global.get $datagram) (i32.const 128)))
    (call $must (i32.ne (i32.load16_u (i32.const 136)) (global.get $port)))
    ;; The listener has the same port and option.
    (i32.store16 (i32.const 136) (i32.const 0))
    (call $must (call $sock_addr_local (global.get $listener) (i32.const 128)))
    (call $must (i32.ne (i32.load16_u (i32.const 136)) (global.get $port)))
    (call $must (call $sock_get_reuse_addr (global.get $listener) (i32.const 212)))
    (call $must (i32.ne (i32.load8_u (i32.const 212)) (i32.const 1)))
    ;; The listener is nonblocking, so an accept with no connection returns EAGAIN, which is 6.
    (call $must (i32.ne (call $sock_accept (global.get $listener) (i32.const 0) (i32.const 168)) (i32.const 6)))
    ;; The listener accepts a connection, and the accepted socket receives the byte that the client sends.
    (call $must (call $fd_fdstat_set_flags (global.get $listener) (i32.const 0)))
    (call $must (call $sock_open (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 164)))
    (call $must (call $sock_connect (i32.load (i32.const 164)) (i32.const 128)))
    (call $must (call $sock_accept (global.get $listener) (i32.const 0) (i32.const 168)))
    (call $must (call $sock_send (i32.load (i32.const 164)) (i32.const 176) (i32.const 1) (i32.const 0) (i32.const 184)))
    (call $must (call $sock_recv (i32.load (i32.const 168)) (i32.const 200) (i32.const 1) (i32.const 0) (i32.const 184) (i32.const 188)))
    (call $must (i32.ne (i32.load8_u (i32.const 208)) (i32.const 42)))

    (i32.store (i32.const 0) (i32.const 64))
    (i32.store (i32.const 4) (i32.const 16))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8))))
)
