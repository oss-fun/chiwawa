//! Each handler reads operands from the active `ProcessedInstr`, performs
//! its operation (inlined as a closure per handler), writes the result,
//! advances `state.pc`, and invokes the `advance!` macro to continue
//! dispatch. The macro expansion
//! depends on `cfg(feature = "tco")`:
//!
//! - **non-tco**: returns `Outcome::Continue` so the outer loop fetches the
//!   next instruction (and runs `migration::poll_checkpoint` itself).
//! - **tco**: tail-calls `next_handler(state)`, which inlines
//!   `migration::poll_checkpoint` and selects either the next normal handler
//!   from `state.handlers[state.pc]` or the `checkpoint_trap` sentinel.
//!   The single tail-call site lets LLVM emit `return_call_indirect`, so
//!   per-instruction checkpoint polling does not break tail-call
//!   optimization.
//!
//! Sentinel handlers terminate the chain:
//! - `halt`: function body reached the end (Outcome::Halt).
//! - `trap`: generic trap, error already stored in `state.trap`.
//! - `checkpoint_trap`: stores `RuntimeError::CheckpointRequested` and
//!   returns Outcome::Trap (selected by `next_handler` when polling fires).

#![allow(unused_unsafe)]

use crate::error::RuntimeError;
use crate::execution::atomics;
use crate::execution::func::{FuncAddr, FuncInst};
use crate::execution::ir::{Handler, Outcome, ProcessedInstr, RegOrLocal};
use crate::execution::mem::MemAddr;
use crate::execution::module::{GetInstanceByIdx, ModuleInst};
use crate::execution::operand;
use crate::execution::regs::Reg;
use crate::execution::state::{Frame, FrameStack, ModuleLevelInstr, VmState};
use crate::execution::table::TableAddr;
use crate::execution::value::Val;
use crate::structure::module::Func;
use arrayvec::ArrayVec;
use std::sync::atomic::{self, AtomicU16, AtomicU32, AtomicU64, AtomicU8};

// ============================================================================
// Handler index constants
//
// These indices identify each Wasm instruction handler. Numbered by Wasm
// opcode where applicable, with extensions in the 0xF0-0x103 range for
// type-specialized variants. The parser uses these to look up handlers via
// `select_handler` (and to populate the `handlers` array on each Func).
// ============================================================================

// Control Instructions
pub const HANDLER_IDX_UNREACHABLE: usize = 0x00;
pub const HANDLER_IDX_NOP: usize = 0x01;
pub const HANDLER_IDX_BLOCK: usize = 0x02;
pub const HANDLER_IDX_LOOP: usize = 0x03;
pub const HANDLER_IDX_IF: usize = 0x04;
pub const HANDLER_IDX_ELSE: usize = 0x05;
pub const HANDLER_IDX_END: usize = 0x0B;
pub const HANDLER_IDX_BR: usize = 0x0C;
pub const HANDLER_IDX_BR_IF: usize = 0x0D;
pub const HANDLER_IDX_BR_TABLE: usize = 0x0E;
pub const HANDLER_IDX_RETURN: usize = 0x0F;
pub const HANDLER_IDX_CALL: usize = 0x10;
pub const HANDLER_IDX_CALL_INDIRECT: usize = 0x11;

// Variable Instructions
pub const HANDLER_IDX_LOCAL_GET: usize = 0x20;
pub const HANDLER_IDX_LOCAL_SET: usize = 0x21;
/// `local.tee` shares the runtime handler with `local.set` but keeps a
/// distinct index so stats/trace output can label it correctly.
pub const HANDLER_IDX_LOCAL_TEE: usize = 0x22;

// Memory Instructions
pub const HANDLER_IDX_I32_LOAD: usize = 0x28;
pub const HANDLER_IDX_I64_LOAD: usize = 0x29;
pub const HANDLER_IDX_F32_LOAD: usize = 0x2A;
pub const HANDLER_IDX_F64_LOAD: usize = 0x2B;
pub const HANDLER_IDX_I32_LOAD8_S: usize = 0x2C;
pub const HANDLER_IDX_I32_LOAD8_U: usize = 0x2D;
pub const HANDLER_IDX_I32_LOAD16_S: usize = 0x2E;
pub const HANDLER_IDX_I32_LOAD16_U: usize = 0x2F;
pub const HANDLER_IDX_I64_LOAD8_S: usize = 0x30;
pub const HANDLER_IDX_I64_LOAD8_U: usize = 0x31;
pub const HANDLER_IDX_I64_LOAD16_S: usize = 0x32;
pub const HANDLER_IDX_I64_LOAD16_U: usize = 0x33;
pub const HANDLER_IDX_I64_LOAD32_S: usize = 0x34;
pub const HANDLER_IDX_I64_LOAD32_U: usize = 0x35;
pub const HANDLER_IDX_I32_STORE: usize = 0x36;
pub const HANDLER_IDX_I64_STORE: usize = 0x37;
pub const HANDLER_IDX_F32_STORE: usize = 0x38;
pub const HANDLER_IDX_F64_STORE: usize = 0x39;
pub const HANDLER_IDX_I32_STORE8: usize = 0x3A;
pub const HANDLER_IDX_I32_STORE16: usize = 0x3B;
pub const HANDLER_IDX_I64_STORE8: usize = 0x3C;
pub const HANDLER_IDX_I64_STORE16: usize = 0x3D;
pub const HANDLER_IDX_I64_STORE32: usize = 0x3E;
pub const HANDLER_IDX_MEMORY_SIZE: usize = 0x3F;
pub const HANDLER_IDX_MEMORY_GROW: usize = 0x40;

// Const Instructions
pub const HANDLER_IDX_I32_CONST: usize = 0x41;
pub const HANDLER_IDX_I64_CONST: usize = 0x42;
pub const HANDLER_IDX_F32_CONST: usize = 0x43;
pub const HANDLER_IDX_F64_CONST: usize = 0x44;

// Numeric Instructions - i32 comparison
pub const HANDLER_IDX_I32_EQZ: usize = 0x45;
pub const HANDLER_IDX_I32_EQ: usize = 0x46;
pub const HANDLER_IDX_I32_NE: usize = 0x47;
pub const HANDLER_IDX_I32_LT_S: usize = 0x48;
pub const HANDLER_IDX_I32_LT_U: usize = 0x49;
pub const HANDLER_IDX_I32_GT_S: usize = 0x4A;
pub const HANDLER_IDX_I32_GT_U: usize = 0x4B;
pub const HANDLER_IDX_I32_LE_S: usize = 0x4C;
pub const HANDLER_IDX_I32_LE_U: usize = 0x4D;
pub const HANDLER_IDX_I32_GE_S: usize = 0x4E;
pub const HANDLER_IDX_I32_GE_U: usize = 0x4F;

// Numeric Instructions - i64 comparison
pub const HANDLER_IDX_I64_EQZ: usize = 0x50;
pub const HANDLER_IDX_I64_EQ: usize = 0x51;
pub const HANDLER_IDX_I64_NE: usize = 0x52;
pub const HANDLER_IDX_I64_LT_S: usize = 0x53;
pub const HANDLER_IDX_I64_LT_U: usize = 0x54;
pub const HANDLER_IDX_I64_GT_S: usize = 0x55;
pub const HANDLER_IDX_I64_GT_U: usize = 0x56;
pub const HANDLER_IDX_I64_LE_S: usize = 0x57;
pub const HANDLER_IDX_I64_LE_U: usize = 0x58;
pub const HANDLER_IDX_I64_GE_S: usize = 0x59;
pub const HANDLER_IDX_I64_GE_U: usize = 0x5A;

// Numeric Instructions - f32 comparison
pub const HANDLER_IDX_F32_EQ: usize = 0x5B;
pub const HANDLER_IDX_F32_NE: usize = 0x5C;
pub const HANDLER_IDX_F32_LT: usize = 0x5D;
pub const HANDLER_IDX_F32_GT: usize = 0x5E;
pub const HANDLER_IDX_F32_LE: usize = 0x5F;
pub const HANDLER_IDX_F32_GE: usize = 0x60;

// Numeric Instructions - f64 comparison
pub const HANDLER_IDX_F64_EQ: usize = 0x61;
pub const HANDLER_IDX_F64_NE: usize = 0x62;
pub const HANDLER_IDX_F64_LT: usize = 0x63;
pub const HANDLER_IDX_F64_GT: usize = 0x64;
pub const HANDLER_IDX_F64_LE: usize = 0x65;
pub const HANDLER_IDX_F64_GE: usize = 0x66;

// Numeric Instructions - i32 arithmetic / bitwise
pub const HANDLER_IDX_I32_CLZ: usize = 0x67;
pub const HANDLER_IDX_I32_CTZ: usize = 0x68;
pub const HANDLER_IDX_I32_POPCNT: usize = 0x69;
pub const HANDLER_IDX_I32_ADD: usize = 0x6A;
pub const HANDLER_IDX_I32_SUB: usize = 0x6B;
pub const HANDLER_IDX_I32_MUL: usize = 0x6C;
pub const HANDLER_IDX_I32_DIV_S: usize = 0x6D;
pub const HANDLER_IDX_I32_DIV_U: usize = 0x6E;
pub const HANDLER_IDX_I32_REM_S: usize = 0x6F;
pub const HANDLER_IDX_I32_REM_U: usize = 0x70;
pub const HANDLER_IDX_I32_AND: usize = 0x71;
pub const HANDLER_IDX_I32_OR: usize = 0x72;
pub const HANDLER_IDX_I32_XOR: usize = 0x73;
pub const HANDLER_IDX_I32_SHL: usize = 0x74;
pub const HANDLER_IDX_I32_SHR_S: usize = 0x75;
pub const HANDLER_IDX_I32_SHR_U: usize = 0x76;
pub const HANDLER_IDX_I32_ROTL: usize = 0x77;
pub const HANDLER_IDX_I32_ROTR: usize = 0x78;

// Numeric Instructions - i64 arithmetic / bitwise
pub const HANDLER_IDX_I64_CLZ: usize = 0x79;
pub const HANDLER_IDX_I64_CTZ: usize = 0x7A;
pub const HANDLER_IDX_I64_POPCNT: usize = 0x7B;
pub const HANDLER_IDX_I64_ADD: usize = 0x7C;
pub const HANDLER_IDX_I64_SUB: usize = 0x7D;
pub const HANDLER_IDX_I64_MUL: usize = 0x7E;
pub const HANDLER_IDX_I64_DIV_S: usize = 0x7F;
pub const HANDLER_IDX_I64_DIV_U: usize = 0x80;
pub const HANDLER_IDX_I64_REM_S: usize = 0x81;
pub const HANDLER_IDX_I64_REM_U: usize = 0x82;
pub const HANDLER_IDX_I64_AND: usize = 0x83;
pub const HANDLER_IDX_I64_OR: usize = 0x84;
pub const HANDLER_IDX_I64_XOR: usize = 0x85;
pub const HANDLER_IDX_I64_SHL: usize = 0x86;
pub const HANDLER_IDX_I64_SHR_S: usize = 0x87;
pub const HANDLER_IDX_I64_SHR_U: usize = 0x88;
pub const HANDLER_IDX_I64_ROTL: usize = 0x89;
pub const HANDLER_IDX_I64_ROTR: usize = 0x8A;

// Numeric Instructions - f32 arithmetic / unary
pub const HANDLER_IDX_F32_ABS: usize = 0x8B;
pub const HANDLER_IDX_F32_NEG: usize = 0x8C;
pub const HANDLER_IDX_F32_CEIL: usize = 0x8D;
pub const HANDLER_IDX_F32_FLOOR: usize = 0x8E;
pub const HANDLER_IDX_F32_TRUNC: usize = 0x8F;
pub const HANDLER_IDX_F32_NEAREST: usize = 0x90;
pub const HANDLER_IDX_F32_SQRT: usize = 0x91;
pub const HANDLER_IDX_F32_ADD: usize = 0x92;
pub const HANDLER_IDX_F32_SUB: usize = 0x93;
pub const HANDLER_IDX_F32_MUL: usize = 0x94;
pub const HANDLER_IDX_F32_DIV: usize = 0x95;
pub const HANDLER_IDX_F32_MIN: usize = 0x96;
pub const HANDLER_IDX_F32_MAX: usize = 0x97;
pub const HANDLER_IDX_F32_COPYSIGN: usize = 0x98;

// Numeric Instructions - f64 arithmetic / unary
pub const HANDLER_IDX_F64_ABS: usize = 0x99;
pub const HANDLER_IDX_F64_NEG: usize = 0x9A;
pub const HANDLER_IDX_F64_CEIL: usize = 0x9B;
pub const HANDLER_IDX_F64_FLOOR: usize = 0x9C;
pub const HANDLER_IDX_F64_TRUNC: usize = 0x9D;
pub const HANDLER_IDX_F64_NEAREST: usize = 0x9E;
pub const HANDLER_IDX_F64_SQRT: usize = 0x9F;
pub const HANDLER_IDX_F64_ADD: usize = 0xA0;
pub const HANDLER_IDX_F64_SUB: usize = 0xA1;
pub const HANDLER_IDX_F64_MUL: usize = 0xA2;
pub const HANDLER_IDX_F64_DIV: usize = 0xA3;
pub const HANDLER_IDX_F64_MIN: usize = 0xA4;
pub const HANDLER_IDX_F64_MAX: usize = 0xA5;
pub const HANDLER_IDX_F64_COPYSIGN: usize = 0xA6;

