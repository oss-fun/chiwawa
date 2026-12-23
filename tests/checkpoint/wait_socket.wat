;; Waits for input in three socket calls in sequence: an accept, a `poll_oneoff`, and a receive.
;; The guest prints 1 before the first wait, and the next number after each wait returns.
;; Nothing ends a wait during a run, so a checkpoint must land in each one.
;; The after-restore hook then supplies what the wait needs: a connection for the accept and the poll, and one byte for the receive.
;; The guest uses the socket calls of WAMR.
;; A check that fails prints 900000 + 1000 * (the number of checks so far) + (the errno, or 1 for a wrong value), and traps.
(module
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close" (func $fd_close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "poll_oneoff" (func $poll_oneoff (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_open" (func $sock_open (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_bind" (func $sock_bind (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_listen" (func $sock_listen (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_connect" (func $sock_connect (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_addr_local" (func $sock_addr_local (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_accept" (func $sock_accept (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_send" (func $sock_send (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sock_recv" (func $sock_recv (param i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $listener (mut i32) (i32.const 0))
  (global $client (mut i32) (i32.const 0))
  ;; The wait is the number that the guest printed last: 1 for the accept, 2 for the poll, and 3 for the receive.
  (global $wait (mut i32) (i32.const 0))
  (global $checks (mut i32) (i32.const 0))

  ;; The iovec of a printed line is at 0..8, its count of bytes written at 8..12, and the digit buffer at 16..48.
  ;; 128..152 holds the address of the listener: the IPv4 address is at 132, and the port is at 136.
  ;; 160, 164, 168, and 172 hold the fds of the listener, the client, the accepted socket, and the socket that the hook accepts.
  ;; 176..184 is the iovec of the byte to send at 192, and 200..208 is the iovec of the received byte at 208.
  ;; 184 holds a byte count, and 188 the receive flags.
  ;; 256..304 is the subscription, with its type at 264 and its fd at 272.
  ;; 320..352 is the event, and 356 holds the number of events.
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

  (func $must (param $errno i32)
    (global.set $checks (i32.add (global.get $checks) (i32.const 1)))
    (if (local.get $errno)
      (then
        (call $print (i32.add (i32.const 900000)
          (i32.add (i32.mul (global.get $checks) (i32.const 1000)) (local.get $errno))))
        (unreachable))))

  (func $start_wait (param $wait i32)
    (global.set $wait (local.get $wait))
    (call $print (local.get $wait)))

  (func (export "_start")
    (call $must (call $sock_open (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 160)))
    (global.set $listener (i32.load (i32.const 160)))
    (call $must (call $sock_bind (global.get $listener) (i32.const 128)))
    (call $must (call $sock_listen (global.get $listener) (i32.const 5)))
    (call $must (call $sock_addr_local (global.get $listener) (i32.const 128)))

    (call $start_wait (i32.const 1))
    (call $must (call $sock_accept (global.get $listener) (i32.const 0) (i32.const 168)))
    (call $must (call $fd_close (i32.load (i32.const 168))))
    (call $must (call $fd_close (global.get $client)))

    ;; The subscription is for a read from the listener, which is event type 1.
    (i32.store8 (i32.const 264) (i32.const 1))
    (i32.store (i32.const 272) (global.get $listener))
    (call $start_wait (i32.const 2))
    (call $must (call $poll_oneoff (i32.const 256) (i32.const 320) (i32.const 1) (i32.const 356)))
    (call $must (i32.ne (i32.load (i32.const 356)) (i32.const 1)))
    (call $must (call $sock_accept (global.get $listener) (i32.const 0) (i32.const 168)))

    (call $start_wait (i32.const 3))
    (call $must (call $sock_recv (global.get $client) (i32.const 200) (i32.const 1) (i32.const 0) (i32.const 184) (i32.const 188)))
    (call $must (i32.ne (i32.load8_u (i32.const 208)) (i32.const 42)))
    (call $print (i32.const 4)))

  ;; Chiwawa calls this export after a restore with --hook after-restore.
  ;; For the accept and the poll, it connects a new client to the listener.
  ;; For the receive, the restore connected the client again, so the hook accepts that connection and sends one byte.
  (func (export "chiwawa_after_restore")
    (if (i32.eq (global.get $wait) (i32.const 3))
      (then
        (call $must (call $sock_accept (global.get $listener) (i32.const 0) (i32.const 172)))
        (call $must (call $sock_send (i32.load (i32.const 172)) (i32.const 176) (i32.const 1) (i32.const 0) (i32.const 184))))
      (else
        (call $must (call $sock_open (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 164)))
        (global.set $client (i32.load (i32.const 164)))
        (call $must (call $sock_connect (global.get $client) (i32.const 128))))))
)
