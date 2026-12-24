//! Non-TCO (loop-style) dispatcher.
//!
//! Active when the `tco` feature is **not** set. WAMR-compatible default.
//! Runs a `loop { fetch handler; call; match outcome }` until one of the
//! sentinel outcomes (Halt/Trap/Yield) terminates dispatch.

#![cfg(not(feature = "tco"))]

use crate::error::RuntimeError;
use crate::execution::dispatch;
use crate::execution::ir::Outcome;
use crate::execution::migration;
use crate::execution::state::VmState;

/// Drive the dispatcher until an outcome other than `Continue` is returned.
pub fn execute_instructions(state: &mut VmState) -> Outcome {
    if state.enable_checkpoint {
        run::<true>(state)
    } else {
        run::<false>(state)
    }
}

fn run<const CHECKPOINT: bool>(state: &mut VmState) -> Outcome {
    loop {
        dispatch::yield_at_interval();
        // Per-instruction checkpoint poll (atomic flag or throttled file syscall).
        if CHECKPOINT && migration::poll_checkpoint(state) {
            state.trap = Some(RuntimeError::CheckpointRequested);
            return Outcome::Trap;
        }

        #[cfg(feature = "stats")]
        if !state.stats.is_null() {
            let idx = state.current_instr().handler_index();
            unsafe { (*state.stats).record_instruction(idx) };
        }

        #[cfg(feature = "trace")]
        if !state.tracer.is_null() {
            let ip = state.pc;
            let idx = state.current_instr().handler_index();
            let reg_file = state.reg_file();
            let globals = &state.module().global_addrs;
            unsafe {
                (*state.tracer).trace_instruction(ip, idx, reg_file, globals);
            }
        }

        let h = unsafe { *state.handlers.add(state.pc) };
        match h(state) {
            Outcome::Continue => continue,
            other => return other,
        }
    }
}