// Conversion Instructions
pub const HANDLER_IDX_I32_WRAP_I64: usize = 0xA7;
pub const HANDLER_IDX_I32_TRUNC_F32_S: usize = 0xA8;
pub const HANDLER_IDX_I32_TRUNC_F32_U: usize = 0xA9;
pub const HANDLER_IDX_I32_TRUNC_F64_S: usize = 0xAA;
pub const HANDLER_IDX_I32_TRUNC_F64_U: usize = 0xAB;
pub const HANDLER_IDX_I64_EXTEND_I32_S: usize = 0xAC;
pub const HANDLER_IDX_I64_EXTEND_I32_U: usize = 0xAD;
pub const HANDLER_IDX_I64_TRUNC_F32_S: usize = 0xAE;
pub const HANDLER_IDX_I64_TRUNC_F32_U: usize = 0xAF;
pub const HANDLER_IDX_I64_TRUNC_F64_S: usize = 0xB0;
pub const HANDLER_IDX_I64_TRUNC_F64_U: usize = 0xB1;
pub const HANDLER_IDX_F32_CONVERT_I32_S: usize = 0xB2;
pub const HANDLER_IDX_F32_CONVERT_I32_U: usize = 0xB3;
pub const HANDLER_IDX_F32_CONVERT_I64_S: usize = 0xB4;
pub const HANDLER_IDX_F32_CONVERT_I64_U: usize = 0xB5;
pub const HANDLER_IDX_F32_DEMOTE_F64: usize = 0xB6;
pub const HANDLER_IDX_F64_CONVERT_I32_S: usize = 0xB7;
pub const HANDLER_IDX_F64_CONVERT_I32_U: usize = 0xB8;
pub const HANDLER_IDX_F64_CONVERT_I64_S: usize = 0xB9;
pub const HANDLER_IDX_F64_CONVERT_I64_U: usize = 0xBA;
pub const HANDLER_IDX_F64_PROMOTE_F32: usize = 0xBB;
pub const HANDLER_IDX_I32_REINTERPRET_F32: usize = 0xBC;
pub const HANDLER_IDX_I64_REINTERPRET_F64: usize = 0xBD;
pub const HANDLER_IDX_F32_REINTERPRET_I32: usize = 0xBE;
pub const HANDLER_IDX_F64_REINTERPRET_I64: usize = 0xBF;

// Sign Extension Instructions
pub const HANDLER_IDX_I32_EXTEND8_S: usize = 0xC0;
pub const HANDLER_IDX_I32_EXTEND16_S: usize = 0xC1;
pub const HANDLER_IDX_I64_EXTEND8_S: usize = 0xC2;
pub const HANDLER_IDX_I64_EXTEND16_S: usize = 0xC3;
pub const HANDLER_IDX_I64_EXTEND32_S: usize = 0xC4;

// Bulk Memory Instructions
pub const HANDLER_IDX_MEMORY_COPY: usize = 0xC5;
pub const HANDLER_IDX_MEMORY_INIT: usize = 0xC6;
pub const HANDLER_IDX_MEMORY_FILL: usize = 0xC7;

// Saturating Truncation Instructions
pub const HANDLER_IDX_I32_TRUNC_SAT_F32_S: usize = 0xC8;
pub const HANDLER_IDX_I32_TRUNC_SAT_F32_U: usize = 0xC9;
pub const HANDLER_IDX_I32_TRUNC_SAT_F64_S: usize = 0xCA;
pub const HANDLER_IDX_I32_TRUNC_SAT_F64_U: usize = 0xCB;
pub const HANDLER_IDX_I64_TRUNC_SAT_F32_S: usize = 0xCC;
pub const HANDLER_IDX_I64_TRUNC_SAT_F32_U: usize = 0xCD;
pub const HANDLER_IDX_I64_TRUNC_SAT_F64_S: usize = 0xCE;
pub const HANDLER_IDX_I64_TRUNC_SAT_F64_U: usize = 0xCF;

pub const HANDLER_IDX_DATA_DROP: usize = 0xE8;

// Type-specialized select handler constants
pub const HANDLER_IDX_SELECT_I32: usize = 0xF0;
pub const HANDLER_IDX_SELECT_I64: usize = 0xF1;
pub const HANDLER_IDX_SELECT_F32: usize = 0xF2;
pub const HANDLER_IDX_SELECT_F64: usize = 0xF3;

// Type-specialized global.get handler constants
pub const HANDLER_IDX_GLOBAL_GET_I32: usize = 0xF4;
pub const HANDLER_IDX_GLOBAL_GET_I64: usize = 0xF5;
pub const HANDLER_IDX_GLOBAL_GET_F32: usize = 0xF6;
pub const HANDLER_IDX_GLOBAL_GET_F64: usize = 0xF7;

// Type-specialized global.set handler constants
pub const HANDLER_IDX_GLOBAL_SET_I32: usize = 0xF8;
pub const HANDLER_IDX_GLOBAL_SET_I64: usize = 0xF9;
pub const HANDLER_IDX_GLOBAL_SET_F32: usize = 0xFA;
pub const HANDLER_IDX_GLOBAL_SET_F64: usize = 0xFB;

// Table / ref handler constants
pub const HANDLER_IDX_REF_NULL: usize = 0xFC;
pub const HANDLER_IDX_REF_IS_NULL: usize = 0xFD;
pub const HANDLER_IDX_TABLE_GET: usize = 0xFE;
pub const HANDLER_IDX_TABLE_SET: usize = 0xFF;
pub const HANDLER_IDX_TABLE_FILL: usize = 0x100;

// Ref local.get / local.set handler constants
pub const HANDLER_IDX_REF_LOCAL_GET: usize = 0x101;
pub const HANDLER_IDX_REF_LOCAL_SET: usize = 0x102;

// WASI call handler constant
pub const HANDLER_IDX_CALL_WASI: usize = 0x103;
/// Function-level `end`: writes the return registers and halts the frame.
pub const HANDLER_IDX_END_FUNC: usize = 0x104;

// Threads proposal — atomics
pub const HANDLER_IDX_MEMORY_ATOMIC_NOTIFY: usize = 0x105;
pub const HANDLER_IDX_MEMORY_ATOMIC_WAIT32: usize = 0x106;
pub const HANDLER_IDX_MEMORY_ATOMIC_WAIT64: usize = 0x107;
pub const HANDLER_IDX_ATOMIC_FENCE: usize = 0x108;
pub const HANDLER_IDX_I32_ATOMIC_LOAD: usize = 0x109;
pub const HANDLER_IDX_I64_ATOMIC_LOAD: usize = 0x10A;
pub const HANDLER_IDX_I32_ATOMIC_LOAD8_U: usize = 0x10B;
pub const HANDLER_IDX_I32_ATOMIC_LOAD16_U: usize = 0x10C;
pub const HANDLER_IDX_I64_ATOMIC_LOAD8_U: usize = 0x10D;
pub const HANDLER_IDX_I64_ATOMIC_LOAD16_U: usize = 0x10E;
pub const HANDLER_IDX_I64_ATOMIC_LOAD32_U: usize = 0x10F;
pub const HANDLER_IDX_I32_ATOMIC_STORE: usize = 0x110;
pub const HANDLER_IDX_I64_ATOMIC_STORE: usize = 0x111;
pub const HANDLER_IDX_I32_ATOMIC_STORE8: usize = 0x112;
pub const HANDLER_IDX_I32_ATOMIC_STORE16: usize = 0x113;
pub const HANDLER_IDX_I64_ATOMIC_STORE8: usize = 0x114;
pub const HANDLER_IDX_I64_ATOMIC_STORE16: usize = 0x115;
pub const HANDLER_IDX_I64_ATOMIC_STORE32: usize = 0x116;
// Threads proposal — read-modify-write
pub const HANDLER_IDX_RMW_I32_ADD: usize = 0x117;
pub const HANDLER_IDX_RMW_I32_8_ADD: usize = 0x118;
pub const HANDLER_IDX_RMW_I32_16_ADD: usize = 0x119;
pub const HANDLER_IDX_RMW_I64_ADD: usize = 0x11A;
pub const HANDLER_IDX_RMW_I64_8_ADD: usize = 0x11B;
pub const HANDLER_IDX_RMW_I64_16_ADD: usize = 0x11C;
pub const HANDLER_IDX_RMW_I64_32_ADD: usize = 0x11D;
pub const HANDLER_IDX_RMW_I32_SUB: usize = 0x11E;
pub const HANDLER_IDX_RMW_I32_8_SUB: usize = 0x11F;
pub const HANDLER_IDX_RMW_I32_16_SUB: usize = 0x120;
pub const HANDLER_IDX_RMW_I64_SUB: usize = 0x121;
pub const HANDLER_IDX_RMW_I64_8_SUB: usize = 0x122;
pub const HANDLER_IDX_RMW_I64_16_SUB: usize = 0x123;
pub const HANDLER_IDX_RMW_I64_32_SUB: usize = 0x124;
pub const HANDLER_IDX_RMW_I32_AND: usize = 0x125;
pub const HANDLER_IDX_RMW_I32_8_AND: usize = 0x126;
pub const HANDLER_IDX_RMW_I32_16_AND: usize = 0x127;
pub const HANDLER_IDX_RMW_I64_AND: usize = 0x128;
pub const HANDLER_IDX_RMW_I64_8_AND: usize = 0x129;
pub const HANDLER_IDX_RMW_I64_16_AND: usize = 0x12A;
pub const HANDLER_IDX_RMW_I64_32_AND: usize = 0x12B;
pub const HANDLER_IDX_RMW_I32_OR: usize = 0x12C;
pub const HANDLER_IDX_RMW_I32_8_OR: usize = 0x12D;
pub const HANDLER_IDX_RMW_I32_16_OR: usize = 0x12E;
pub const HANDLER_IDX_RMW_I64_OR: usize = 0x12F;
pub const HANDLER_IDX_RMW_I64_8_OR: usize = 0x130;
pub const HANDLER_IDX_RMW_I64_16_OR: usize = 0x131;
pub const HANDLER_IDX_RMW_I64_32_OR: usize = 0x132;
pub const HANDLER_IDX_RMW_I32_XOR: usize = 0x133;
pub const HANDLER_IDX_RMW_I32_8_XOR: usize = 0x134;
pub const HANDLER_IDX_RMW_I32_16_XOR: usize = 0x135;
pub const HANDLER_IDX_RMW_I64_XOR: usize = 0x136;
pub const HANDLER_IDX_RMW_I64_8_XOR: usize = 0x137;
pub const HANDLER_IDX_RMW_I64_16_XOR: usize = 0x138;
pub const HANDLER_IDX_RMW_I64_32_XOR: usize = 0x139;
pub const HANDLER_IDX_RMW_I32_XCHG: usize = 0x13A;
pub const HANDLER_IDX_RMW_I32_8_XCHG: usize = 0x13B;
pub const HANDLER_IDX_RMW_I32_16_XCHG: usize = 0x13C;
pub const HANDLER_IDX_RMW_I64_XCHG: usize = 0x13D;
pub const HANDLER_IDX_RMW_I64_8_XCHG: usize = 0x13E;
pub const HANDLER_IDX_RMW_I64_16_XCHG: usize = 0x13F;
pub const HANDLER_IDX_RMW_I64_32_XCHG: usize = 0x140;
pub const HANDLER_IDX_CMPXCHG_I32: usize = 0x141;
pub const HANDLER_IDX_CMPXCHG_I32_8: usize = 0x142;
pub const HANDLER_IDX_CMPXCHG_I32_16: usize = 0x143;
pub const HANDLER_IDX_CMPXCHG_I64: usize = 0x144;
pub const HANDLER_IDX_CMPXCHG_I64_8: usize = 0x145;
pub const HANDLER_IDX_CMPXCHG_I64_16: usize = 0x146;
pub const HANDLER_IDX_CMPXCHG_I64_32: usize = 0x147;

/// `ref.func`; its `TableRefReg` carries the function index in `table_idx`.
pub const HANDLER_IDX_REF_FUNC: usize = 0x148;

// ============================================================================
// advance! macro — the difference between tco and non-tco mode
// ============================================================================

#[cfg(feature = "tco")]
macro_rules! advance {
    ($state:expr) => {{
        // Single tail-call site. The next handler is selected by `next_handler`,
        // which either returns the dispatched handler at `pc` or the checkpoint-trap sentinel.
        // Keeping h(state) as the only return path preserves LLVM's `return_call_indirect` emission.
        let h = unsafe { crate::execution::handlers::next_handler($state) };
        h($state)
    }};
}

#[cfg(not(feature = "tco"))]
macro_rules! advance {
    ($state:expr) => {{
        let _ = $state;
        Outcome::Continue
    }};
}

// ============================================================================
// Sentinel handlers — chain terminators
// ============================================================================

#[inline(never)]
pub fn trap(_state: &mut VmState) -> Outcome {
    Outcome::Trap
}

#[inline(never)]
pub fn unaligned_trap(state: &mut VmState) -> Outcome {
    state.trap = Some(RuntimeError::UnalignedAtomicAccess);
    Outcome::Trap
}

/// Sentinel handler reporting a checkpoint request.
/// Reached by handler-array patching, by `next_handler` under `tco`, and by an interrupted atomic wait.
#[inline(never)]
pub fn checkpoint_trap(state: &mut VmState) -> Outcome {
    state.trap = Some(crate::error::RuntimeError::CheckpointRequested);
    Outcome::Trap
}

/// Picks the next handler to dispatch. Returns the checkpoint-trap sentinel when `poll_checkpoint` signals a request, otherwise the indexed handler at `state.pc`.
/// The returned function pointer is then tail-called from the `advance!` macro, so this helper itself must not break tail-call optimization at its call site.
#[cfg(feature = "tco")]
#[inline(always)]
pub unsafe fn next_handler(state: &mut VmState) -> Handler {
    crate::execution::dispatch::yield_at_interval();
    if crate::execution::migration::poll_checkpoint(state) {
        checkpoint_trap
    } else {
        *state.handlers.add(state.pc)
    }
}

