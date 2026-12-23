//! Checkpoint and restore functionality for live migration.
//!
//! This module implements serialization and deserialization of runtime state,
//! enabling process migration, fault tolerance, and debugging capabilities.
//!
//! ## Serializable State
//!
//! Every thread contributes its register file, its activation frame stack and
//! its globals; the linear memory is shared and saved once.
//!
//! `FrameStack` fields that depend on host addresses are `#[serde(skip)]`:
//! `cached_mem_ptr` is re-cached from the restored memory, while
//! `enable_checkpoint` is set by `Runtime::run`. A frame names its function by
//! `func_idx`, so the body and handler array need no reconstruction at all.
//!
//! ## Trigger Mechanisms
//!
//! `poll_checkpoint` is invoked per instruction by the v2 dispatcher
//! (`dispatch_loop` at the loop head, `dispatch_tco` via the `next_handler`
//! shim in the `advance!` macro). The check resolves to one of two paths at
//! compile time:
//!
//! - **wasm32-wasip1-threads** (`target_feature = "atomics"`): background
//!   thread set up by `setup_checkpoint_monitor` watches the
//!   `checkpoint.trigger` file and fills every registered handler table with
//!   `checkpoint_trap`, so the dispatcher polls nothing at all.
//! - **wasm32-wasip1** (no atomics): `poll_checkpoint` throttles itself with
//!   `VmState.checkpoint_poll_counter` and only issues the WASI file-existence
//!   syscall every `CHECKPOINT_POLL_MASK + 1` (= 1024) instructions to keep
//!   the dispatcher overhead bounded.
//!
//! Either path triggers `Outcome::Trap(CheckpointRequested)`, which
//! `runtime.rs` translates into a `checkpoint` call.

use crate::error::RuntimeError;
use crate::execution::global::GlobalAddr;
use crate::execution::mem::MemAddr;
use crate::execution::module::ModuleInst;
use crate::execution::runtime::Runtime;
use crate::execution::state::{Stacks, VmState};
use crate::execution::value::Val;
use crate::wasi::descriptors::{self, Descriptor};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

const CHECKPOINT_TRIGGER_FILE: &str = "./checkpoint.trigger";
pub const CHECKPOINT_FILE: &str = "./checkpoint.bin";

/// Input waiters are registered only while a monitor thread exists.
static TRACK_INPUT_WAITS: AtomicBool = AtomicBool::new(false);

static CHECKPOINTS_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enable_checkpoints(enabled: bool) {
    CHECKPOINTS_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn checkpoints_enabled() -> bool {
    CHECKPOINTS_ENABLED.load(Ordering::Relaxed)
}

pub fn trigger_exists() -> bool {
    Path::new(CHECKPOINT_TRIGGER_FILE).exists()
}

pub fn take_trigger() -> bool {
    std::fs::remove_file(CHECKPOINT_TRIGGER_FILE).is_ok()
}

#[cfg(all(feature = "threads", target_env = "p2"))]
compile_error!(
    "the `threads` feature does not work on wasm32-wasip2, because a component cannot have threads. \
     Build for wasm32-wasip1-threads with `cargo build-tco-threads` or `cargo build-legacy-threads`."
);

#[cfg(all(
    feature = "threads",
    target_arch = "wasm32",
    not(target_env = "p2"),
    not(target_feature = "atomics")
))]
compile_error!(
    "the `threads` feature needs `cfg(target_feature = \"atomics\")`, which selects the checkpoint monitor thread. \
     Stable rustc hides this cfg even with `-C target-feature=+atomics`, and a checkpoint then stops only the `_start` thread. \
     Build with nightly on the threads target: `cargo +nightly build-tco-threads` or `cargo +nightly build-legacy-threads`."
);

