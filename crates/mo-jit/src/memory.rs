#![forbid(unsafe_code)]

use cranelift_jit::{BranchProtection, JITMemoryKind, JITMemoryProvider, SystemMemoryProvider};
use cranelift_module::ModuleError;
use std::io;

#[derive(Clone, Copy)]
pub(crate) enum SlabKind {
    Executable,
    ReadOnly,
    Writable,
}

impl SlabKind {
    pub(crate) fn from_jit(kind: &JITMemoryKind) -> Self {
        match kind {
            JITMemoryKind::Executable => Self::Executable,
            JITMemoryKind::ReadOnly => Self::ReadOnly,
            JITMemoryKind::Writable => Self::Writable,
        }
    }
}

pub(crate) const fn page_size_bytes() -> usize {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        16_384
    } else {
        4_096
    }
}

const fn round_up_page(bytes: usize) -> usize {
    if bytes == 0 {
        return 0;
    }
    let page = page_size_bytes();
    bytes.saturating_add(page - 1) & !(page - 1)
}

pub(crate) struct MemoryBudget {
    allocated_bytes: usize,
    max_bytes: usize,
    pending_exec: usize,
    pending_ro: usize,
    pending_rw: usize,
}

impl MemoryBudget {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            allocated_bytes: 0,
            max_bytes,
            pending_exec: 0,
            pending_ro: 0,
            pending_rw: 0,
        }
    }

    pub(crate) fn total_bytes(&self) -> usize {
        self.allocated_bytes
            .saturating_add(round_up_page(self.pending_exec))
            .saturating_add(round_up_page(self.pending_ro))
            .saturating_add(round_up_page(self.pending_rw))
    }

    pub(crate) fn can_allocate(&self, size: usize, align: u64, kind: SlabKind) -> bool {
        let delta = Self::aligned_delta(size, align);
        let (exec, ro, rw) = match kind {
            SlabKind::Executable => (
                self.pending_exec.saturating_add(delta),
                self.pending_ro,
                self.pending_rw,
            ),
            SlabKind::ReadOnly => (
                self.pending_exec,
                self.pending_ro.saturating_add(delta),
                self.pending_rw,
            ),
            SlabKind::Writable => (
                self.pending_exec,
                self.pending_ro,
                self.pending_rw.saturating_add(delta),
            ),
        };
        let projected = self
            .allocated_bytes
            .saturating_add(round_up_page(exec))
            .saturating_add(round_up_page(ro))
            .saturating_add(round_up_page(rw));
        projected <= self.max_bytes
    }

    pub(crate) fn record_alloc(&mut self, size: usize, align: u64, kind: SlabKind) {
        let delta = Self::aligned_delta(size, align);
        match kind {
            SlabKind::Executable => self.pending_exec = self.pending_exec.saturating_add(delta),
            SlabKind::ReadOnly => self.pending_ro = self.pending_ro.saturating_add(delta),
            SlabKind::Writable => self.pending_rw = self.pending_rw.saturating_add(delta),
        }
    }

    pub(crate) fn commit_finalize(&mut self) {
        self.allocated_bytes = self.total_bytes();
        self.pending_exec = 0;
        self.pending_ro = 0;
        self.pending_rw = 0;
    }

    pub(crate) fn allocate_checked(
        &mut self,
        provider: &mut SystemMemoryProvider,
        size: usize,
        align: u64,
        kind: JITMemoryKind,
    ) -> io::Result<*mut u8> {
        let slab = SlabKind::from_jit(&kind);
        if !self.can_allocate(size, align, slab) {
            return Err(io::Error::other("JIT memory budget exceeded"));
        }
        let ptr = provider.allocate(size, align, kind)?;
        self.record_alloc(size, align, slab);
        Ok(ptr)
    }

    pub(crate) fn finalize_checked(
        &mut self,
        provider: &mut SystemMemoryProvider,
        branch_protection: BranchProtection,
    ) -> Result<(), Box<ModuleError>> {
        provider.finalize(branch_protection).map_err(Box::new)?;
        self.commit_finalize();
        Ok(())
    }

    fn aligned_delta(size: usize, align: u64) -> usize {
        let pad = usize::try_from(align)
            .unwrap_or(usize::MAX)
            .saturating_sub(1);
        size.saturating_add(pad)
    }
}

pub(crate) struct BoundedProvider {
    pub(crate) provider: SystemMemoryProvider,
    budget: MemoryBudget,
}

impl BoundedProvider {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            provider: SystemMemoryProvider::new(),
            budget: MemoryBudget::new(max_bytes),
        }
    }

    pub(crate) fn total_bytes(&self) -> usize {
        self.budget.total_bytes()
    }

    pub(crate) fn allocate(
        &mut self,
        size: usize,
        align: u64,
        kind: JITMemoryKind,
    ) -> io::Result<*mut u8> {
        self.budget
            .allocate_checked(&mut self.provider, size, align, kind)
    }

    pub(crate) fn finalize(&mut self, bp: BranchProtection) -> Result<(), Box<ModuleError>> {
        self.budget.finalize_checked(&mut self.provider, bp)
    }
}
