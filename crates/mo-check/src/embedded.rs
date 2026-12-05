use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddedSource {
    pub path: &'static str,
    pub bytes: &'static [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddedLibrary {
    pub files: &'static [EmbeddedSource],
}

impl EmbeddedLibrary {
    #[must_use]
    pub const fn new(files: &'static [EmbeddedSource]) -> Self {
        Self { files }
    }

    #[must_use]
    pub fn find(&self, rel_path: &str) -> Option<&'static EmbeddedSource> {
        self.files.iter().find(|src| src.path == rel_path)
    }
}

include!(concat!(env!("OUT_DIR"), "/embedded_library.rs"));

pub const DEFAULT_EMBEDDED_LIBRARY: EmbeddedLibrary = EmbeddedLibrary::new(EMBEDDED_LIBRARY_FILES);

#[must_use]
pub const fn default_embedded_library() -> &'static EmbeddedLibrary {
    &DEFAULT_EMBEDDED_LIBRARY
}

#[must_use]
pub fn default_library_root() -> Option<PathBuf> {
    let path = Path::new(DEFAULT_LIBRARY_ROOT);
    if path.exists() {
        Some(path.to_path_buf())
    } else {
        None
    }
}