cfg_if::cfg_if! {
    if #[cfg(all(
        target_arch = "wasm32",
        target_os = "wasi",
        target_env = "p1",
        target_feature = "atomics"
    ))] {
        use crate::structure::module::HandlerTable;
        use std::thread;
        use std::time::Duration;

        /// Safety: the tables live in the `Module`, which outlives the
        /// monitor, and the monitor only calls `fill` on them.
        pub struct MonitoredTables(Vec<*const HandlerTable>);
        unsafe impl Send for MonitoredTables {}

        impl MonitoredTables {
            pub fn new(tables: Vec<*const HandlerTable>) -> Self {
                MonitoredTables(tables)
            }

            fn fill_all(&self, handler: crate::execution::ir::Handler) {
                for table in &self.0 {
                    unsafe { (**table).fill(handler) };
                }
            }
        }

        pub fn setup_checkpoint_monitor(tables: MonitoredTables) {
            TRACK_INPUT_WAITS.store(true, Ordering::Relaxed);
            thread::spawn(move || loop {
                if std::path::Path::new(CHECKPOINT_TRIGGER_FILE).exists() {
                    tables.fill_all(crate::execution::handlers::checkpoint_trap);
                    crate::execution::atomics::interrupt_waiters();
                    let _ = std::fs::remove_file(CHECKPOINT_TRIGGER_FILE);
                    checkpoint_input_waiters(Path::new(CHECKPOINT_FILE));
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            });
        }

        /// The monitor writes the checkpoint when every live thread is an input waiter.
        fn checkpoint_input_waiters(output_path: &Path) {
            let mut rendezvous = lock_rendezvous();
            rendezvous.pending = true;
            loop {
                if rendezvous.written {
                    return;
                }
                if rendezvous.all_arrived() {
                    if let Some(waiter) = rendezvous.input_waiters.first() {
                        let runtime = unsafe { waiter.runtime() };
                        let _ = rendezvous.write(
                            &runtime.module_inst().mem_addrs,
                            runtime.next_tid(),
                            output_path,
                        );
                        drop(rendezvous);
                        ARRIVED.notify_all();
                        return;
                    }
                }
                rendezvous = ARRIVED
                    .wait(rendezvous)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }

        #[inline(always)]
        pub fn poll_checkpoint(_state: &mut VmState) -> bool {
            false
        }
    } else {
        /// Counter-throttled file poll: actual syscall only once every
        /// `CHECKPOINT_POLL_MASK + 1` instructions.
        #[inline(always)]
        pub fn poll_checkpoint(state: &mut VmState) -> bool {
            if !state.enable_checkpoint {
                return false;
            }
            do_poll_checkpoint(state)
        }

        #[inline(never)]
        fn do_poll_checkpoint(state: &mut VmState) -> bool {
            state.checkpoint_poll_counter = state.checkpoint_poll_counter.wrapping_add(1);
            if state.checkpoint_poll_counter & CHECKPOINT_POLL_MASK != 0 {
                return false;
            }
            if let Some(ref wasi) = state.module().wasi_impl {
                if wasi.check_file_exists(CHECKPOINT_TRIGGER_FILE) {
                    let _ = std::fs::remove_file(CHECKPOINT_TRIGGER_FILE);
                    return true;
                }
            }
            false
        }

        /// Throttle interval for non-atomics file polling (= every 1024 instructions).
        const CHECKPOINT_POLL_MASK: u32 = 0x3FF;
    }
}

/// Only the linear memory is shared; registers, frames and globals live in
/// `threads`, one entry each.
///
/// Tables are left out, which is wrong for a guest that writes them with
/// `table.set` or `table.fill`.
#[derive(Serialize, Deserialize, Debug)]
pub struct SerializableState {
    pub memory_data_compressed: Vec<u8>,
    pub next_tid: i32,
    pub threads: Vec<EncodedThread>,
    pub descriptors: Vec<Descriptor>,
}

/// Encoded by the thread it belongs to, because `Stacks` is not `Send`.
#[derive(Serialize, Deserialize, Debug)]
pub struct EncodedThread {
    pub is_main: bool,
    pub data: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct ThreadState {
    stacks: Stacks,
    globals: Vec<Val>,
}
thread_local! {
    static IS_WORKER: Cell<bool> = const { Cell::new(false) };
}

pub fn mark_worker() {
    IS_WORKER.with(|worker| worker.set(true));
}

pub fn serialize_thread(
    stacks: &Stacks,
    global_addrs: &[GlobalAddr],
) -> Result<EncodedThread, RuntimeError> {
    encode_thread(stacks, global_addrs, !IS_WORKER.with(Cell::get))
}

fn encode_thread(
    stacks: &Stacks,
    global_addrs: &[GlobalAddr],
    is_main: bool,
) -> Result<EncodedThread, RuntimeError> {
    let state = ThreadState {
        stacks: stacks.clone(),
        globals: global_addrs.iter().map(|global| global.get()).collect(),
    };
    let data =
        bincode::serialize(&state).map_err(|e| RuntimeError::SerializationError(e.to_string()))?;
    Ok(EncodedThread { is_main, data })
}

/// An input waiter is a thread inside a WASI call that waits for input.
struct InputWaiter {
    runtime: *const Runtime,
    is_main: bool,
}

/// # Safety
///
/// Only the thread holding the `RENDEZVOUS` lock reads `runtime`.
/// The owner registers under that lock before the call.
/// The owner takes the lock again after the call, before it touches the runtime.
unsafe impl Send for InputWaiter {}

impl InputWaiter {
    /// # Safety
    ///
    /// The caller holds the `RENDEZVOUS` lock for as long as it uses the result.
    /// `self` is still registered.
    unsafe fn runtime<'a>(&self) -> &'a Runtime {
        &*self.runtime
    }

    /// # Safety
    ///
    /// The caller holds the `RENDEZVOUS` lock.
    /// `self` is still registered.
    unsafe fn encode(&self) -> Result<EncodedThread, RuntimeError> {
        let runtime = self.runtime();
        encode_thread(
            runtime.stacks(),
            &runtime.module_inst().global_addrs,
            self.is_main,
        )
    }
}

struct Rendezvous {
    live_threads: usize,
    arrived: Vec<EncodedThread>,
    input_waiters: Vec<InputWaiter>,
    pending: bool,
    written: bool,
}

static RENDEZVOUS: Mutex<Rendezvous> = Mutex::new(Rendezvous {
    live_threads: 0,
    arrived: Vec::new(),
    input_waiters: Vec::new(),
    pending: false,
    written: false,
});
static ARRIVED: Condvar = Condvar::new();

impl Rendezvous {
    /// Every live thread has arrived or is an input waiter.
    fn all_arrived(&self) -> bool {
        let stopped = self.arrived.len() + self.input_waiters.len();
        stopped > 0 && stopped >= self.live_threads
    }

    /// Writes the checkpoint.
    /// Ends the process when it saved an input waiter.
    fn write(
        &mut self,
        mem_addrs: &[MemAddr],
        next_tid: i32,
        output_path: &Path,
    ) -> Result<(), RuntimeError> {
        let mut threads = std::mem::take(&mut self.arrived);
        let input_waiters = std::mem::take(&mut self.input_waiters);
        let result = input_waiters
            .iter()
            .try_for_each(|waiter| {
                threads.push(unsafe { waiter.encode() }?);
                Ok(())
            })
            .and_then(|()| write_checkpoint(threads, mem_addrs, next_tid, output_path));
        self.written = true;
        if input_waiters.is_empty() {
            return result;
        }
        match result {
            Ok(()) => {
                println!("Execution stopped for checkpoint.");
                std::process::exit(0)
            }
            Err(e) => {
                eprintln!("Checkpoint failed: {:?}", e);
                std::process::exit(1)
            }
        }
    }
}

/// Registers the calling thread as an input waiter.
/// Returns `false` when a checkpoint is pending.
pub fn enter_input_wait(runtime: &Runtime) -> bool {
    if !TRACK_INPUT_WAITS.load(Ordering::Relaxed) {
        return true;
    }
    let mut rendezvous = lock_rendezvous();
    if rendezvous.pending {
        return false;
    }
    rendezvous.input_waiters.push(InputWaiter {
        runtime,
        is_main: !IS_WORKER.with(Cell::get),
    });
    true
}

/// Removes the calling thread from the input waiters.
/// Returns `false` when a checkpoint saved the thread.
pub fn leave_input_wait(runtime: &Runtime) -> bool {
    if !TRACK_INPUT_WAITS.load(Ordering::Relaxed) {
        return true;
    }
    let mut rendezvous = lock_rendezvous();
    if rendezvous.written {
        return false;
    }
    rendezvous
        .input_waiters
        .retain(|waiter| !std::ptr::eq(waiter.runtime, runtime));
    true
}

fn lock_rendezvous() -> MutexGuard<'static, Rendezvous> {
    RENDEZVOUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn thread_started() {
    lock_rendezvous().live_threads += 1;
}

pub fn thread_finished() {
    let mut rendezvous = lock_rendezvous();
    rendezvous.live_threads = rendezvous.live_threads.saturating_sub(1);
    let all_arrived = rendezvous.all_arrived();
    drop(rendezvous);
    if all_arrived {
        ARRIVED.notify_all();
    }
}

pub fn rendezvous_and_checkpoint<P: AsRef<Path>>(
    thread: EncodedThread,
    mem_addrs: &[MemAddr],
    next_tid: i32,
    output_path: P,
) -> Result<(), RuntimeError> {
    let mut rendezvous = lock_rendezvous();
    rendezvous.pending = true;
    rendezvous.arrived.push(thread);
    loop {
        if rendezvous.written {
            return Ok(());
        }
        if rendezvous.all_arrived() {
            let result = rendezvous.write(mem_addrs, next_tid, output_path.as_ref());
            drop(rendezvous);
            ARRIVED.notify_all();
            return result;
        }
        rendezvous = ARRIVED
            .wait(rendezvous)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

fn write_checkpoint(
    threads: Vec<EncodedThread>,
    mem_addrs: &[MemAddr],
    next_tid: i32,
    output_path: &Path,
) -> Result<(), RuntimeError> {
    println!("Checkpointing state to {:?}...", output_path);

    let (memory_data_compressed, mem_raw_size) = match mem_addrs.first() {
        Some(mem_addr) => {
            let raw = mem_addr.get_data();
            let raw_len = raw.len();
            (lz4_flex::compress_prepend_size(&raw), raw_len)
        }
        None => (Vec::new(), 0),
    };

    // No compaction: `restore_offsets` truncates the register file on every return.
    let state = SerializableState {
        memory_data_compressed,
        next_tid,
        threads,
        descriptors: descriptors::snapshot(),
    };

    println!("Checkpoint component sizes:");
    println!(
        "  threads:            {} ({} bytes)",
        state.threads.len(),
        state.threads.iter().map(|t| t.data.len()).sum::<usize>()
    );
    println!(
        "  memory_data:        {} bytes (raw {} bytes, LZ4 compressed)",
        state.memory_data_compressed.len(),
        mem_raw_size
    );

    let encoded: Vec<u8> =
        bincode::serialize(&state).map_err(|e| RuntimeError::SerializationError(e.to_string()))?;

    println!("  descriptors:        {}", state.descriptors.len());
    println!("  total encoded:      {} bytes", encoded.len());

    let mut file =
        File::create(output_path).map_err(|e| RuntimeError::CheckpointSaveError(e.to_string()))?;
    file.write_all(&encoded)
        .map_err(|e| RuntimeError::CheckpointSaveError(e.to_string()))?;

    println!("Checkpoint successful ({} threads).", state.threads.len());
    Ok(())
}

pub fn load_checkpoint<P: AsRef<Path>>(input_path: P) -> Result<SerializableState, RuntimeError> {
    println!("Restoring state from {:?}...", input_path.as_ref());
    let mut file =
        File::open(input_path).map_err(|e| RuntimeError::CheckpointLoadError(e.to_string()))?;
    let mut encoded = Vec::new();
    file.read_to_end(&mut encoded)
        .map_err(|e| RuntimeError::CheckpointLoadError(e.to_string()))?;
    bincode::deserialize(&encoded[..])
        .map_err(|e| RuntimeError::DeserializationError(e.to_string()))
}

pub fn restore_memory(
    module_inst: &Rc<ModuleInst>,
    state: &SerializableState,
) -> Result<(), RuntimeError> {
    let Some(mem_addr) = module_inst.mem_addrs.first() else {
        if !state.memory_data_compressed.is_empty() {
            eprintln!(
                "Warning: Checkpoint contains memory data, but module has no memory instance."
            );
        }
        return Ok(());
    };
    let memory_data =
        lz4_flex::decompress_size_prepended(&state.memory_data_compressed).map_err(|e| {
            RuntimeError::DeserializationError(format!("LZ4 decompression failed: {}", e))
        })?;
    mem_addr.set_data(memory_data);
    println!("Memory state restored into module instance.");
    Ok(())
}

pub fn restore_thread(module_inst: &Rc<ModuleInst>, data: &[u8]) -> Result<Stacks, RuntimeError> {
    let mut thread: ThreadState = bincode::deserialize(data)
        .map_err(|e| RuntimeError::DeserializationError(e.to_string()))?;

    if module_inst.global_addrs.len() == thread.globals.len() {
        for (global_addr, value) in module_inst
            .global_addrs
            .iter()
            .zip(thread.globals.drain(..))
        {
            global_addr.set(value)?;
        }
    } else {
        eprintln!(
            "Warning: Mismatch in global variable count between module ({}) and checkpoint ({}). Globals not restored.",
            module_inst.global_addrs.len(),
            thread.globals.len()
        );
    }

    let mut stacks = thread.stacks;
    for frame_stack in stacks.activation_frame_stack.iter_mut() {
        frame_stack.module = Rc::as_ptr(module_inst);
    }
    Ok(stacks)
}
