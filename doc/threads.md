# Threads

Chiwawa runs a multi-threaded guest in two builds.
The guest is the same in the two builds, and the source of the host threads is different.

## Guest threads and host threads

The guest is a WASI Preview 1 module that uses wasi-threads.
It has a shared memory, it imports `wasi::thread-spawn`, and it exports `wasi_thread_start`.
The host runtime does not get this import, because Chiwawa handles it (`src/wasi/threads.rs`).

For each `wasi::thread-spawn` call of the guest, Chiwawa starts one host thread with `std::thread`.
That host thread runs one guest thread.
Each host thread has one interpreter instance, and all instances share one linear memory.

Thus the name wasi-threads applies to the guest in the two builds.
It applies to the host runtime only in the `wasm32-wasip1-threads` build:

| Build | Source of the host threads | Parallel threads |
|---|---|---|
| `wasm32-wasip1-threads` | wasi-threads of the host runtime | Yes |
| `wasm32-wasip3` with the `threads` feature | Cooperative threads of the Component Model | No |

The `--threads` option is necessary in the two builds.
Without `--threads`, the guest cannot make a thread, and it runs with one thread.

## The `wasm32-wasip1-threads` build

In this build, wasi-libc starts each `std::thread` with the `wasi::thread-spawn` function of the host runtime.
This call comes from Chiwawa, not from the guest.
Thus the host runtime must supply wasi-threads.

```bash
cargo build-tco-threads   # or cargo build-legacy-threads
wasmtime run -S threads=y target/tco-threads/wasm32-wasip1-threads/release/chiwawa.wasm guest.wasm --threads
```

wasmtime 36 accepts `-S threads=y`.
wasmtime 48 and subsequent releases do not accept this option.

## The `wasm32-wasip3` build

In this build, `chiwawa.wasm` is a component.
wasi-libc starts each `std::thread` as a cooperative thread of the Component Model.
Thus this build does not use the wasi-threads of the host runtime.
The guest continues to use wasi-threads, because Chiwawa handles its `wasi::thread-spawn` calls.

### Tools

These tools are necessary:

- A nightly Rust toolchain with the `wasm32-wasip3` target.
- wasi-sdk 35, with `wasm32-wasip3-clang` on `PATH`.
- wasmtime 48 or a subsequent release.

The wasi-libc that Rust supplies has no threads.
Thus the build aliases use `wasm32-wasip3-clang` as the linker, and it adds the wasi-libc of wasi-sdk.

```bash
cargo build-tco-p3-threads   # or cargo build-legacy-p3-threads
wasmtime run -W component-model-threading -S cli-exit-with-code=y target/tco-p3-threads/wasm32-wasip3/release/chiwawa.wasm guest.wasm --threads
```

- `-W component-model-threading` lets the component use the threads of the Component Model.
  wasmtime does not load the component without this option.
- `-S cli-exit-with-code=y` lets the guest give its exit code.

### Two wasmtime releases

No wasmtime release runs the two builds.
Thus `tests/wasmtime-p3.sh` runs the `wasm32-wasip3` build with the wasmtime that `WASMTIME_P3` names.
Without `WASMTIME_P3`, the script uses the first `wasmtime` on `PATH`.
The script adds the options that are necessary for this build.
`tests/wasi-threads/run.sh` tests the guest, and thus it runs on the two builds.

```bash
export WASMTIME_P3=/path/to/a/newer/wasmtime
cargo test-wasmtime-tco-p3-threads
CHIWAWA=target/tco-p3-threads/wasm32-wasip3/release/chiwawa.wasm RUNTIME="$PWD/tests/wasmtime-p3.sh" ./tests/wasi-threads/run.sh
CHIWAWA=target/tco-p3-threads/wasm32-wasip3/release/chiwawa.wasm RUNTIME="$PWD/tests/wasmtime-p3.sh" SOCKETS=1 ./tests/checkpoint/run.sh
```

### How a cooperative thread gives control

Each host thread of this build is a cooperative thread.
Only one cooperative thread runs at a time.
The host runtime does not stop a thread to run a different thread.
A thread gives control only when it waits or when it yields.

Thus the two dispatchers call `yield_at_interval` (`src/execution/dispatch.rs`) for each instruction.
This function yields one time for each 65536 instructions.
Without this yield, a guest thread that does not wait stops all other threads.

### Calls that wait

Chiwawa imports the `wasi_snapshot_preview1` functions, and the linker puts the Preview 1 adapter into the component.
A call of the adapter that waits stops all threads of the component.
A call of wasi-libc that waits stops only the thread that makes the call.
Thus these calls go to wasi-libc in this build:

- `fd_read` on stdin, which becomes `readv`
- each `poll_oneoff` call with a subscription, which becomes `poll`
- each socket call (see [sockets.md](sockets.md#wasmtime-and-the-wasm32-wasip2-build))

The file calls stay with the adapter, because a file call does not wait for input.

`proc_exit` also goes to wasi-libc, as `_Exit`.
The adapter of this target changes each exit code that is not 0 to 1.

### Checkpoint and restore

This build uses the monitor thread, the same as the `wasm32-wasip1-threads` build.
See [migration.md](migration.md#trigger-mechanisms).

### Limits

- The threads do not run in parallel.
- The sockets have the differences that [sockets.md](sockets.md#differences-on-wasm32-wasip3) gives.
- The `socket-wamr` and `socket-wasmedge` features select WAMR or WasmEdge as the host, and thus they do not compile for this target.
  A guest that uses the socket library of WAMR or WasmEdge runs on this build without a feature.
