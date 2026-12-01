#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn scratch(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-git-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn write(dir: &Path, files: &[(&str, &str)]) -> Result<(), Box<dyn Error>> {
    for (path, text) in files {
        let file = dir.join(path);
        fs::create_dir_all(file.parent().ok_or("parent")?)?;
        fs::write(file, text)?;
    }
    Ok(())
}

fn git(dir: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=mo", "-c", "user.email=mo@example.com"])
        .args(arguments)
        .output()?;
    match out.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&out.stderr).into_owned().into()),
    }
}

fn publish(dir: &Path, files: &[(&str, &str)]) -> Result<String, Box<dyn Error>> {
    write(dir, files)?;
    if !dir.join(".git").exists() {
        git(dir, &["init", "-q", "-b", "main"])?;
    }
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-q", "-m", "publish"])?;
    git(dir, &["tag", "-f", "v1"])?;
    Ok(format!("file://{}", dir.display()))
}

fn mo(dir: &Path, arguments: &[&str]) -> Result<(Option<i32>, String, String), Box<dyn Error>> {
    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(arguments)
        .current_dir(dir)
        .output()?;
    Ok((
        out.status.code(),
        String::from_utf8(out.stdout)?,
        String::from_utf8(out.stderr)?,
    ))
}

const MAIN: &str =
    "module Main\nuse Outer\n\nfn main(console: Console)\n  console.print(Outer.name())\nend\n";
const INNER: &str = "module Inner\nexpose name\n\nfn name() : Text\n  \"inner\"\nend\n";
const OUTER: &str =
    "module Outer\nexpose name\nuse Inner\n\nfn name() : Text\n  \"outer+#{Inner.name()}\"\nend\n";

#[test]
fn mo_deps_fetches_locks_and_refuses_what_changed() -> Result<(), Box<dyn Error>> {
    let base = scratch("flow");
    let inner = publish(&base.join("inner"), &[("inner.mo", INNER)])?;
    let outer_manifest = format!("[dependencies]\ninner = {{ git = \"{inner}\", rev = \"v1\" }}\n");
    let outer = publish(
        &base.join("outer"),
        &[("outer.mo", OUTER), ("mo.toml", &outer_manifest)],
    )?;
    let app = base.join("app");
    let manifest = format!(
        "[package]\nname = \"app\"\n\n[dependencies]\nouter = {{ git = \"{outer}\", rev = \"v1\", allow = [] }}\n"
    );
    write(&app, &[("mo.toml", &manifest), ("main.mo", MAIN)])?;

    let (status, _, stderr) = mo(&app, &["check", "main.mo"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("has not been fetched; run mo deps"),
        "{stderr}"
    );

    let (status, stdout, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(
        stdout.lines().count(),
        2,
        "outer and the inner it brings in: {stdout}"
    );
    let lock = fs::read_to_string(app.join("mo.lock"))?;
    let (status, stdout, stderr) = mo(&app, &["run", "main.mo"])?;
    assert_eq!(
        (status, stdout.as_str()),
        (Some(0), "outer+inner\n"),
        "{stderr}"
    );

    fs::remove_dir_all(app.join(".mo"))?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(
        fs::read_to_string(app.join("mo.lock"))?,
        lock,
        "a second fetch is the same bytes"
    );

    let vendored = fs::read_dir(app.join(".mo/deps"))?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.join("outer.mo").exists())
        .ok_or("outer is vendored")?;
    fs::write(
        vendored.join("outer.mo"),
        OUTER.replace("fn name() : Text", "fn name() : Text\n  # edited"),
    )?;
    let (status, _, stderr) = mo(&app, &["check", "main.mo"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(stderr.contains("no longer matches mo.lock"), "{stderr}");

    publish(
        &base.join("outer"),
        &[(
            "outer.mo",
            "module Outer\nexpose name\n\nfn name() : Text\n  \"moved\"\nend\n\nfn say(console: Console)\n  console.print(name())\nend\n",
        )],
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(
        status,
        Some(1),
        "a moved tag is not taken silently: {stderr}"
    );
    assert!(
        stderr.contains("run mo deps --update to accept it"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(app.join("mo.lock"))?, lock);

    let (status, _, stderr) = mo(&app, &["deps", "--update"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let (status, _, stderr) = mo(&app, &["check", "main.mo"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1111") && stderr.contains("Console is not in allow = []"),
        "a fetched package is held to its allow like any other: {stderr}"
    );
    Ok(())
}

#[test]
fn a_fetched_package_stays_in_its_folder_and_git_runs_no_helper() -> Result<(), Box<dyn Error>> {
    let base = scratch("confine");
    write(&base.join("secret"), &[("inner.mo", INNER)])?;
    let outer = publish(
        &base.join("outer"),
        &[
            ("outer.mo", OUTER),
            (
                "mo.toml",
                "[dependencies]\ninner = { path = \"../../../../secret\" }\n",
            ),
        ],
    )?;
    let app = base.join("app");
    let manifest =
        |git: &str| format!("[dependencies]\nouter = {{ git = \"{git}\", rev = \"v1\" }}\n");
    write(&app, &[("mo.toml", &manifest(&outer)), ("main.mo", MAIN)])?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(stderr.contains("leaves that package's folder"), "{stderr}");

    fs::write(
        app.join("mo.toml"),
        manifest(&format!("ext::sh -c touch% {}/ran", base.display())),
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(stderr.contains("https://, ssh:// or file://"), "{stderr}");
    assert!(!base.join("ran").exists());
    Ok(())
}

#[test]
fn the_entry_programs_allow_follows_the_same_files_under_another_rev() -> Result<(), Box<dyn Error>>
{
    let base = scratch("alias");
    let loud = "module Outer\nexpose name, say\n\nfn name() : Text\n  \"outer\"\nend\n\nfn say(console: Console)\n  console.print(name())\nend\n";
    let outer = publish(&base.join("outer"), &[("outer.mo", loud)])?;
    let head = Command::new("git")
        .arg("-C")
        .arg(base.join("outer"))
        .args(["rev-parse", "HEAD"])
        .output()?;
    let commit = String::from_utf8(head.stdout)?;
    let app = base.join("app");
    write(
        &app,
        &[
            (
                "mo.toml",
                &format!(
                    "[dependencies]\nouter = {{ git = \"{outer}\", rev = \"v1\", allow = [] }}\nside = {{ path = \"./side\" }}\n"
                ),
            ),
            (
                "main.mo",
                "module Main\nuse Side\n\nfn main(console: Console)\n  Side.go(console)\nend\n",
            ),
            (
                "side/mo.toml",
                &format!(
                    "[dependencies]\nouter = {{ git = \"{outer}\", rev = \"{}\" }}\n",
                    commit.trim()
                ),
            ),
            (
                "side/side.mo",
                "module Side\nexpose go\nuse Outer\n\nfn go(console: Console)\n  Outer.say(console)\nend\n",
            ),
        ],
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let (status, _, stderr) = mo(&app, &["check", "main.mo"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1111") && stderr.contains("Console is not in allow = []"),
        "{stderr}"
    );
    Ok(())
}
