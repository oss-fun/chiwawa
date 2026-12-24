//! v2 dispatcher entry point — cfg-gated re-export of either the loop-style
//! or tail-call dispatcher.
//!
//! It also holds `yield_at_interval`, which the two dispatchers call for each instruction.

#[cfg(feature = "tco")]
pub use crate::execution::dispatch_tco::execute_instructions;

#[cfg(not(feature = "tco"))]
pub use crate::execution::dispatch_loop::execute_instructions;

cfg_if::cfg_if! {
    if #[cfg(all(target_env = "p3", feature = "threads"))] {
        use std::sync::atomic::{AtomicU32, Ordering};

        /// The dispatchers run this number of instructions between two yields of a cooperative thread.
        const INSTRUCTIONS_PER_YIELD: u32 = 1 << 16;

        /// This counter holds the instructions of all threads, because only one cooperative thread runs at a time.
        static INSTRUCTIONS: AtomicU32 = AtomicU32::new(0);

        /// Yields one time for each `INSTRUCTIONS_PER_YIELD` instructions, because the host does not stop a cooperative thread to run a different thread.
        #[inline(always)]
        pub fn yield_at_interval() {
            let count = INSTRUCTIONS.load(Ordering::Relaxed).wrapping_add(1);
            INSTRUCTIONS.store(count, Ordering::Relaxed);
            if count % INSTRUCTIONS_PER_YIELD == 0 {
                std::thread::yield_now();
            }
        }
    } else {
        /// Does nothing, because a thread of the other builds shares the processor without a yield.
        #[inline(always)]
        pub fn yield_at_interval() {}
    }
}
