# Sockets

This function is experimental, because it uses the non-standard socket APIs of WAMR and WasmEdge.

## Guest and host

The two extensions are in `wasi_snapshot_preview1`.
The parser finds each extension from the import name and the declared type.
Thus Chiwawa loads a guest that uses the socket library of one or the other runtime.

The `socket-wamr` or `socket-wasmedge` feature sets the host that Chiwawa calls.
This is necessary because a host does not accept a module that imports a function that the host does not supply.
Chiwawa decodes each call from the ABI of the guest into a shared representation (`std::net::SocketAddr`, family, type, option).
Chiwawa then encodes the call for the host.
Thus the guest ABI and the host ABI can be different.

A `wasm32-wasip1` build without a feature returns `ENOTSUP` for each extension call.
A `wasm32-wasip2` or `wasm32-wasip3` build has no feature, and its host is wasmtime.
See [wasmtime and the `wasm32-wasip2` build](#wasmtime-and-the-wasm32-wasip2-build).

A `wasm32-wasip1` build sends the standard `sock_accept`, `sock_recv`, `sock_send`, and `sock_shutdown` calls to the host without change.

## Available operations

- open, bind, connect, listen, accept, close
- send, recv, send_to, recv_from
- local and peer address
- name resolution, with a maximum of 32 results for each call
- options on WAMR and WasmEdge: SO_REUSEADDR, SO_KEEPALIVE, SO_BROADCAST, SO_RCVBUF, SO_SNDBUF, SO_RCVTIMEO, SO_SNDTIMEO, SO_LINGER.
- options on WAMR only: SO_REUSEPORT, IP_TTL, IP_MULTICAST_TTL, IP_MULTICAST_LOOP, IP_ADD_MEMBERSHIP, IP_DROP_MEMBERSHIP.
  WasmEdge has no IP-level options.
  Thus a build for WasmEdge returns `ENOPROTOOPT` for them, and it cannot receive multicast data.
- Chiwawa returns `ENOPROTOOPT` for all other options.

## Necessary host functions

- WAMR: `iwasm --addr-pool=<addr/mask>` for the addresses that the guest can use, and `--allow-resolve=<domain>` for name lookups.
- WasmEdge: a version with the V2 socket functions.

## wasmtime and the `wasm32-wasip2` build

wasmtime has no socket extension in `wasi_snapshot_preview1`.
It supplies sockets only through WASI Preview 2.
Thus a build for the `wasm32-wasip2` or `wasm32-wasip3` target is necessary for sockets on wasmtime.
This section tells about the `wasm32-wasip2` build, and the `wasm32-wasip3` build sends the socket calls with the same procedure.
The guest stays a Preview 1 module that uses the socket library of WAMR or WasmEdge.

```bash
cargo build-tco-p2   # or cargo build-legacy-p2
wasmtime run -S inherit-network=y -S allow-ip-name-lookup=y --dir . target/tco/wasm32-wasip2/release/chiwawa.wasm guest.wasm
```

- `-S inherit-network=y` lets the guest use the network of the host.
- `-S allow-ip-name-lookup=y` is necessary for name resolution.
- `-S cli-exit-with-code=y` is necessary when wasmtime reports that the import `exit-with-code` is missing.
  Some Rust toolchains make a component that imports this function.

### How the build sends the calls

In this build, `chiwawa.wasm` is a component.
Chiwawa imports the same `wasi_snapshot_preview1` functions as a `wasm32-wasip1` build.
The linker puts the Preview 1 adapter into the component.
The adapter changes each of these calls into WASI Preview 2 calls of the host.

The adapter has no socket functions.
Thus `src/wasi/socket/p2_host.rs` sends each socket call to a socket function of wasi-libc, for example `socket`, `bind`, or `recvfrom`.
wasi-libc then calls the WASI Preview 2 sockets of the host.
Chiwawa does not implement a socket.

The adapter and wasi-libc each have an fd table.
The table of the adapter contains the stdio and the files.
The table of wasi-libc contains the sockets.
Chiwawa adds 65536 to each fd number of wasi-libc.
Thus a socket and a file do not have the same number, and the number tells Chiwawa which table has the fd.

These calls operate on a socket fd:

- the calls of the two socket extensions
- `sock_accept`, `sock_recv`, `sock_send`, and `sock_shutdown`
- `fd_read`, `fd_write`, and `fd_close`
- `fd_fdstat_get` and `fd_fdstat_set_flags`, which accepts only `FDFLAGS_NONBLOCK`
- `poll_oneoff`

Each other `fd_` call returns `EBADF` for a socket fd.

A `poll_oneoff` call with a socket in its subscriptions becomes one `poll` call of wasi-libc.
`poll` waits for the sockets, the stdio, and the shortest timeout of the clock subscriptions.
The call reports a file of the adapter immediately.
A `poll_oneoff` call without a socket goes to the adapter.

### Differences from WAMR and WasmEdge

- The available options are SO_REUSEADDR, SO_KEEPALIVE, SO_RCVBUF, SO_SNDBUF, SO_RCVTIMEO, SO_SNDTIMEO, and IP_TTL.
  Chiwawa returns `ENOPROTOOPT` for each other option.
- On an IPv6 socket, IP_TTL sets the hop limit.
- wasi-libc has no receive flag and no send flag.
  Thus a call with a flag returns `ENOTSUP`, and a receive call does not report truncated data.
- A receive call with a sender address on a stream socket gives the address of the peer.
- Name resolution ignores the socket type in the hints.
  Each result has the socket type that the guest gave.
- `poll` of wasi-libc has a timeout in milliseconds.
  Thus `poll_oneoff` with a socket increases a timeout to the next full millisecond.
  For a read subscription, the result gives 1 as the number of available bytes.
- The `socket-wamr` and `socket-wasmedge` features do not compile for this target.
- A WASI Preview 2 component has no threads.
  Thus the `wasm32-wasip2` build cannot run with `--threads`.

### Differences on wasm32-wasip3

The `wasm32-wasip3` build with the `threads` feature sends more calls to wasi-libc (see [threads.md](threads.md#calls-that-wait)).
Each `poll_oneoff` call with a subscription becomes `poll`, and `fd_read` on stdin becomes `readv`.

With wasi-sdk 35 and wasmtime 52, the sockets of wasi-libc have these differences from the `wasm32-wasip2` build:

- `poll` reports `POLLIN` for an accepted stream socket before the peer sends data.
- A receive call returns `ETIMEDOUT`, not `EAGAIN`, when the receive timeout (SO_RCVTIMEO) ends.

The tests for these two cases compare each result with the result of the `wasm32-wasip2` build.
Thus they have the `ignore` attribute on `wasm32-wasip3`, and `cargo test` does not run them.

## Checkpoint and restore

A checkpoint records how the guest opened each socket, and a restore opens the socket again with the same fd.
See [migration.md](migration.md#files-and-sockets) for the data that Chiwawa records and the data that it cannot keep.
