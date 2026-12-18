#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod abi;
mod compiler;
mod lower;
mod number;
mod safepoint;
#[cfg(test)]
mod tests;

pub use abi::{JitExit, JitHelperTable, ScalarKind, Trap, UnwindKind, frame_size_bytes};
pub use compiler::{CompiledJitImage, JitError, host_supports_jit};

use cranelift_jit::{BranchProtection, JITMemoryKind, JITMemoryProvider, SystemMemoryProvider};
use cranelift_module::ModuleResult;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

struct Executable(Arc<Mutex<SystemMemoryProvider>>);

impl Executable {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(SystemMemoryProvider::new())))
    }

    fn memory_handle(&self) -> Box<dyn JITMemoryProvider + Send> {
        Box::new(SharedMemoryHandle(Arc::clone(&self.0)))
    }
}

struct SharedMemoryHandle(Arc<Mutex<SystemMemoryProvider>>);

impl JITMemoryProvider for SharedMemoryHandle {
    fn allocate(&mut self, size: usize, align: u64, kind: JITMemoryKind) -> io::Result<*mut u8> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .allocate(size, align, kind)
    }

    #[expect(
        unsafe_code,
        reason = "trait method requires memory-freeing contract; Executable owns memory"
    )]
    unsafe fn free_memory(&mut self) {}

    fn finalize(&mut self, branch_protection: BranchProtection) -> ModuleResult<()> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finalize(branch_protection)
    }
}

impl Drop for Executable {
    #[expect(
        unsafe_code,
        reason = "free the uniquely owned Cranelift memory provider"
    )]
    fn drop(&mut self) {
        let mut provider = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: CompiledJitImage only invokes code during a borrow and drops every JITModule before Executable drops.
        unsafe { provider.free_memory() };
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
    // SAFETY: The compiler emits this exact C signature and keeps Executable alive for the call.
    let entry: Entry<C> = unsafe { std::mem::transmute(address) };
    entry(ctx, helpers, pc, budget)
}