#[inline(never)]
pub fn halt(_state: &mut VmState) -> Outcome {
    Outcome::Halt
}

/// Default handler for unknown handler_index — returns Trap with InvalidHandlerIndex.
pub fn invalid(state: &mut VmState) -> Outcome {
    state.trap = Some(RuntimeError::InvalidHandlerIndex);
    trap(state)
}

/// Copies the named fields out of the current instruction, which the parser guarantees is a `$variant`.
macro_rules! fields {
    ($state:expr, $variant:ident { $($field:ident),+ }) => {
        match $state.current_instr() {
            ProcessedInstr::$variant { $($field,)+ .. } => ($(*$field,)+),
            _ => unsafe { std::hint::unreachable_unchecked() },
        }
    };
}

macro_rules! binop {
    ($name:ident, $variant:ident, $read:ident, $write:ident, $op:expr) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (dst, src1, src2) = fields!(state, $variant { dst, src1, src2 });
            // SAFETY: the parser sets `src2` on every binary operation.
            let src2 = unsafe { src2.unwrap_unchecked() };
            let a = operand::$read(state, &src1);
            let b = operand::$read(state, &src2);
            operand::$write(state, &dst, $op(a, b));
            state.pc += 1;
            advance!(state)
        }
    };
}

macro_rules! unop {
    ($name:ident, $variant:ident, $read:ident, $write:ident, $op:expr) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (dst, src1) = fields!(state, $variant { dst, src1 });
            let a = operand::$read(state, &src1);
            operand::$write(state, &dst, $op(a));
            state.pc += 1;
            advance!(state)
        }
    };
}

macro_rules! i32_binop {
    ($name:ident, $op:expr) => {
        binop!($name, I32Reg, read_i32, write_i32, $op);
    };
}
macro_rules! i32_unop {
    ($name:ident, $op:expr) => {
        unop!($name, I32Reg, read_i32, write_i32, $op);
    };
}
macro_rules! i64_binop {
    ($name:ident, $op:expr) => {
        binop!($name, I64Reg, read_i64, write_i64, $op);
    };
}
/// i64 comparison: i64 inputs, i32 result.
macro_rules! i64_cmp {
    ($name:ident, $op:expr) => {
        binop!($name, I64Reg, read_i64, write_i64dst_i32, $op);
    };
}
macro_rules! i64_unop {
    ($name:ident, $op:expr) => {
        unop!($name, I64Reg, read_i64, write_i64, $op);
    };
}
macro_rules! f32_binop {
    ($name:ident, $op:expr) => {
        binop!($name, F32Reg, read_f32, write_f32, $op);
    };
}
macro_rules! f32_cmp {
    ($name:ident, $op:expr) => {
        binop!($name, F32Reg, read_f32, write_f32dst_i32, $op);
    };
}
macro_rules! f32_unop {
    ($name:ident, $op:expr) => {
        unop!($name, F32Reg, read_f32, write_f32, $op);
    };
}
macro_rules! f64_binop {
    ($name:ident, $op:expr) => {
        binop!($name, F64Reg, read_f64, write_f64, $op);
    };
}
macro_rules! f64_cmp {
    ($name:ident, $op:expr) => {
        binop!($name, F64Reg, read_f64, write_f64dst_i32, $op);
    };
}
macro_rules! f64_unop {
    ($name:ident, $op:expr) => {
        unop!($name, F64Reg, read_f64, write_f64, $op);
    };
}

i32_unop!(i32_local_get, |a: i32| a);
i32_unop!(i32_local_set, |a: i32| a);
i32_unop!(i32_const, |a: i32| a);
i64_unop!(i64_local_get, |a: i64| a);
i64_unop!(i64_local_set, |a: i64| a);
i64_unop!(i64_const, |a: i64| a);
f32_unop!(f32_local_get, |a: f32| a);
f32_unop!(f32_local_set, |a: f32| a);
f32_unop!(f32_const, |a: f32| a);
f64_unop!(f64_local_get, |a: f64| a);
f64_unop!(f64_local_set, |a: f64| a);
f64_unop!(f64_const, |a: f64| a);

// i32
i32_binop!(i32_add, |a: i32, b: i32| a.wrapping_add(b));
i32_binop!(i32_sub, |a: i32, b: i32| a.wrapping_sub(b));
i32_binop!(i32_mul, |a: i32, b: i32| a.wrapping_mul(b));
i32_binop!(i32_and, |a: i32, b: i32| a & b);
i32_binop!(i32_or, |a: i32, b: i32| a | b);
i32_binop!(i32_xor, |a: i32, b: i32| a ^ b);
i32_binop!(i32_shl, |a: i32, b: i32| a.wrapping_shl(b as u32));
i32_binop!(i32_shr_s, |a: i32, b: i32| a.wrapping_shr(b as u32));
i32_binop!(
    i32_shr_u,
    |a: i32, b: i32| ((a as u32).wrapping_shr(b as u32)) as i32
);
i32_binop!(i32_rotl, |a: i32, b: i32| a.rotate_left(b as u32));
i32_binop!(i32_rotr, |a: i32, b: i32| a.rotate_right(b as u32));
i32_binop!(i32_div_s, |a: i32, b: i32| a / b);
i32_binop!(i32_div_u, |a: i32, b: i32| ((a as u32) / (b as u32)) as i32);
i32_binop!(i32_rem_s, |a: i32, b: i32| a.wrapping_rem(b));
i32_binop!(i32_rem_u, |a: i32, b: i32| ((a as u32) % (b as u32)) as i32);
i32_binop!(i32_eq, |a: i32, b: i32| (a == b) as i32);
i32_binop!(i32_ne, |a: i32, b: i32| (a != b) as i32);
i32_binop!(i32_lt_s, |a: i32, b: i32| (a < b) as i32);
i32_binop!(i32_lt_u, |a: i32, b: i32| ((a as u32) < (b as u32)) as i32);
i32_binop!(i32_le_s, |a: i32, b: i32| (a <= b) as i32);
i32_binop!(i32_le_u, |a: i32, b: i32| ((a as u32) <= (b as u32)) as i32);
i32_binop!(i32_gt_s, |a: i32, b: i32| (a > b) as i32);
i32_binop!(i32_gt_u, |a: i32, b: i32| ((a as u32) > (b as u32)) as i32);
i32_binop!(i32_ge_s, |a: i32, b: i32| (a >= b) as i32);
i32_binop!(i32_ge_u, |a: i32, b: i32| ((a as u32) >= (b as u32)) as i32);
i32_unop!(i32_clz, |a: i32| a.leading_zeros() as i32);
i32_unop!(i32_ctz, |a: i32| a.trailing_zeros() as i32);
i32_unop!(i32_popcnt, |a: i32| a.count_ones() as i32);
i32_unop!(i32_eqz, |a: i32| (a == 0) as i32);
i32_unop!(i32_extend8_s, |a: i32| (a as i8) as i32);
i32_unop!(i32_extend16_s, |a: i32| (a as i16) as i32);

// i64
i64_binop!(i64_add, |a: i64, b: i64| a.wrapping_add(b));
i64_binop!(i64_sub, |a: i64, b: i64| a.wrapping_sub(b));
i64_binop!(i64_mul, |a: i64, b: i64| a.wrapping_mul(b));
i64_binop!(i64_and, |a: i64, b: i64| a & b);
i64_binop!(i64_or, |a: i64, b: i64| a | b);
i64_binop!(i64_xor, |a: i64, b: i64| a ^ b);
i64_binop!(i64_shl, |a: i64, b: i64| a.wrapping_shl(b as u32));
i64_binop!(i64_shr_s, |a: i64, b: i64| a.wrapping_shr(b as u32));
i64_binop!(
    i64_shr_u,
    |a: i64, b: i64| ((a as u64).wrapping_shr(b as u32)) as i64
);
i64_binop!(i64_rotl, |a: i64, b: i64| a.rotate_left(b as u32));
i64_binop!(i64_rotr, |a: i64, b: i64| a.rotate_right(b as u32));
i64_binop!(i64_div_s, |a: i64, b: i64| a / b);
i64_binop!(i64_div_u, |a: i64, b: i64| ((a as u64) / (b as u64)) as i64);
i64_binop!(i64_rem_s, |a: i64, b: i64| a.wrapping_rem(b));
i64_binop!(i64_rem_u, |a: i64, b: i64| ((a as u64) % (b as u64)) as i64);
i64_cmp!(i64_eq, |a: i64, b: i64| (a == b) as i32);
i64_cmp!(i64_ne, |a: i64, b: i64| (a != b) as i32);
i64_cmp!(i64_lt_s, |a: i64, b: i64| (a < b) as i32);
i64_cmp!(i64_lt_u, |a: i64, b: i64| ((a as u64) < (b as u64)) as i32);
i64_cmp!(i64_le_s, |a: i64, b: i64| (a <= b) as i32);
i64_cmp!(i64_le_u, |a: i64, b: i64| ((a as u64) <= (b as u64)) as i32);
i64_cmp!(i64_gt_s, |a: i64, b: i64| (a > b) as i32);
i64_cmp!(i64_gt_u, |a: i64, b: i64| ((a as u64) > (b as u64)) as i32);
i64_cmp!(i64_ge_s, |a: i64, b: i64| (a >= b) as i32);
i64_cmp!(i64_ge_u, |a: i64, b: i64| ((a as u64) >= (b as u64)) as i32);
i64_unop!(i64_clz, |a: i64| a.leading_zeros() as i64);
i64_unop!(i64_ctz, |a: i64| a.trailing_zeros() as i64);
i64_unop!(i64_popcnt, |a: i64| a.count_ones() as i64);
i64_unop!(i64_extend8_s, |a: i64| (a as i8) as i64);
i64_unop!(i64_extend16_s, |a: i64| (a as i16) as i64);
i64_unop!(i64_extend32_s, |a: i64| (a as i32) as i64);
unop!(
    i64_eqz,
    I64Reg,
    read_i64,
    write_i64dst_i32,
    |a: i64| (a == 0) as i32
);

// f32
f32_binop!(f32_add, |a: f32, b: f32| a + b);
f32_binop!(f32_sub, |a: f32, b: f32| a - b);
f32_binop!(f32_mul, |a: f32, b: f32| a * b);
f32_binop!(f32_div, |a: f32, b: f32| a / b);
// Wasm-spec min/max: NaN propagates, and -0 orders below +0.
f32_binop!(f32_min, |a: f32, b: f32| {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else {
        a.min(b)
    }
});
f32_binop!(f32_max, |a: f32, b: f32| {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else {
        a.max(b)
    }
});
f32_binop!(f32_copysign, |a: f32, b: f32| a.copysign(b));
f32_unop!(f32_abs, |a: f32| a.abs());
f32_unop!(f32_neg, |a: f32| -a);
f32_unop!(f32_ceil, |a: f32| a.ceil());
f32_unop!(f32_floor, |a: f32| a.floor());
f32_unop!(f32_trunc, |a: f32| a.trunc());
f32_unop!(f32_nearest, |a: f32| a.round_ties_even());
f32_unop!(f32_sqrt, |a: f32| a.sqrt());
f32_cmp!(f32_eq, |a: f32, b: f32| (a == b) as i32);
f32_cmp!(f32_ne, |a: f32, b: f32| (a != b) as i32);
f32_cmp!(f32_lt, |a: f32, b: f32| (a < b) as i32);
f32_cmp!(f32_gt, |a: f32, b: f32| (a > b) as i32);
f32_cmp!(f32_le, |a: f32, b: f32| (a <= b) as i32);
f32_cmp!(f32_ge, |a: f32, b: f32| (a >= b) as i32);

// f64
f64_binop!(f64_add, |a: f64, b: f64| a + b);
f64_binop!(f64_sub, |a: f64, b: f64| a - b);
f64_binop!(f64_mul, |a: f64, b: f64| a * b);
f64_binop!(f64_div, |a: f64, b: f64| a / b);
f64_binop!(f64_min, |a: f64, b: f64| {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else {
        a.min(b)
    }
});
f64_binop!(f64_max, |a: f64, b: f64| {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else {
        a.max(b)
    }
});
f64_binop!(f64_copysign, |a: f64, b: f64| a.copysign(b));
f64_unop!(f64_abs, |a: f64| a.abs());
f64_unop!(f64_neg, |a: f64| -a);
f64_unop!(f64_ceil, |a: f64| a.ceil());
f64_unop!(f64_floor, |a: f64| a.floor());
f64_unop!(f64_trunc, |a: f64| a.trunc());
f64_unop!(f64_nearest, |a: f64| a.round_ties_even());
f64_unop!(f64_sqrt, |a: f64| a.sqrt());
f64_cmp!(f64_eq, |a: f64, b: f64| (a == b) as i32);
f64_cmp!(f64_ne, |a: f64, b: f64| (a != b) as i32);
f64_cmp!(f64_lt, |a: f64, b: f64| (a < b) as i32);
f64_cmp!(f64_gt, |a: f64, b: f64| (a > b) as i32);
f64_cmp!(f64_le, |a: f64, b: f64| (a <= b) as i32);
f64_cmp!(f64_ge, |a: f64, b: f64| (a >= b) as i32);

// ============================================================================
// Conversion handlers
// ============================================================================

