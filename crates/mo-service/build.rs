#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.clone());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_default());

    let version_path = repo_root.join("crates/mo-def/defs/version.def");
    println!("cargo:rerun-if-changed={}", version_path.display());
    let version_src = fs::read_to_string(&version_path)?;
    let mo_version = version_src
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix("#define MO_VERSION")?.trim();
            rest.strip_prefix('"')?.strip_suffix('"')
        })
        .ok_or("crates/mo-def/defs/version.def missing #define MO_VERSION \"...\"")?;

    let target = env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let label = format!("mo {mo_version}; rust {target} {profile}");
    let code = format!("pub const MO_BUILD_LABEL: &str = {label:?};\n");

    let out_path = out_dir.join("build_label.rs");
    let existing = fs::read(&out_path).ok();
    if existing.as_deref() != Some(code.as_bytes()) {
        fs::write(&out_path, code.as_bytes())?;
    }
    Ok(())
}
