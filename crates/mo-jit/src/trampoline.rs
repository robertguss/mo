#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod abi;
mod compiler;
mod lower;
mod memory;
mod number;
mod safepoint;
#[cfg(test)]
mod tests;

pub use abi::{JitExit, JitHelperTable, ScalarKind, Trap, UnwindKind, frame_size_bytes};
pub use compiler::{CompiledJitImage, JitError, host_supports_jit};

use cranelift_jit::{BranchProtection, JITMemoryKind, JITMemoryProvider};
use cranelift_module::ModuleResult;
use memory::BoundedProvider;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

struct Executable(Arc<Mutex<BoundedProvider>>);

impl Executable {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(BoundedProvider::new(
            mo_def::limits::MO_LIMIT_JIT_CODE_BYTES as usize,
        ))))
    }

    #[cfg(test)]
    fn with_budget(max_bytes: usize) -> Self {
        Self(Arc::new(Mutex::new(BoundedProvider::new(max_bytes))))
    }

    fn allocated_bytes(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .total_bytes()
    }

    fn memory_handle(&self) -> Box<dyn JITMemoryProvider + Send> {
        Box::new(SharedMemoryHandle(Arc::clone(&self.0)))
    }
}

struct SharedMemoryHandle(Arc<Mutex<BoundedProvider>>);

impl JITMemoryProvider for SharedMemoryHandle {
    fn allocate(&mut self, size: usize, align: u64, kind: JITMemoryKind) -> io::Result<*mut u8> {
        let mut g = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        g.allocate(size, align, kind)
    }

    #[expect(unsafe_code, reason = "trait contract; Executable owns memory")]
    unsafe fn free_memory(&mut self) {}

    fn finalize(&mut self, bp: BranchProtection) -> ModuleResult<()> {
        let mut g = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        g.finalize(bp).map_err(|e| *e)
    }
}

impl Drop for Executable {
    #[expect(unsafe_code, reason = "free uniquely owned Cranelift memory")]
    fn drop(&mut self) {
        let mut g = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: CompiledJitImage drops every JITModule before Executable drops.
        unsafe { g.provider.free_memory() };
    }
}

#[expect(unsafe_code, reason = "invoke a finalized Cranelift entry")]
fn call_entry<C>(a: usize, c: &mut C, h: &JitHelperTable<C>, pc: u32, b: i64) -> u32 {
    type Entry<C> = extern "C" fn(&mut C, &JitHelperTable<C>, u32, i64) -> u32;
    // SAFETY: The compiler emits this signature and keeps Executable alive.
    let f: Entry<C> = unsafe { std::mem::transmute(std::ptr::with_exposed_provenance::<u8>(a)) };
    f(c, h, pc, b)
}