/// Non-trapping conversion (extend, reinterpret, saturating trunc, int<->float).
macro_rules! conv {
    ($name:ident, $read:ident, $write:ident, $body:expr) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (src, dst) = fields!(state, ConversionReg { src, dst });
            let v = operand::$read(state, &src);
            operand::$write(state, &dst, $body(v));
            state.pc += 1;
            advance!(state)
        }
    };
}

// i32 ↔ i64
conv!(
    conv_i64_extend_i32_s,
    read_reg_i32,
    write_dst_i64,
    |v: i32| v as i64
);
conv!(
    conv_i64_extend_i32_u,
    read_reg_i32,
    write_dst_i64,
    |v: i32| (v as u32) as i64
);
conv!(conv_i32_wrap_i64, read_reg_i64, write_dst_i32, |v: i64| v
    as i32);

// Saturating float→int (no traps)
conv!(
    conv_i32_trunc_sat_f32_s,
    read_reg_f32,
    write_dst_i32,
    |v: f32| {
        if v.is_nan() {
            0
        } else if v <= (i32::MIN as f32) {
            i32::MIN
        } else if v >= (i32::MAX as f32) {
            i32::MAX
        } else {
            v.trunc() as i32
        }
    }
);
conv!(
    conv_i32_trunc_sat_f32_u,
    read_reg_f32,
    write_dst_i32,
    |v: f32| {
        if v.is_nan() || v <= 0.0 {
            0i32
        } else if v >= (u32::MAX as f32) {
            u32::MAX as i32
        } else {
            (v.trunc() as u32) as i32
        }
    }
);
conv!(
    conv_i32_trunc_sat_f64_s,
    read_reg_f64,
    write_dst_i32,
    |v: f64| {
        if v.is_nan() {
            0
        } else if v <= (i32::MIN as f64) {
            i32::MIN
        } else if v >= (i32::MAX as f64) {
            i32::MAX
        } else {
            v.trunc() as i32
        }
    }
);
conv!(
    conv_i32_trunc_sat_f64_u,
    read_reg_f64,
    write_dst_i32,
    |v: f64| {
        if v.is_nan() || v <= 0.0 {
            0i32
        } else if v >= (u32::MAX as f64) {
            u32::MAX as i32
        } else {
            (v.trunc() as u32) as i32
        }
    }
);
conv!(
    conv_i64_trunc_sat_f32_s,
    read_reg_f32,
    write_dst_i64,
    |v: f32| {
        if v.is_nan() {
            0
        } else if v <= (i64::MIN as f32) {
            i64::MIN
        } else if v >= (i64::MAX as f32) {
            i64::MAX
        } else {
            v.trunc() as i64
        }
    }
);
conv!(
    conv_i64_trunc_sat_f32_u,
    read_reg_f32,
    write_dst_i64,
    |v: f32| {
        if v.is_nan() || v <= 0.0 {
            0i64
        } else if v >= (u64::MAX as f32) {
            u64::MAX as i64
        } else {
            (v.trunc() as u64) as i64
        }
    }
);
conv!(
    conv_i64_trunc_sat_f64_s,
    read_reg_f64,
    write_dst_i64,
    |v: f64| {
        if v.is_nan() {
            0
        } else if v <= (i64::MIN as f64) {
            i64::MIN
        } else if v >= (i64::MAX as f64) {
            i64::MAX
        } else {
            v.trunc() as i64
        }
    }
);
conv!(
    conv_i64_trunc_sat_f64_u,
    read_reg_f64,
    write_dst_i64,
    |v: f64| {
        if v.is_nan() || v <= 0.0 {
            0i64
        } else if v >= (u64::MAX as f64) {
            u64::MAX as i64
        } else {
            (v.trunc() as u64) as i64
        }
    }
);

// Int → float
conv!(
    conv_f32_convert_i32_s,
    read_reg_i32,
    write_dst_f32,
    |v: i32| v as f32
);
conv!(
    conv_f32_convert_i32_u,
    read_reg_i32,
    write_dst_f32,
    |v: i32| (v as u32) as f32
);
conv!(
    conv_f32_convert_i64_s,
    read_reg_i64,
    write_dst_f32,
    |v: i64| v as f32
);
conv!(
    conv_f32_convert_i64_u,
    read_reg_i64,
    write_dst_f32,
    |v: i64| (v as u64) as f32
);
conv!(
    conv_f64_convert_i32_s,
    read_reg_i32,
    write_dst_f64,
    |v: i32| v as f64
);
conv!(
    conv_f64_convert_i32_u,
    read_reg_i32,
    write_dst_f64,
    |v: i32| (v as u32) as f64
);
conv!(
    conv_f64_convert_i64_s,
    read_reg_i64,
    write_dst_f64,
    |v: i64| v as f64
);
conv!(
    conv_f64_convert_i64_u,
    read_reg_i64,
    write_dst_f64,
    |v: i64| (v as u64) as f64
);

// Float ↔ float
conv!(
    conv_f32_demote_f64,
    read_reg_f64,
    write_dst_f32,
    |v: f64| v as f32
);
conv!(
    conv_f64_promote_f32,
    read_reg_f32,
    write_dst_f64,
    |v: f32| v as f64
);

// Reinterpret (bitwise)
conv!(
    conv_i32_reinterpret_f32,
    read_reg_f32,
    write_dst_i32,
    |v: f32| v.to_bits() as i32
);
conv!(
    conv_f32_reinterpret_i32,
    read_reg_i32,
    write_dst_f32,
    |v: i32| f32::from_bits(v as u32)
);
conv!(
    conv_i64_reinterpret_f64,
    read_reg_f64,
    write_dst_i64,
    |v: f64| v.to_bits() as i64
);
conv!(
    conv_f64_reinterpret_i64,
    read_reg_i64,
    write_dst_f64,
    |v: i64| f64::from_bits(v as u64)
);

/// Trapping float→int: NaN and, per `$overflow` of the truncated value, out-of-range inputs trap instead of wrapping.
macro_rules! conv_trap {
    ($name:ident, $read:ident, $write:ident, $overflow:expr, $cast:expr) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (src, dst) = fields!(state, ConversionReg { src, dst });
            let v = operand::$read(state, &src);
            if v.is_nan() {
                state.trap = Some(RuntimeError::InvalidConversionToInt);
                return trap(state);
            }
            let t = v.trunc();
            if $overflow(t) {
                state.trap = Some(RuntimeError::IntegerOverflow);
                return trap(state);
            }
            operand::$write(state, &dst, $cast(t));
            state.pc += 1;
            advance!(state)
        }
    };
}

conv_trap!(
    conv_i32_trunc_f32_s,
    read_reg_f32,
    write_dst_i32,
    |t: f32| t < i32::MIN as f32 || t > i32::MAX as f32,
    |t: f32| t as i32
);
conv_trap!(
    conv_i32_trunc_f32_u,
    read_reg_f32,
    write_dst_i32,
    |t: f32| t < 0.0 || t > u32::MAX as f32,
    |t: f32| (t as u32) as i32
);
conv_trap!(
    conv_i32_trunc_f64_s,
    read_reg_f64,
    write_dst_i32,
    |t: f64| t < i32::MIN as f64 || t > i32::MAX as f64,
    |t: f64| t as i32
);
conv_trap!(
    conv_i32_trunc_f64_u,
    read_reg_f64,
    write_dst_i32,
    |t: f64| t < 0.0 || t > u32::MAX as f64,
    |t: f64| (t as u32) as i32
);
conv_trap!(
    conv_i64_trunc_f32_s,
    read_reg_f32,
    write_dst_i64,
    |t: f32| t < i64::MIN as f32 || t >= i64::MAX as f32,
    |t: f32| t as i64
);
conv_trap!(
    conv_i64_trunc_f32_u,
    read_reg_f32,
    write_dst_i64,
    |t: f32| t < 0.0 || t >= u64::MAX as f32,
    |t: f32| (t as u64) as i64
);
conv_trap!(
    conv_i64_trunc_f64_s,
    read_reg_f64,
    write_dst_i64,
    |t: f64| t < i64::MIN as f64 || t >= i64::MAX as f64,
    |t: f64| t as i64
);
conv_trap!(
    conv_i64_trunc_f64_u,
    read_reg_f64,
    write_dst_i64,
    |t: f64| t < 0.0 || t >= u64::MAX as f64,
    |t: f64| (t as u64) as i64
);

// ============================================================================
// Memory load / store handlers
// ============================================================================

/// N-byte read from `mem_ptr + addr + offset`, converted, written to `dst`.
macro_rules! mem_load {
    ($name:ident, $ty:ty, $cast_to:ty, $write:ident, $convert:expr) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (addr, dst, offset) = fields!(state, MemoryLoadReg { addr, dst, offset });
            let p = operand::read_i32(state, &addr);
            let v: $ty = unsafe {
                let raw_ptr = state.mem_ptr.add((p as usize) + (offset as usize)) as *const $ty;
                std::ptr::read_unaligned(raw_ptr)
            };
            let result: $cast_to = $convert(v);
            operand::$write(state, &dst, result);
            state.pc += 1;
            advance!(state)
        }
    };
}

mem_load!(mem_load_i32, i32, i32, write_dst_i32, |v: i32| v);
mem_load!(mem_load_i64, i64, i64, write_dst_i64, |v: i64| v);
mem_load!(mem_load_f32, f32, f32, write_dst_f32, |v: f32| v);
mem_load!(mem_load_f64, f64, f64, write_dst_f64, |v: f64| v);
mem_load!(mem_load_i32_8s, i8, i32, write_dst_i32, |v: i8| v as i32);
mem_load!(mem_load_i32_8u, u8, i32, write_dst_i32, |v: u8| v as i32);
mem_load!(mem_load_i32_16s, i16, i32, write_dst_i32, |v: i16| v as i32);
mem_load!(mem_load_i32_16u, u16, i32, write_dst_i32, |v: u16| v as i32);
mem_load!(mem_load_i64_8s, i8, i64, write_dst_i64, |v: i8| v as i64);
mem_load!(mem_load_i64_8u, u8, i64, write_dst_i64, |v: u8| v as i64);
mem_load!(mem_load_i64_16s, i16, i64, write_dst_i64, |v: i16| v as i64);
mem_load!(mem_load_i64_16u, u16, i64, write_dst_i64, |v: u16| v as i64);
mem_load!(mem_load_i64_32s, i32, i64, write_dst_i64, |v: i32| v as i64);
mem_load!(mem_load_i64_32u, u32, i64, write_dst_i64, |v: u32| v as i64);

macro_rules! mem_store {
    ($name:ident, $read:ident, $store_ty:ty, $cast:expr) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (addr, value, offset) = fields!(
                state,
                MemoryStoreReg {
                    addr,
                    value,
                    offset
                }
            );
            let p = operand::read_i32(state, &addr);
            let v = operand::$read(state, &value);
            unsafe {
                let raw_ptr = state.mem_ptr.add((p as usize) + (offset as usize)) as *mut $store_ty;
                std::ptr::write_unaligned(raw_ptr, $cast(v));
            }
            state.pc += 1;
            advance!(state)
        }
    };
}

mem_store!(mem_store_i32, read_reg_i32, i32, |v: i32| v);
mem_store!(mem_store_i64, read_reg_i64, i64, |v: i64| v);
mem_store!(mem_store_f32, read_reg_f32, f32, |v: f32| v);
mem_store!(mem_store_f64, read_reg_f64, f64, |v: f64| v);
mem_store!(mem_store_i32_8, read_reg_i32, u8, |v: i32| v as u8);
mem_store!(mem_store_i32_16, read_reg_i32, u16, |v: i32| v as u16);
mem_store!(mem_store_i64_8, read_reg_i64, u8, |v: i64| v as u8);
mem_store!(mem_store_i64_16, read_reg_i64, u16, |v: i64| v as u16);
mem_store!(mem_store_i64_32, read_reg_i64, u32, |v: i64| v as u32);

// ============================================================================
// Atomic handlers (threads proposal)
//
// Every access is sequentially consistent and must be naturally aligned.
// The alignment check is not optional the way the bounds checks are:
// the spec traps on a misaligned access, and Rust's atomic types make it UB.
// ============================================================================

#[cfg(feature = "tco")]
macro_rules! advance_or_trap {
    ($state:expr, $trapped:expr, $sentinel:expr) => {{
        let h: Handler = if $trapped {
            $sentinel
        } else {
            unsafe { crate::execution::handlers::next_handler($state) }
        };
        h($state)
    }};
}

#[cfg(not(feature = "tco"))]
macro_rules! advance_or_trap {
    ($state:expr, $trapped:expr, $sentinel:expr) => {{
        if $trapped {
            $sentinel($state)
        } else {
            Outcome::Continue
        }
    }};
}

macro_rules! atomic_load {
    ($name:ident, $atomic:ty, $write:ident, $to:ty) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (addr, dst, offset) = fields!(state, MemoryLoadReg { addr, dst, offset });
            let pos = (operand::read_i32(state, &addr) as usize) + (offset as usize);
            let misaligned = pos % std::mem::align_of::<$atomic>() != 0;
            if !misaligned {
                let v = unsafe {
                    (*(state.mem_ptr.add(pos) as *const $atomic)).load(atomic::Ordering::SeqCst)
                };
                operand::$write(state, &dst, v as $to);
                state.pc += 1;
            }
            advance_or_trap!(state, misaligned, unaligned_trap)
        }
    };
}

atomic_load!(atomic_load_i32, AtomicU32, write_dst_i32, i32);
atomic_load!(atomic_load_i64, AtomicU64, write_dst_i64, i64);
atomic_load!(atomic_load_i32_8u, AtomicU8, write_dst_i32, i32);
atomic_load!(atomic_load_i32_16u, AtomicU16, write_dst_i32, i32);
atomic_load!(atomic_load_i64_8u, AtomicU8, write_dst_i64, i64);
atomic_load!(atomic_load_i64_16u, AtomicU16, write_dst_i64, i64);
atomic_load!(atomic_load_i64_32u, AtomicU32, write_dst_i64, i64);

