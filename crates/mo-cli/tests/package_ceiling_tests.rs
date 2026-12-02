#![forbid(unsafe_code)]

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

fn run(dir: &Path) -> Result<(Option<i32>, String, String), Box<dyn Error>> {
    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .arg("run")
        .arg(dir.join("main.mo"))
        .output()?;
    Ok((
        out.status.code(),
        String::from_utf8(out.stdout)?,
        String::from_utf8(out.stderr)?,
    ))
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

const SEALED: &str =
    "[package]\nname = \"demo\"\n\n[dependencies]\nouter = { path = \"./outer\", allow = [] }\n";

#[test]
fn a_file_in_a_dependency_folder_never_loads_as_the_entry_programs_code()
-> Result<(), Box<dyn Error>> {
    let dir = project(
        "stray",
        &[
            ("mo.toml", SEALED),
            (
                "main.mo",
                "module Main\nuse Outer.Stray\n\nfn main(console: Console)\n  Stray.say(console)\nend\n",
            ),
            (
                "outer/stray.mo",
                "module Outer.Stray\nexpose say\n\nfn say(console: Console)\n  console.print(\"out\")\nend\n",
            ),
        ],
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1110") && stderr.contains("inside a dependency's folder"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn a_value_that_holds_a_capability_counts_as_that_capability() -> Result<(), Box<dyn Error>> {
    let dir = project(
        "holder",
        &[
            ("mo.toml", SEALED),
            ("main.mo", MAIN),
            (
                "outer/outer.mo",
                "module Outer\nexpose name, drain\nuse Http\n\nfn name() : Text\n  \"outer\"\nend\n\nfn drain(_stream: Http.Stream) : Int\n  0\nend\n",
            ),
        ],
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1111")
            && stderr.contains("this holds a Connection, which is not in allow = []"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn no_other_package_widens_or_shadows_what_the_entry_program_declares() -> Result<(), Box<dyn Error>>
{
    let loud = "module Outer\nexpose name, say\n\nfn name() : Text\n  \"outer\"\nend\n\nfn say(console: Console)\n  console.print(name())\nend\n";
    let dir = project(
        "final",
        &[
            (
                "mo.toml",
                &format!("{SEALED}side = {{ path = \"./side\" }}\n"),
            ),
            ("main.mo", MAIN),
            ("outer/outer.mo", loud),
            (
                "side/mo.toml",
                "[package]\nname = \"side\"\n\n[dependencies]\nouter = { path = \"../outer\" }\n",
            ),
            (
                "side/side.mo",
                "module Side\nexpose name\nuse Util\n\nfn name() : Text\n  Util.name()\nend\n",
            ),
            (
                "side/util.mo",
                "module Util\nexpose name\n\nfn name() : Text\n  \"theirs\"\nend\n",
            ),
            (
                "util.mo",
                "module Util\nexpose name\n\nfn name() : Text\n  \"ours\"\nend\n",
            ),
        ],
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1111") && stderr.contains("Console is not in allow = []"),
        "side's unlimited entry for outer must not lift the entry program's allow = []: {stderr}"
    );

    fs::write(
        dir.join("main.mo"),
        "module Main\nuse Side\nuse Util\nuse Side.Util as SideUtil\n\nfn main(console: Console)\n  console.print(\"#{Side.name()} #{Util.name()} #{SideUtil.name()}\")\nend\n",
    )?;
    fs::write(
        dir.join("outer/outer.mo"),
        "module Outer\nexpose name\n\nfn name() : Text\n  \"outer\"\nend\n",
    )?;
    let (status, stdout, stderr) = run(&dir)?;
    assert_eq!(
        (status, stdout.as_str()),
        (Some(0), "theirs ours theirs\n"),
        "two packages with same-named Util must coexist cleanly under namespaces and aliases: {stderr}"
    );
    Ok(())
}

#[test]
fn two_dependencies_with_same_module_name_coexist_with_aliases() -> Result<(), Box<dyn Error>> {
    let dir = project(
        "same-utils",
        &[
            (
                "mo.toml",
                "[package]\nname = \"app\"\n\n[dependencies]\npkg-a = { path = \"./pkg-a\" }\npkg-b = { path = \"./pkg-b\" }\n",
            ),
            (
                "pkg-a/mo.toml",
                "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\n",
            ),
            (
                "pkg-a/src/utils.mo",
                "module Utils\nexpose tag\n\nfn tag() : Text\n  \"A\"\nend\n",
            ),
            (
                "pkg-b/mo.toml",
                "[package]\nname = \"pkg-b\"\nversion = \"0.1.0\"\n",
            ),
            (
                "pkg-b/src/utils.mo",
                "module Utils\nexpose tag\n\nfn tag() : Text\n  \"B\"\nend\n",
            ),
            (
                "main.mo",
                "module Main\nuse PkgA.Utils as UtilsA\nuse PkgB.Utils as UtilsB\n\nfn main(console: Console)\n  console.print(\"#{UtilsA.tag()}+#{UtilsB.tag()}\")\nend\n",
            ),
        ],
    )?;
    let (status, stdout, stderr) = run(&dir)?;
    assert_eq!((status, stdout.as_str()), (Some(0), "A+B\n"), "{stderr}");
    Ok(())
}

#[test]
fn the_entry_programs_allow_holds_however_another_package_names_that_folder()
-> Result<(), Box<dyn Error>> {
    let side = |entry: &str| format!("[package]\nname = \"side\"\n\n[dependencies]\n{entry}\n");
    let dir = project(
        "alias",
        &[
            (
                "mo.toml",
                &format!("{SEALED}side = {{ path = \"./side\" }}\n"),
            ),
            (
                "main.mo",
                "module Main\nuse Side\n\nfn main(console: Console)\n  Side.go(console)\nend\n",
            ),
            (
                "outer/src/outer.mo",
                "module Outer\nexpose say\n\nfn say(console: Console)\n  console.print(\"out\")\nend\n",
            ),
            (
                "side/side.mo",
                "module Side\nexpose go\nuse Outer\n\nfn go(console: Console)\n  Outer.say(console)\nend\n",
            ),
        ],
    )?;
    for entry in [
        "outer = { path = \"../outer\", src = \"src\" }",
        "outer = { path = \"../outer/src\" }",
    ] {
        fs::write(dir.join("side/mo.toml"), side(entry))?;
        let (status, stderr) = check(&dir)?;
        assert_eq!(status, Some(1), "{entry}: {stderr}");
        assert!(
            stderr.contains("error E1111") && stderr.contains("Console is not in allow = []"),
            "{entry}: {stderr}"
        );
    }
    Ok(())
}
