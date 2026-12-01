#![forbid(unsafe_code)]

//! `allow = [...]` on a `mo.toml` dependency is a ceiling on the capabilities that package's
//! code may use (`E1111`), checked through `mo check` on real package folders.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn project(tag: &str, files: &[(&str, &str)]) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-ceiling-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (path, text) in files {
        let file = dir.join(path);
        fs::create_dir_all(file.parent().ok_or("parent")?)?;
        fs::write(file, text)?;
    }
    Ok(dir)
}

fn check(dir: &Path) -> Result<(Option<i32>, String), Box<dyn Error>> {
    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .arg("check")
        .arg(dir.join("main.mo"))
        .output()?;
    Ok((out.status.code(), String::from_utf8(out.stderr)?))
}

const MAIN: &str =
    "module Main\nuse Outer\n\nfn main(console: Console)\n  console.print(Outer.name())\nend\n";

#[test]
fn a_listed_capability_covers_the_handles_only_it_can_open() -> Result<(), Box<dyn Error>> {
    let keeper = "module Outer\nexpose name, keep\n\nfn name() : Text\n  \"outer\"\nend\n\nfn keep(_file: Files.File) : Int\n  0\nend\n";
    let manifest = |allow: &str| {
        format!(
            "[package]\nname = \"demo\"\n\n[dependencies]\nouter = {{ path = \"./outer\", allow = [{allow}] }}\n"
        )
    };
    let dir = project(
        "handle",
        &[
            ("mo.toml", &manifest("\"Files\"")),
            ("main.mo", MAIN),
            ("outer/outer.mo", keeper),
        ],
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(0), "Files covers Files.File: {stderr}");

    fs::write(dir.join("mo.toml"), manifest("\"Clock\", \"ReadFiles\""))?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1111")
            && stderr.contains("Files.File is not in allow = [\"Clock\", \"ReadFiles\"]"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn a_dependency_cannot_grant_its_own_dependency_more_than_it_has() -> Result<(), Box<dyn Error>> {
    let outer = "module Outer\nexpose name\nuse Inner\n\nfn name() : Text\n  Inner.name()\nend\n";
    let inner = "module Inner\nexpose name, say\n\nfn name() : Text\n  \"inner\"\nend\n\nfn say(console: Console)\n  console.print(name())\nend\n";
    let entry = "[package]\nname = \"demo\"\n\n[dependencies]\nouter = { path = \"./outer\", allow = [] }\n";
    let dir = project(
        "chain",
        &[
            ("mo.toml", entry),
            ("main.mo", MAIN),
            ("outer/outer.mo", outer),
            (
                "outer/mo.toml",
                "[package]\nname = \"outer\"\n\n[dependencies]\ninner = { path = \"../inner\", allow = [\"Console\"] }\n",
            ),
            ("inner/inner.mo", inner),
        ],
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1111")
            && stderr.contains("inner.mo")
            && stderr.contains("Console is not in allow = []"),
        "outer has no Console to pass on, whatever its own manifest says: {stderr}"
    );

    fs::write(
        dir.join("mo.toml"),
        format!("{entry}inner = {{ path = \"./inner\", allow = [\"Console\"] }}\n"),
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(
        status,
        Some(0),
        "the entry's own grant to inner stands beside outer's empty one: {stderr}"
    );
    Ok(())
}