macro_rules! atomic_store {
    ($name:ident, $atomic:ty, $read:ident, $to:ty) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (addr, value, offset) = fields!(
                state,
                MemoryStoreReg {
                    addr,
                    value,
                    offset
                }
            );
            let pos = (operand::read_i32(state, &addr) as usize) + (offset as usize);
            let misaligned = pos % std::mem::align_of::<$atomic>() != 0;
            if !misaligned {
                let v = operand::$read(state, &value);
                unsafe {
                    (*(state.mem_ptr.add(pos) as *const $atomic))
                        .store(v as $to, atomic::Ordering::SeqCst)
                };
                state.pc += 1;
            }
            advance_or_trap!(state, misaligned, unaligned_trap)
        }
    };
}

atomic_store!(atomic_store_i32, AtomicU32, read_reg_i32, u32);
atomic_store!(atomic_store_i64, AtomicU64, read_reg_i64, u64);
atomic_store!(atomic_store_i32_8, AtomicU8, read_reg_i32, u8);
atomic_store!(atomic_store_i32_16, AtomicU16, read_reg_i32, u16);
atomic_store!(atomic_store_i64_8, AtomicU8, read_reg_i64, u8);
atomic_store!(atomic_store_i64_16, AtomicU16, read_reg_i64, u16);
atomic_store!(atomic_store_i64_32, AtomicU32, read_reg_i64, u32);

/// `i32.atomic.rmw*` / `i64.atomic.rmw*`: apply the operation at the address and yield the value that was there before, indivisibly.
/// The two macros differ only in the register bank the operand and result live in.
macro_rules! atomic_rmw {
    ($name:ident, $atomic:ty, $prim:ty, $op:ident, $read:ident, $set:ident, $to:ty) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (dst, addr, value, offset) = fields!(
                state,
                AtomicRmwReg {
                    dst,
                    addr,
                    value,
                    offset
                }
            );
            let pos = (operand::read_i32(state, &addr) as usize) + (offset as usize);
            let misaligned = pos % std::mem::align_of::<$atomic>() != 0;
            if !misaligned {
                let operand = operand::$read(state, &value) as $prim;
                let old = unsafe {
                    (*(state.mem_ptr.add(pos) as *const $atomic))
                        .$op(operand, atomic::Ordering::SeqCst)
                };
                state.reg_file_mut().$set(dst.index(), old as $to);
                state.pc += 1;
            }
            advance_or_trap!(state, misaligned, unaligned_trap)
        }
    };
}

macro_rules! atomic_rmw_i32 {
    ($name:ident, $atomic:ty, $prim:ty, $op:ident) => {
        atomic_rmw!($name, $atomic, $prim, $op, read_reg_i32, set_i32, i32);
    };
}

macro_rules! atomic_rmw_i64 {
    ($name:ident, $atomic:ty, $prim:ty, $op:ident) => {
        atomic_rmw!($name, $atomic, $prim, $op, read_reg_i64, set_i64, i64);
    };
}

atomic_rmw_i32!(rmw_i32_add, AtomicU32, u32, fetch_add);
atomic_rmw_i32!(rmw_i32_8_add, AtomicU8, u8, fetch_add);
atomic_rmw_i32!(rmw_i32_16_add, AtomicU16, u16, fetch_add);
atomic_rmw_i64!(rmw_i64_add, AtomicU64, u64, fetch_add);
atomic_rmw_i64!(rmw_i64_8_add, AtomicU8, u8, fetch_add);
atomic_rmw_i64!(rmw_i64_16_add, AtomicU16, u16, fetch_add);
atomic_rmw_i64!(rmw_i64_32_add, AtomicU32, u32, fetch_add);
atomic_rmw_i32!(rmw_i32_sub, AtomicU32, u32, fetch_sub);
atomic_rmw_i32!(rmw_i32_8_sub, AtomicU8, u8, fetch_sub);
atomic_rmw_i32!(rmw_i32_16_sub, AtomicU16, u16, fetch_sub);
atomic_rmw_i64!(rmw_i64_sub, AtomicU64, u64, fetch_sub);
atomic_rmw_i64!(rmw_i64_8_sub, AtomicU8, u8, fetch_sub);
atomic_rmw_i64!(rmw_i64_16_sub, AtomicU16, u16, fetch_sub);
atomic_rmw_i64!(rmw_i64_32_sub, AtomicU32, u32, fetch_sub);
atomic_rmw_i32!(rmw_i32_and, AtomicU32, u32, fetch_and);
atomic_rmw_i32!(rmw_i32_8_and, AtomicU8, u8, fetch_and);
atomic_rmw_i32!(rmw_i32_16_and, AtomicU16, u16, fetch_and);
atomic_rmw_i64!(rmw_i64_and, AtomicU64, u64, fetch_and);
atomic_rmw_i64!(rmw_i64_8_and, AtomicU8, u8, fetch_and);
atomic_rmw_i64!(rmw_i64_16_and, AtomicU16, u16, fetch_and);
atomic_rmw_i64!(rmw_i64_32_and, AtomicU32, u32, fetch_and);
atomic_rmw_i32!(rmw_i32_or, AtomicU32, u32, fetch_or);
atomic_rmw_i32!(rmw_i32_8_or, AtomicU8, u8, fetch_or);
atomic_rmw_i32!(rmw_i32_16_or, AtomicU16, u16, fetch_or);
atomic_rmw_i64!(rmw_i64_or, AtomicU64, u64, fetch_or);
atomic_rmw_i64!(rmw_i64_8_or, AtomicU8, u8, fetch_or);
atomic_rmw_i64!(rmw_i64_16_or, AtomicU16, u16, fetch_or);
atomic_rmw_i64!(rmw_i64_32_or, AtomicU32, u32, fetch_or);
atomic_rmw_i32!(rmw_i32_xor, AtomicU32, u32, fetch_xor);
atomic_rmw_i32!(rmw_i32_8_xor, AtomicU8, u8, fetch_xor);
atomic_rmw_i32!(rmw_i32_16_xor, AtomicU16, u16, fetch_xor);
atomic_rmw_i64!(rmw_i64_xor, AtomicU64, u64, fetch_xor);
atomic_rmw_i64!(rmw_i64_8_xor, AtomicU8, u8, fetch_xor);
atomic_rmw_i64!(rmw_i64_16_xor, AtomicU16, u16, fetch_xor);
atomic_rmw_i64!(rmw_i64_32_xor, AtomicU32, u32, fetch_xor);
atomic_rmw_i32!(rmw_i32_xchg, AtomicU32, u32, swap);
atomic_rmw_i32!(rmw_i32_8_xchg, AtomicU8, u8, swap);
atomic_rmw_i32!(rmw_i32_16_xchg, AtomicU16, u16, swap);
atomic_rmw_i64!(rmw_i64_xchg, AtomicU64, u64, swap);
atomic_rmw_i64!(rmw_i64_8_xchg, AtomicU8, u8, swap);
atomic_rmw_i64!(rmw_i64_16_xchg, AtomicU16, u16, swap);
atomic_rmw_i64!(rmw_i64_32_xchg, AtomicU32, u32, swap);

/// `i32/i64.atomic.rmw*.cmpxchg*`: swaps in the replacement only when the address still holds the expected value, and yields what it found either way.
macro_rules! atomic_cmpxchg {
    ($name:ident, $atomic:ty, $prim:ty, $read:ident, $set:ident, $to:ty) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (dst, args, offset) = fields!(state, AtomicCmpxchgReg { dst, args, offset });
            let pos = (state.reg_file().get_i32(args[0].index()) as usize) + (offset as usize);
            let misaligned = pos % std::mem::align_of::<$atomic>() != 0;
            if !misaligned {
                let expected = operand::$read(state, &args[1]) as $prim;
                let replacement = operand::$read(state, &args[2]) as $prim;
                let found = unsafe {
                    match (*(state.mem_ptr.add(pos) as *const $atomic)).compare_exchange(
                        expected,
                        replacement,
                        atomic::Ordering::SeqCst,
                        atomic::Ordering::SeqCst,
                    ) {
                        Ok(found) | Err(found) => found,
                    }
                };
                state.reg_file_mut().$set(dst.index(), found as $to);
                state.pc += 1;
            }
            advance_or_trap!(state, misaligned, unaligned_trap)
        }
    };
}

macro_rules! atomic_cmpxchg_i32 {
    ($name:ident, $atomic:ty, $prim:ty) => {
        atomic_cmpxchg!($name, $atomic, $prim, read_reg_i32, set_i32, i32);
    };
}

macro_rules! atomic_cmpxchg_i64 {
    ($name:ident, $atomic:ty, $prim:ty) => {
        atomic_cmpxchg!($name, $atomic, $prim, read_reg_i64, set_i64, i64);
    };
}

atomic_cmpxchg_i32!(cmpxchg_i32, AtomicU32, u32);
atomic_cmpxchg_i32!(cmpxchg_i32_8, AtomicU8, u8);
atomic_cmpxchg_i32!(cmpxchg_i32_16, AtomicU16, u16);
atomic_cmpxchg_i64!(cmpxchg_i64, AtomicU64, u64);
atomic_cmpxchg_i64!(cmpxchg_i64_8, AtomicU8, u8);
atomic_cmpxchg_i64!(cmpxchg_i64_16, AtomicU16, u16);
atomic_cmpxchg_i64!(cmpxchg_i64_32, AtomicU32, u32);

pub fn atomic_fence(state: &mut VmState) -> Outcome {
    atomic::fence(atomic::Ordering::SeqCst);
    state.pc += 1;
    advance!(state)
}

pub fn memory_atomic_notify(state: &mut VmState) -> Outcome {
    let (dst, args, offset) = fields!(state, AtomicWaitReg { dst, args, offset });
    let pos = (state.reg_file().get_i32(args[0].index()) as usize) + (offset as usize);
    let misaligned = pos % std::mem::align_of::<AtomicU32>() != 0;
    if !misaligned {
        let count = state.reg_file().get_i32(args[1].index()) as u32;
        // The parking table keys on the host address, which is unique across memories and identical in every thread's instance of a shared one.
        let addr = unsafe { state.mem_ptr.add(pos) as usize };
        let woken = atomics::notify(addr, count);
        state.reg_file_mut().set_i32(dst.index(), woken as i32);
        state.pc += 1;
    }
    advance_or_trap!(state, misaligned, unaligned_trap)
}

/// `memory.atomic.wait32/64`. Both park on the same table; they differ only in the width they compare.
macro_rules! atomic_wait {
    ($name:ident, $atomic:ty, $read:ident) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (dst, args, offset) = fields!(state, AtomicWaitReg { dst, args, offset });
            // Waiting on a memory no other thread can reach would never end.
            match state.module().mem_addrs.first() {
                Some(mem) if mem.is_shared() => {}
                _ => {
                    state.trap = Some(RuntimeError::AtomicWaitOnUnsharedMemory);
                    return trap(state);
                }
            }
            let pos = (state.reg_file().get_i32(args[0].index()) as usize) + (offset as usize);
            if pos % std::mem::align_of::<$atomic>() != 0 {
                return unaligned_trap(state);
            }
            let expected = state.reg_file().$read(args[1].index()) as _;
            let timeout = state.reg_file().get_i64(args[2].index());
            let addr = unsafe { state.mem_ptr.add(pos) as usize };
            let result = atomics::wait(
                addr,
                || {
                    let current =
                        unsafe { (*(addr as *const $atomic)).load(atomic::Ordering::SeqCst) };
                    current == expected
                },
                timeout,
            );
            match result {
                atomics::WaitOutcome::Done(result) => {
                    state.reg_file_mut().set_i32(dst.index(), result);
                    state.pc += 1;
                    advance!(state)
                }
                // `pc` stays put, so the restore runs this instruction again.
                atomics::WaitOutcome::Interrupted => checkpoint_trap(state),
            }
        }
    };
}

atomic_wait!(memory_atomic_wait32, AtomicU32, get_i32);
atomic_wait!(memory_atomic_wait64, AtomicU64, get_i64);

// ============================================================================
// Select handlers
// ============================================================================

macro_rules! select {
    ($name:ident, $get:ident, $set:ident) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (dst, val1, val2, cond) = fields!(
                state,
                SelectReg {
                    dst,
                    val1,
                    val2,
                    cond
                }
            );
            let c = state.get_i32(cond.index());
            let r = if c != 0 {
                state.$get(val1.index())
            } else {
                state.$get(val2.index())
            };
            state.$set(dst.index(), r);
            state.pc += 1;
            advance!(state)
        }
    };
}

select!(select_i32, get_i32, set_i32);
select!(select_i64, get_i64, set_i64);
select!(select_f32, get_f32, set_f32);
select!(select_f64, get_f64, set_f64);

// ============================================================================
// Control handlers
// ============================================================================

pub fn nop(state: &mut VmState) -> Outcome {
    state.pc += 1;
    advance!(state)
}

pub fn unreachable(state: &mut VmState) -> Outcome {
    state.trap = Some(RuntimeError::Unreachable);
    trap(state)
}

pub fn br(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::BrReg {
        target_ip,
        result_copies,
    } = instr
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let target_ip = *target_ip;
    if let Some(c) = result_copies {
        state.copy_regs(&c.from, &c.to);
    }
    state.pc = target_ip;
    advance!(state)
}

