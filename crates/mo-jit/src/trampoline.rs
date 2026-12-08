#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod abi;
mod compiler;
mod lower;
mod number;
mod safepoint;

pub use abi::{JitExit, JitHelperTable, ScalarKind, Trap, UnwindKind, frame_size_bytes};
pub use compiler::{CompiledJitImage, JitError, host_supports_jit};

use cranelift_jit::JITModule;
use std::sync::Mutex;

struct Executable(Mutex<Option<JITModule>>);

impl Drop for Executable {
    #[expect(unsafe_code, reason = "free the uniquely owned Cranelift module")]
    fn drop(&mut self) {
        if let Some(module) = self
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            // SAFETY: The image only invokes its functions during a borrow and exposes no entry pointer.
            unsafe { module.free_memory() };
        }
    }
}

#[expect(unsafe_code, reason = "invoke a finalized Cranelift entry")]
fn call_entry<C>(
    address: usize,
    ctx: &mut C,
    helpers: &JitHelperTable<C>,
    pc: u32,
    budget: i64,
) -> u32 {
    type Entry<C> = extern "C" fn(&mut C, &JitHelperTable<C>, u32, i64) -> u32;
    let address = std::ptr::with_exposed_provenance::<u8>(address);
    // SAFETY: The compiler emits this exact C signature and keeps the finalized module alive for the call.
    let entry: Entry<C> = unsafe { std::mem::transmute(address) };
    entry(ctx, helpers, pc, budget)
}