pub fn br_if(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::BrIfReg {
        target_ip,
        cond_reg,
        result_copies,
    } = instr
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let target_ip = *target_ip;
    let cond_reg = *cond_reg;
    let cond = state.get_i32(cond_reg.index());
    if cond == 0 {
        state.pc += 1;
        return advance!(state);
    }
    if let Some(c) = result_copies {
        state.copy_regs(&c.from, &c.to);
    }
    state.pc = target_ip;
    advance!(state)
}

pub fn br_table(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::BrTableReg(table) = instr else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let idx = state.get_i32(table.index_reg.index()) as usize;

    let (_, target_ip, target_result_regs) =
        table.targets.get(idx).unwrap_or(&table.default_target);
    if !table.source_regs.is_empty() && !target_result_regs.is_empty() {
        state.copy_regs(&table.source_regs, target_result_regs);
    }
    state.pc = *target_ip;
    advance!(state)
}

pub fn r#if(state: &mut VmState) -> Outcome {
    let (cond_reg, else_target_ip) = fields!(
        state,
        IfReg {
            cond_reg,
            else_target_ip
        }
    );
    let cond = state.get_i32(cond_reg.index());
    state.pc = if cond != 0 {
        state.pc + 1
    } else {
        else_target_ip
    };
    advance!(state)
}

/// Inner (block-level) `end`: copies block results to the block's result registers and falls through.
pub fn end(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::EndReg {
        source_regs,
        target_result_regs,
        ..
    } = instr
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    if !source_regs.is_empty() && !target_result_regs.is_empty() {
        state.copy_regs(source_regs, target_result_regs);
    }
    state.pc += 1;
    advance!(state)
}

/// Function-level `end`: returns the registers it names. Also the target of function-level `br`/`br_if`/`br_table`,
/// which copy their values into its source registers before jumping.
pub fn end_func(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::EndReg { source_regs, .. } = instr else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    pop_frame(state, source_regs)
}

pub fn r#return(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::ReturnReg { result_regs } = instr else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    pop_frame(state, result_regs)
}

pub fn jump(state: &mut VmState) -> Outcome {
    let target_ip = match state.current_instr() {
        ProcessedInstr::JumpReg { target_ip } => *target_ip,
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    state.pc = target_ip;
    advance!(state)
}

// ============================================================================
// Call / Return / CallIndirect / CallWasi
// ============================================================================
//
// A call into Wasm code enters the callee's frame without leaving the dispatcher.
// A call into a host or WASI function prepares a `ModuleLevelInstr` in `state.yielded` and returns `Outcome::Yield` for the runtime, with `state.pc` already past the call so resume continues there.

#[inline(always)]
fn switch_module(state: &mut VmState, module: *const ModuleInst) {
    if module != state.module {
        state.module = module;
        state.mem_ptr = state
            .module()
            .mem_addrs
            .first()
            .map_or(std::ptr::null_mut(), |mem| mem.data_ptr());
    }
}

/// Enters `code` in a fresh frame: opens the callee's registers, records where its results go, pushes its frame, and retargets `state` at it.
#[inline]
fn enter_frame(
    state: &mut VmState,
    code: &Func,
    func_idx: u32,
    module: *const ModuleInst,
    n_results: usize,
    param_regs: &[Reg],
    result_regs: &[Reg],
    handlers: *const Handler,
) {
    if let Some(ref alloc) = code.reg_allocation {
        state
            .reg_file_mut()
            .push_frame_with_params(alloc, param_regs);
        state.sync_reg_bases();
    }

    let pc = state.pc;
    let caller = state.frame_mut();
    caller.ip = pc;
    caller.result_regs = result_regs.iter().copied().collect();

    switch_module(state, module);
    let mem_ptr = state.mem_ptr;
    let new_frame = FrameStack {
        func_idx,
        frame: Frame { n: n_results },
        ip: 0,
        enable_checkpoint: state.enable_checkpoint,
        result_regs: ArrayVec::new(),
        return_result_regs: ArrayVec::new(),
        cached_mem_ptr: if mem_ptr.is_null() {
            None
        } else {
            Some(mem_ptr)
        },
        code: code as *const Func,
        module,
    };

    let frames = unsafe { &mut *state.frames };
    frames.push(new_frame);

    state.pc = 0;
    state.instrs = code.body.as_ptr();
    state.instrs_len = code.body.len();
    state.handlers = handlers;
    state.code = code as *const Func;
}

/// Pops the running frame, hands the values in `result_src` to the caller and retargets `state` at the caller.
/// The outermost frame halts instead, leaving its result registers for the runtime to collect.
#[inline]
fn pop_frame(state: &mut VmState, result_src: &[Reg]) -> Outcome {
    let frames = unsafe { &mut *state.frames };
    if frames.len() == 1 {
        let dst = &mut frames[0].return_result_regs;
        dst.clear();
        dst.extend(result_src.iter().copied());
        state.pc = state.instrs_len;
        return Outcome::Halt;
    }
    frames.pop();
    let caller_idx = frames.len() - 1;
    let caller = &mut frames[caller_idx];

    let regs = unsafe { &mut *state.reg_file };
    regs.pop_frame_with_results(result_src, &caller.result_regs);
    caller.result_regs.clear();

    state.pc = caller.ip;
    let caller_module = caller.module;
    let caller_code = caller.code;
    let caller_func_idx = caller.func_idx;
    switch_module(state, caller_module);

    // A frame restored from a checkpoint has no cached code pointer.
    let code: &Func = if caller_code.is_null() {
        let module = state.module_static();
        match module.func_addrs[caller_func_idx as usize].read_lock() {
            FuncInst::RuntimeFunc { code, .. } => code,
            _ => unsafe { std::hint::unreachable_unchecked() },
        }
    } else {
        unsafe { &*caller.code }
    };
    state.instrs = code.body.as_ptr();
    state.instrs_len = code.body.len();
    state.code = code as *const Func;
    state.handlers = code.handlers.as_ptr();
    state.sync_reg_bases();
    Outcome::Continue
}

/// Enters a Wasm callee's frame, or yields a host call to the runtime.
#[inline]
fn enter_or_yield(
    state: &mut VmState,
    func_addr: &FuncAddr,
    param_regs: &[Reg],
    result_regs: &[Reg],
) -> Outcome {
    match func_addr.read_lock() {
        FuncInst::RuntimeFunc {
            type_,
            code,
            func_idx,
            module,
        } => {
            let handlers = code.handlers.as_ptr();
            enter_frame(
                state,
                code,
                *func_idx,
                module.as_ptr(),
                type_.results.len(),
                param_regs,
                result_regs,
                handlers,
            );
            Outcome::Continue
        }
        _ => {
            let regs = state.reg_file();
            let params: Vec<Val> = param_regs.iter().map(|r| regs.get_val(r)).collect();
            state.yielded = Some(ModuleLevelInstr::InvokeHost {
                func_addr: func_addr.clone(),
                params,
                result_regs: result_regs.iter().copied().collect(),
            });
            Outcome::Yield
        }
    }
}

pub fn call(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::CallReg {
        func_idx,
        param_regs,
        result_regs,
    } = instr
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let module = state.module_static();
    let Some(func_addr) = module.func_addrs.get(func_idx.0 as usize) else {
        state.trap = Some(RuntimeError::ExportFuncNotFound);
        return trap(state);
    };
    state.pc += 1;
    enter_or_yield(state, func_addr, param_regs, result_regs)
}

pub fn call_indirect(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::CallIndirectReg {
        type_idx,
        table_idx,
        index_reg,
        param_regs,
        result_regs,
    } = instr
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let Some(table_addr) = table_or_trap(state, table_idx.0 as usize) else {
        return trap(state);
    };
    let i = state.get_i32(index_reg.index()) as u32 as usize;
    if i >= table_addr.len() {
        state.trap = Some(RuntimeError::UndefinedElement);
        return trap(state);
    }
    let Some(func_addr) = table_addr.borrow_func_addr(i) else {
        state.trap = Some(RuntimeError::UninitializedElement);
        return trap(state);
    };
    let actual_type = func_addr.func_type();
    let expected_type = &state.module().types[type_idx.0 as usize];
    if *actual_type != *expected_type {
        state.trap = Some(RuntimeError::IndirectCallTypeMismatch);
        return trap(state);
    }
    state.pc += 1;
    enter_or_yield(state, &func_addr, param_regs, result_regs)
}

pub fn call_wasi(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::CallWasiReg {
        wasi_func_type,
        param_regs,
        result_reg,
    } = instr
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let wasi_func_type = *wasi_func_type;
    let result_reg = *result_reg;
    let regs = state.reg_file();
    let params: ArrayVec<Val, 12> = param_regs.iter().map(|r| regs.get_val(r)).collect();
    state.pc += 1;
    state.yielded = Some(ModuleLevelInstr::InvokeWasiReg {
        wasi_func_type,
        params,
        result_reg,
    });
    Outcome::Yield
}

// ============================================================================
// Global get/set
// ============================================================================

macro_rules! global_get {
    ($name:ident, $to:ident, $write:ident) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (dst, global_index) = fields!(state, GlobalGetReg { dst, global_index });
            let v = state
                .module()
                .global_addrs
                .get_by_idx(crate::structure::types::GlobalIdx(global_index))
                .$to();
            operand::$write(state, &dst, v);
            state.pc += 1;
            advance!(state)
        }
    };
}

global_get!(global_get_i32, get_i32, write_dst_i32);
global_get!(global_get_i64, get_i64, write_dst_i64);
global_get!(global_get_f32, get_f32, write_dst_f32);
global_get!(global_get_f64, get_f64, write_dst_f64);

macro_rules! global_set {
    ($name:ident, $get:ident, $set:ident) => {
        pub fn $name(state: &mut VmState) -> Outcome {
            let (src, global_index) = fields!(state, GlobalSetReg { src, global_index });
            let RegOrLocal::Reg(src) = src;
            let v = state.$get(src);
            state
                .module()
                .global_addrs
                .get_by_idx(crate::structure::types::GlobalIdx(global_index))
                .$set(v);
            state.pc += 1;
            advance!(state)
        }
    };
}

global_set!(global_set_i32, get_i32, set_i32);
global_set!(global_set_i64, get_i64, set_i64);
global_set!(global_set_f32, get_f32, set_f32);
global_set!(global_set_f64, get_f64, set_f64);

// ============================================================================
// Reference / table handlers
// ============================================================================

pub fn data_drop(state: &mut VmState) -> Outcome {
    let data_index = match state.current_instr() {
        ProcessedInstr::DataDropReg { data_index } => *data_index,
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    let module_inst = state.module();
    if (data_index as usize) < module_inst.data_addrs.len() {
        module_inst.data_addrs[data_index as usize].drop_data();
    }
    state.pc += 1;
    advance!(state)
}

pub fn ref_local_get(state: &mut VmState) -> Outcome {
    let (dst, local_reg) = fields!(state, RefLocalReg { dst, local_idx });
    let r = state.reg_file().get_ref(local_reg);
    state.reg_file_mut().set_ref(dst, r);
    state.pc += 1;
    advance!(state)
}

pub fn ref_local_set(state: &mut VmState) -> Outcome {
    let (src, local_reg) = fields!(state, RefLocalReg { src, local_idx });
    let ref_val = state.reg_file().get_ref(src);
    state.reg_file_mut().set_ref(local_reg, ref_val);
    state.pc += 1;
    advance!(state)
}

pub fn ref_null(state: &mut VmState) -> Outcome {
    let regs = match state.current_instr() {
        ProcessedInstr::TableRefReg { regs, .. } => *regs,
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    state
        .reg_file_mut()
        .set_ref(regs[0], crate::execution::value::Ref::RefNull);
    state.pc += 1;
    advance!(state)
}

pub fn ref_func(state: &mut VmState) -> Outcome {
    let (func_idx, regs) = fields!(state, TableRefReg { table_idx, regs });
    let func = state.module_static().func_addrs[func_idx as usize].clone();
    state
        .reg_file_mut()
        .set_ref(regs[0], crate::execution::value::Ref::FuncAddr(func));
    state.pc += 1;
    advance!(state)
}

pub fn ref_is_null(state: &mut VmState) -> Outcome {
    let regs = match state.current_instr() {
        ProcessedInstr::TableRefReg { regs, .. } => *regs,
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    let rf = state.reg_file_mut();
    let ref_val = rf.get_ref(regs[1]);
    let is_null = matches!(ref_val, crate::execution::value::Ref::RefNull) as i32;
    rf.set_i32(regs[0], is_null);
    state.pc += 1;
    advance!(state)
}

/// The module's table `idx`, or `None` with the trap recorded.
#[inline(always)]
fn table_or_trap(state: &mut VmState, idx: usize) -> Option<&'static TableAddr> {
    let table = state.module_static().table_addrs.get(idx);
    if table.is_none() {
        state.trap = Some(RuntimeError::TableNotFound);
    }
    table
}

/// The module's memory, or `None` with the trap recorded.
#[inline(always)]
fn mem_or_trap(state: &mut VmState) -> Option<&'static MemAddr> {
    let mem = state.module_static().mem_addrs.first();
    if mem.is_none() {
        state.trap = Some(RuntimeError::MemoryNotFound);
    }
    mem
}

pub fn table_get(state: &mut VmState) -> Outcome {
    let (table_idx, regs) = fields!(state, TableRefReg { table_idx, regs });
    let Some(table_addr) = table_or_trap(state, table_idx as usize) else {
        return trap(state);
    };
    let index = state.reg_file().get_i32(regs[1]) as usize;
    match table_addr.get(index) {
        Val::Ref(r) => {
            state.reg_file_mut().set_ref(regs[0], r);
            state.pc += 1;
            advance!(state)
        }
        _ => {
            state.trap = Some(RuntimeError::TypeMismatch);
            trap(state)
        }
    }
}

pub fn table_set(state: &mut VmState) -> Outcome {
    let (table_idx, regs) = fields!(state, TableRefReg { table_idx, regs });
    let Some(table_addr) = table_or_trap(state, table_idx as usize) else {
        return trap(state);
    };
    let rf = state.reg_file();
    let index = rf.get_i32(regs[0]) as usize;
    let ref_val = rf.get_ref(regs[1]);
    table_addr.set(index, Val::Ref(ref_val));
    state.pc += 1;
    advance!(state)
}

pub fn table_fill(state: &mut VmState) -> Outcome {
    let (table_idx, regs) = fields!(state, TableRefReg { table_idx, regs });
    let Some(table_addr) = table_or_trap(state, table_idx as usize) else {
        return trap(state);
    };
    let rf = state.reg_file();
    let i = rf.get_i32(regs[0]) as usize;
    let ref_val = rf.get_ref(regs[1]);
    let n = rf.get_i32(regs[2]) as usize;
    table_addr.fill(i, Val::Ref(ref_val), n);
    state.pc += 1;
    advance!(state)
}

// ============================================================================
// Memory ops (memory.size / grow / copy / init / fill)
// ============================================================================

pub fn mem_size(state: &mut VmState) -> Outcome {
    let dst = match state.current_instr() {
        ProcessedInstr::MemoryOpsReg { dst, .. } => *dst,
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    let Some(mem_addr) = mem_or_trap(state) else {
        return trap(state);
    };
    let size = mem_addr.mem_size();
    if let Some(d) = dst {
        state.reg_file_mut().set_i32(d.index(), size);
    }
    state.pc += 1;
    advance!(state)
}

pub fn mem_grow(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::MemoryOpsReg { dst, args, .. } = instr else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let Some(mem_addr) = mem_or_trap(state) else {
        return trap(state);
    };
    let delta = state.reg_file().get_i32(args[0].index());
    let Ok(delta_u32) = u32::try_from(delta) else {
        state.trap = Some(RuntimeError::InvalidParameterCount);
        return trap(state);
    };
    let prev_size = mem_addr.mem_grow(delta_u32 as i32);
    if let Some(d) = dst {
        state.reg_file_mut().set_i32(d.index(), prev_size);
    }
    state.mem_ptr = mem_addr.data_ptr();
    state.pc += 1;
    advance!(state)
}

pub fn mem_copy(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::MemoryOpsReg { args, .. } = instr else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let Some(mem_addr) = mem_or_trap(state) else {
        return trap(state);
    };
    let regs = state.reg_file();
    let dest = regs.get_i32(args[0].index());
    let src = regs.get_i32(args[1].index());
    let len = regs.get_i32(args[2].index());
    mem_addr.memory_copy(dest, src, len);
    state.pc += 1;
    advance!(state)
}

pub fn mem_init(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::MemoryOpsReg {
        args, data_index, ..
    } = instr
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let Some(mem_addr) = mem_or_trap(state) else {
        return trap(state);
    };
    let module_inst = state.module();
    if (*data_index as usize) >= module_inst.data_addrs.len() {
        state.trap = Some(RuntimeError::InvalidDataSegmentIndex);
        return trap(state);
    }
    let data_bytes = module_inst.data_addrs[*data_index as usize].get_data();
    let regs = state.reg_file();
    let dest = regs.get_i32(args[0].index()) as usize;
    let offset = regs.get_i32(args[1].index()) as usize;
    let len = regs.get_i32(args[2].index()) as usize;
    if len > 0
        && mem_addr
            .init(dest, &data_bytes[offset..offset + len])
            .is_err()
    {
        state.trap = Some(RuntimeError::OutOfBoundsMemoryAccess);
        return trap(state);
    }
    state.pc += 1;
    advance!(state)
}

pub fn mem_fill(state: &mut VmState) -> Outcome {
    let instr = unsafe { &*state.instrs.add(state.pc) };
    let ProcessedInstr::MemoryOpsReg { args, .. } = instr else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let Some(mem_addr) = mem_or_trap(state) else {
        return trap(state);
    };
    let regs = state.reg_file();
    let dest = regs.get_i32(args[0].index());
    let val = regs.get_i32(args[1].index()) as u8;
    let size = regs.get_i32(args[2].index());
    mem_addr.memory_fill(dest, val, size);
    state.pc += 1;
    advance!(state)
}

// ============================================================================
// select_handler — map ProcessedInstr → Handler
// ============================================================================

pub fn select_handler(instr: &ProcessedInstr) -> Handler {
    match instr {
        ProcessedInstr::I32Reg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_LOCAL_GET => i32_local_get,
            HANDLER_IDX_LOCAL_SET | HANDLER_IDX_LOCAL_TEE => i32_local_set,
            HANDLER_IDX_I32_CONST => i32_const,
            HANDLER_IDX_I32_ADD => i32_add,
            HANDLER_IDX_I32_SUB => i32_sub,
            HANDLER_IDX_I32_MUL => i32_mul,
            HANDLER_IDX_I32_DIV_S => i32_div_s,
            HANDLER_IDX_I32_DIV_U => i32_div_u,
            HANDLER_IDX_I32_REM_S => i32_rem_s,
            HANDLER_IDX_I32_REM_U => i32_rem_u,
            HANDLER_IDX_I32_AND => i32_and,
            HANDLER_IDX_I32_OR => i32_or,
            HANDLER_IDX_I32_XOR => i32_xor,
            HANDLER_IDX_I32_SHL => i32_shl,
            HANDLER_IDX_I32_SHR_S => i32_shr_s,
            HANDLER_IDX_I32_SHR_U => i32_shr_u,
            HANDLER_IDX_I32_ROTL => i32_rotl,
            HANDLER_IDX_I32_ROTR => i32_rotr,
            HANDLER_IDX_I32_EQ => i32_eq,
            HANDLER_IDX_I32_NE => i32_ne,
            HANDLER_IDX_I32_LT_S => i32_lt_s,
            HANDLER_IDX_I32_LT_U => i32_lt_u,
            HANDLER_IDX_I32_LE_S => i32_le_s,
            HANDLER_IDX_I32_LE_U => i32_le_u,
            HANDLER_IDX_I32_GT_S => i32_gt_s,
            HANDLER_IDX_I32_GT_U => i32_gt_u,
            HANDLER_IDX_I32_GE_S => i32_ge_s,
            HANDLER_IDX_I32_GE_U => i32_ge_u,
            HANDLER_IDX_I32_CLZ => i32_clz,
            HANDLER_IDX_I32_CTZ => i32_ctz,
            HANDLER_IDX_I32_POPCNT => i32_popcnt,
            HANDLER_IDX_I32_EQZ => i32_eqz,
            HANDLER_IDX_I32_EXTEND8_S => i32_extend8_s,
            HANDLER_IDX_I32_EXTEND16_S => i32_extend16_s,
            _ => invalid,
        },
        ProcessedInstr::I64Reg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_LOCAL_GET => i64_local_get,
            HANDLER_IDX_LOCAL_SET | HANDLER_IDX_LOCAL_TEE => i64_local_set,
            HANDLER_IDX_I64_CONST => i64_const,
            HANDLER_IDX_I64_ADD => i64_add,
            HANDLER_IDX_I64_SUB => i64_sub,
            HANDLER_IDX_I64_MUL => i64_mul,
            HANDLER_IDX_I64_DIV_S => i64_div_s,
            HANDLER_IDX_I64_DIV_U => i64_div_u,
            HANDLER_IDX_I64_REM_S => i64_rem_s,
            HANDLER_IDX_I64_REM_U => i64_rem_u,
            HANDLER_IDX_I64_AND => i64_and,
            HANDLER_IDX_I64_OR => i64_or,
            HANDLER_IDX_I64_XOR => i64_xor,
            HANDLER_IDX_I64_SHL => i64_shl,
            HANDLER_IDX_I64_SHR_S => i64_shr_s,
            HANDLER_IDX_I64_SHR_U => i64_shr_u,
            HANDLER_IDX_I64_ROTL => i64_rotl,
            HANDLER_IDX_I64_ROTR => i64_rotr,
            HANDLER_IDX_I64_EQ => i64_eq,
            HANDLER_IDX_I64_NE => i64_ne,
            HANDLER_IDX_I64_LT_S => i64_lt_s,
            HANDLER_IDX_I64_LT_U => i64_lt_u,
            HANDLER_IDX_I64_LE_S => i64_le_s,
            HANDLER_IDX_I64_LE_U => i64_le_u,
            HANDLER_IDX_I64_GT_S => i64_gt_s,
            HANDLER_IDX_I64_GT_U => i64_gt_u,
            HANDLER_IDX_I64_GE_S => i64_ge_s,
            HANDLER_IDX_I64_GE_U => i64_ge_u,
            HANDLER_IDX_I64_CLZ => i64_clz,
            HANDLER_IDX_I64_CTZ => i64_ctz,
            HANDLER_IDX_I64_POPCNT => i64_popcnt,
            HANDLER_IDX_I64_EQZ => i64_eqz,
            HANDLER_IDX_I64_EXTEND8_S => i64_extend8_s,
            HANDLER_IDX_I64_EXTEND16_S => i64_extend16_s,
            HANDLER_IDX_I64_EXTEND32_S => i64_extend32_s,
            _ => invalid,
        },
        ProcessedInstr::F32Reg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_LOCAL_GET => f32_local_get,
            HANDLER_IDX_LOCAL_SET | HANDLER_IDX_LOCAL_TEE => f32_local_set,
            HANDLER_IDX_F32_CONST => f32_const,
            HANDLER_IDX_F32_ADD => f32_add,
            HANDLER_IDX_F32_SUB => f32_sub,
            HANDLER_IDX_F32_MUL => f32_mul,
            HANDLER_IDX_F32_DIV => f32_div,
            HANDLER_IDX_F32_MIN => f32_min,
            HANDLER_IDX_F32_MAX => f32_max,
            HANDLER_IDX_F32_COPYSIGN => f32_copysign,
            HANDLER_IDX_F32_ABS => f32_abs,
            HANDLER_IDX_F32_NEG => f32_neg,
            HANDLER_IDX_F32_CEIL => f32_ceil,
            HANDLER_IDX_F32_FLOOR => f32_floor,
            HANDLER_IDX_F32_TRUNC => f32_trunc,
            HANDLER_IDX_F32_NEAREST => f32_nearest,
            HANDLER_IDX_F32_SQRT => f32_sqrt,
            HANDLER_IDX_F32_EQ => f32_eq,
            HANDLER_IDX_F32_NE => f32_ne,
            HANDLER_IDX_F32_LT => f32_lt,
            HANDLER_IDX_F32_GT => f32_gt,
            HANDLER_IDX_F32_LE => f32_le,
            HANDLER_IDX_F32_GE => f32_ge,
            _ => invalid,
        },
        ProcessedInstr::F64Reg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_LOCAL_GET => f64_local_get,
            HANDLER_IDX_LOCAL_SET | HANDLER_IDX_LOCAL_TEE => f64_local_set,
            HANDLER_IDX_F64_CONST => f64_const,
            HANDLER_IDX_F64_ADD => f64_add,
            HANDLER_IDX_F64_SUB => f64_sub,
            HANDLER_IDX_F64_MUL => f64_mul,
            HANDLER_IDX_F64_DIV => f64_div,
            HANDLER_IDX_F64_MIN => f64_min,
            HANDLER_IDX_F64_MAX => f64_max,
            HANDLER_IDX_F64_COPYSIGN => f64_copysign,
            HANDLER_IDX_F64_ABS => f64_abs,
            HANDLER_IDX_F64_NEG => f64_neg,
            HANDLER_IDX_F64_CEIL => f64_ceil,
            HANDLER_IDX_F64_FLOOR => f64_floor,
            HANDLER_IDX_F64_TRUNC => f64_trunc,
            HANDLER_IDX_F64_NEAREST => f64_nearest,
            HANDLER_IDX_F64_SQRT => f64_sqrt,
            HANDLER_IDX_F64_EQ => f64_eq,
            HANDLER_IDX_F64_NE => f64_ne,
            HANDLER_IDX_F64_LT => f64_lt,
            HANDLER_IDX_F64_GT => f64_gt,
            HANDLER_IDX_F64_LE => f64_le,
            HANDLER_IDX_F64_GE => f64_ge,
            _ => invalid,
        },
        ProcessedInstr::ConversionReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_I64_EXTEND_I32_S => conv_i64_extend_i32_s,
            HANDLER_IDX_I64_EXTEND_I32_U => conv_i64_extend_i32_u,
            HANDLER_IDX_I32_WRAP_I64 => conv_i32_wrap_i64,
            HANDLER_IDX_I32_TRUNC_F32_S => conv_i32_trunc_f32_s,
            HANDLER_IDX_I32_TRUNC_F32_U => conv_i32_trunc_f32_u,
            HANDLER_IDX_I32_TRUNC_F64_S => conv_i32_trunc_f64_s,
            HANDLER_IDX_I32_TRUNC_F64_U => conv_i32_trunc_f64_u,
            HANDLER_IDX_I64_TRUNC_F32_S => conv_i64_trunc_f32_s,
            HANDLER_IDX_I64_TRUNC_F32_U => conv_i64_trunc_f32_u,
            HANDLER_IDX_I64_TRUNC_F64_S => conv_i64_trunc_f64_s,
            HANDLER_IDX_I64_TRUNC_F64_U => conv_i64_trunc_f64_u,
            HANDLER_IDX_I32_TRUNC_SAT_F32_S => conv_i32_trunc_sat_f32_s,
            HANDLER_IDX_I32_TRUNC_SAT_F32_U => conv_i32_trunc_sat_f32_u,
            HANDLER_IDX_I32_TRUNC_SAT_F64_S => conv_i32_trunc_sat_f64_s,
            HANDLER_IDX_I32_TRUNC_SAT_F64_U => conv_i32_trunc_sat_f64_u,
            HANDLER_IDX_I64_TRUNC_SAT_F32_S => conv_i64_trunc_sat_f32_s,
            HANDLER_IDX_I64_TRUNC_SAT_F32_U => conv_i64_trunc_sat_f32_u,
            HANDLER_IDX_I64_TRUNC_SAT_F64_S => conv_i64_trunc_sat_f64_s,
            HANDLER_IDX_I64_TRUNC_SAT_F64_U => conv_i64_trunc_sat_f64_u,
            HANDLER_IDX_F32_CONVERT_I32_S => conv_f32_convert_i32_s,
            HANDLER_IDX_F32_CONVERT_I32_U => conv_f32_convert_i32_u,
            HANDLER_IDX_F32_CONVERT_I64_S => conv_f32_convert_i64_s,
            HANDLER_IDX_F32_CONVERT_I64_U => conv_f32_convert_i64_u,
            HANDLER_IDX_F64_CONVERT_I32_S => conv_f64_convert_i32_s,
            HANDLER_IDX_F64_CONVERT_I32_U => conv_f64_convert_i32_u,
            HANDLER_IDX_F64_CONVERT_I64_S => conv_f64_convert_i64_s,
            HANDLER_IDX_F64_CONVERT_I64_U => conv_f64_convert_i64_u,
            HANDLER_IDX_F32_DEMOTE_F64 => conv_f32_demote_f64,
            HANDLER_IDX_F64_PROMOTE_F32 => conv_f64_promote_f32,
            HANDLER_IDX_I32_REINTERPRET_F32 => conv_i32_reinterpret_f32,
            HANDLER_IDX_F32_REINTERPRET_I32 => conv_f32_reinterpret_i32,
            HANDLER_IDX_I64_REINTERPRET_F64 => conv_i64_reinterpret_f64,
            HANDLER_IDX_F64_REINTERPRET_I64 => conv_f64_reinterpret_i64,
            _ => invalid,
        },
        ProcessedInstr::MemoryLoadReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_I32_LOAD => mem_load_i32,
            HANDLER_IDX_I64_LOAD => mem_load_i64,
            HANDLER_IDX_F32_LOAD => mem_load_f32,
            HANDLER_IDX_F64_LOAD => mem_load_f64,
            HANDLER_IDX_I32_LOAD8_S => mem_load_i32_8s,
            HANDLER_IDX_I32_LOAD8_U => mem_load_i32_8u,
            HANDLER_IDX_I32_LOAD16_S => mem_load_i32_16s,
            HANDLER_IDX_I32_LOAD16_U => mem_load_i32_16u,
            HANDLER_IDX_I64_LOAD8_S => mem_load_i64_8s,
            HANDLER_IDX_I64_LOAD8_U => mem_load_i64_8u,
            HANDLER_IDX_I64_LOAD16_S => mem_load_i64_16s,
            HANDLER_IDX_I64_LOAD16_U => mem_load_i64_16u,
            HANDLER_IDX_I64_LOAD32_S => mem_load_i64_32s,
            HANDLER_IDX_I64_LOAD32_U => mem_load_i64_32u,
            HANDLER_IDX_I32_ATOMIC_LOAD => atomic_load_i32,
            HANDLER_IDX_I64_ATOMIC_LOAD => atomic_load_i64,
            HANDLER_IDX_I32_ATOMIC_LOAD8_U => atomic_load_i32_8u,
            HANDLER_IDX_I32_ATOMIC_LOAD16_U => atomic_load_i32_16u,
            HANDLER_IDX_I64_ATOMIC_LOAD8_U => atomic_load_i64_8u,
            HANDLER_IDX_I64_ATOMIC_LOAD16_U => atomic_load_i64_16u,
            HANDLER_IDX_I64_ATOMIC_LOAD32_U => atomic_load_i64_32u,
            _ => invalid,
        },
        ProcessedInstr::MemoryStoreReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_I32_STORE => mem_store_i32,
            HANDLER_IDX_I64_STORE => mem_store_i64,
            HANDLER_IDX_F32_STORE => mem_store_f32,
            HANDLER_IDX_F64_STORE => mem_store_f64,
            HANDLER_IDX_I32_STORE8 => mem_store_i32_8,
            HANDLER_IDX_I32_STORE16 => mem_store_i32_16,
            HANDLER_IDX_I64_STORE8 => mem_store_i64_8,
            HANDLER_IDX_I64_STORE16 => mem_store_i64_16,
            HANDLER_IDX_I64_STORE32 => mem_store_i64_32,
            HANDLER_IDX_I32_ATOMIC_STORE => atomic_store_i32,
            HANDLER_IDX_I64_ATOMIC_STORE => atomic_store_i64,
            HANDLER_IDX_I32_ATOMIC_STORE8 => atomic_store_i32_8,
            HANDLER_IDX_I32_ATOMIC_STORE16 => atomic_store_i32_16,
            HANDLER_IDX_I64_ATOMIC_STORE8 => atomic_store_i64_8,
            HANDLER_IDX_I64_ATOMIC_STORE16 => atomic_store_i64_16,
            HANDLER_IDX_I64_ATOMIC_STORE32 => atomic_store_i64_32,
            _ => invalid,
        },
        ProcessedInstr::AtomicRmwReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_RMW_I32_ADD => rmw_i32_add,
            HANDLER_IDX_RMW_I32_8_ADD => rmw_i32_8_add,
            HANDLER_IDX_RMW_I32_16_ADD => rmw_i32_16_add,
            HANDLER_IDX_RMW_I64_ADD => rmw_i64_add,
            HANDLER_IDX_RMW_I64_8_ADD => rmw_i64_8_add,
            HANDLER_IDX_RMW_I64_16_ADD => rmw_i64_16_add,
            HANDLER_IDX_RMW_I64_32_ADD => rmw_i64_32_add,
            HANDLER_IDX_RMW_I32_SUB => rmw_i32_sub,
            HANDLER_IDX_RMW_I32_8_SUB => rmw_i32_8_sub,
            HANDLER_IDX_RMW_I32_16_SUB => rmw_i32_16_sub,
            HANDLER_IDX_RMW_I64_SUB => rmw_i64_sub,
            HANDLER_IDX_RMW_I64_8_SUB => rmw_i64_8_sub,
            HANDLER_IDX_RMW_I64_16_SUB => rmw_i64_16_sub,
            HANDLER_IDX_RMW_I64_32_SUB => rmw_i64_32_sub,
            HANDLER_IDX_RMW_I32_AND => rmw_i32_and,
            HANDLER_IDX_RMW_I32_8_AND => rmw_i32_8_and,
            HANDLER_IDX_RMW_I32_16_AND => rmw_i32_16_and,
            HANDLER_IDX_RMW_I64_AND => rmw_i64_and,
            HANDLER_IDX_RMW_I64_8_AND => rmw_i64_8_and,
            HANDLER_IDX_RMW_I64_16_AND => rmw_i64_16_and,
            HANDLER_IDX_RMW_I64_32_AND => rmw_i64_32_and,
            HANDLER_IDX_RMW_I32_OR => rmw_i32_or,
            HANDLER_IDX_RMW_I32_8_OR => rmw_i32_8_or,
            HANDLER_IDX_RMW_I32_16_OR => rmw_i32_16_or,
            HANDLER_IDX_RMW_I64_OR => rmw_i64_or,
            HANDLER_IDX_RMW_I64_8_OR => rmw_i64_8_or,
            HANDLER_IDX_RMW_I64_16_OR => rmw_i64_16_or,
            HANDLER_IDX_RMW_I64_32_OR => rmw_i64_32_or,
            HANDLER_IDX_RMW_I32_XOR => rmw_i32_xor,
            HANDLER_IDX_RMW_I32_8_XOR => rmw_i32_8_xor,
            HANDLER_IDX_RMW_I32_16_XOR => rmw_i32_16_xor,
            HANDLER_IDX_RMW_I64_XOR => rmw_i64_xor,
            HANDLER_IDX_RMW_I64_8_XOR => rmw_i64_8_xor,
            HANDLER_IDX_RMW_I64_16_XOR => rmw_i64_16_xor,
            HANDLER_IDX_RMW_I64_32_XOR => rmw_i64_32_xor,
            HANDLER_IDX_RMW_I32_XCHG => rmw_i32_xchg,
            HANDLER_IDX_RMW_I32_8_XCHG => rmw_i32_8_xchg,
            HANDLER_IDX_RMW_I32_16_XCHG => rmw_i32_16_xchg,
            HANDLER_IDX_RMW_I64_XCHG => rmw_i64_xchg,
            HANDLER_IDX_RMW_I64_8_XCHG => rmw_i64_8_xchg,
            HANDLER_IDX_RMW_I64_16_XCHG => rmw_i64_16_xchg,
            HANDLER_IDX_RMW_I64_32_XCHG => rmw_i64_32_xchg,
            _ => invalid,
        },
        ProcessedInstr::AtomicCmpxchgReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_CMPXCHG_I32 => cmpxchg_i32,
            HANDLER_IDX_CMPXCHG_I32_8 => cmpxchg_i32_8,
            HANDLER_IDX_CMPXCHG_I32_16 => cmpxchg_i32_16,
            HANDLER_IDX_CMPXCHG_I64 => cmpxchg_i64,
            HANDLER_IDX_CMPXCHG_I64_8 => cmpxchg_i64_8,
            HANDLER_IDX_CMPXCHG_I64_16 => cmpxchg_i64_16,
            HANDLER_IDX_CMPXCHG_I64_32 => cmpxchg_i64_32,
            _ => invalid,
        },
        ProcessedInstr::AtomicWaitReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_MEMORY_ATOMIC_NOTIFY => memory_atomic_notify,
            HANDLER_IDX_MEMORY_ATOMIC_WAIT32 => memory_atomic_wait32,
            HANDLER_IDX_MEMORY_ATOMIC_WAIT64 => memory_atomic_wait64,
            _ => invalid,
        },
        ProcessedInstr::MemoryOpsReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_ATOMIC_FENCE => atomic_fence,
            HANDLER_IDX_MEMORY_SIZE => mem_size,
            HANDLER_IDX_MEMORY_GROW => mem_grow,
            HANDLER_IDX_MEMORY_COPY => mem_copy,
            HANDLER_IDX_MEMORY_INIT => mem_init,
            HANDLER_IDX_MEMORY_FILL => mem_fill,
            _ => invalid,
        },
        ProcessedInstr::SelectReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_SELECT_I32 => select_i32,
            HANDLER_IDX_SELECT_I64 => select_i64,
            HANDLER_IDX_SELECT_F32 => select_f32,
            HANDLER_IDX_SELECT_F64 => select_f64,
            _ => invalid,
        },
        ProcessedInstr::GlobalGetReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_GLOBAL_GET_I32 => global_get_i32,
            HANDLER_IDX_GLOBAL_GET_I64 => global_get_i64,
            HANDLER_IDX_GLOBAL_GET_F32 => global_get_f32,
            HANDLER_IDX_GLOBAL_GET_F64 => global_get_f64,
            _ => invalid,
        },
        ProcessedInstr::GlobalSetReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_GLOBAL_SET_I32 => global_set_i32,
            HANDLER_IDX_GLOBAL_SET_I64 => global_set_i64,
            HANDLER_IDX_GLOBAL_SET_F32 => global_set_f32,
            HANDLER_IDX_GLOBAL_SET_F64 => global_set_f64,
            _ => invalid,
        },
        ProcessedInstr::RefLocalReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_REF_LOCAL_GET => ref_local_get,
            HANDLER_IDX_REF_LOCAL_SET => ref_local_set,
            _ => invalid,
        },
        ProcessedInstr::TableRefReg { handler_index, .. } => match *handler_index {
            HANDLER_IDX_REF_NULL => ref_null,
            HANDLER_IDX_REF_IS_NULL => ref_is_null,
            HANDLER_IDX_REF_FUNC => ref_func,
            HANDLER_IDX_TABLE_GET => table_get,
            HANDLER_IDX_TABLE_SET => table_set,
            HANDLER_IDX_TABLE_FILL => table_fill,
            _ => invalid,
        },
        ProcessedInstr::DataDropReg { .. } => data_drop,
        ProcessedInstr::CallReg { .. } => call,
        ProcessedInstr::CallIndirectReg { .. } => call_indirect,
        ProcessedInstr::CallWasiReg { .. } => call_wasi,
        ProcessedInstr::ReturnReg { .. } => r#return,
        ProcessedInstr::JumpReg { .. } => jump,
        // BlockReg never survives compaction (Phase 3); trap if one leaks.
        ProcessedInstr::BlockReg { .. } => invalid,
        ProcessedInstr::IfReg { .. } => r#if,
        ProcessedInstr::EndReg {
            is_function_end: false,
            ..
        } => end,
        ProcessedInstr::EndReg {
            is_function_end: true,
            ..
        } => end_func,
        ProcessedInstr::BrReg { .. } => br,
        ProcessedInstr::BrIfReg { .. } => br_if,
        ProcessedInstr::BrTableReg(_) => br_table,
        ProcessedInstr::NopReg => nop,
        ProcessedInstr::UnreachableReg => unreachable,
    }
}
