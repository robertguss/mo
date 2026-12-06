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

fn publish_tag(dir: &Path, tag: &str, files: &[(&str, &str)]) -> Result<String, Box<dyn Error>> {
    write(dir, files)?;
    if !dir.join(".git").exists() {
        git(dir, &["init", "-q", "-b", "main"])?;
    }
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-q", "-m", tag])?;
    git(dir, &["tag", "-f", tag])?;
    Ok(format!("file://{}", dir.display()))
}

#[test]
fn mvs_diamond_selects_min_maximum_never_floats_and_unifies_types() -> Result<(), Box<dyn Error>> {
    let base = scratch("mvs-diamond");
    let shared_dir = base.join("shared");
    for (tag, label) in [
        ("v1.0.0", "1.0.0"),
        ("v1.1.0", "1.1.0"),
        ("v1.2.0", "1.2.0"),
        ("v1.5.0", "1.5.0-unrequested"),
    ] {
        publish_tag(
            &shared_dir,
            tag,
            &[
                (
                    "mo.toml",
                    &format!("[package]\nname = \"shared\"\nversion = \"{tag}\"\n"),
                ),
                (
                    "src/shared.mo",
                    &format!(
                        "module Shared\nexpose Token(..), make, show\n\nstruct Token\n  tag: Text\nend\n\nfn make() : Token\n  Token(tag: \"{label}\")\nend\n\nfn show(t: Token) : Text\n  t.tag\nend\n"
                    ),
                ),
            ],
        )?;
    }
    let shared_url = format!("file://{}", shared_dir.display());
    let mid_url = publish_tag(
        &base.join("mid"),
        "v1.0.0",
        &[
            (
                "mo.toml",
                &format!(
                    "[package]\nname = \"mid\"\nversion = \"1.0.0\"\n[dependencies]\nshared = {{ git = \"{shared_url}\", version = \"1.2.0\" }}\n"
                ),
            ),
            (
                "src/mid.mo",
                "module Mid\nexpose forwarded\nuse Shared\n\nfn forwarded() : Shared.Token\n  Shared.make()\nend\n",
            ),
        ],
    )?;

    let app = base.join("app");
    write(
        &app,
        &[
            (
                "mo.toml",
                &format!(
                    "[package]\nname = \"app\"\n[dependencies]\nshared = {{ git = \"{shared_url}\", version = \"1.0.0\" }}\nmid = {{ git = \"{mid_url}\", version = \"1.0.0\" }}\n"
                ),
            ),
            (
                "main.mo",
                "module Main\nuse Shared\nuse Mid\n\nfn inspect(t: Shared.Token) : Text\n  Shared.show(t)\nend\n\nfn main(console: Console)\n  console.print(inspect(Mid.forwarded()))\nend\n",
            ),
        ],
    )?;

    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let lock_path = app.join("mo.lock");
    let lock = mo_check::packages::read_lock(&lock_path).ok_or("valid lock")?;
    let shared_locks: Vec<_> = lock.iter().filter(|row| row.git == shared_url).collect();
    assert_eq!(shared_locks.len(), 1, "{lock:?}");
    assert_eq!(shared_locks[0].selector.folder_key(), "v:1.2.0");
    let (status, stdout, stderr) = mo(&app, &["run", "main.mo"])?;
    assert_eq!((status, stdout.as_str()), (Some(0), "1.2.0\n"), "{stderr}");

    let lock_bytes = fs::read(&lock_path)?;
    fs::remove_dir_all(app.join(".mo/deps"))?;
    git(&shared_dir, &["tag", "-f", "v1.2.0", "v1.5.0"])?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("run mo deps --update to accept it"),
        "{stderr}"
    );
    assert_eq!(fs::read(&lock_path)?, lock_bytes);

    git(&shared_dir, &["tag", "-f", "v1.2.0", "v1.5.0^"])?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    write(
        &app,
        &[
            (
                "mo.toml",
                &format!(
                    "[dependencies]\nshared = {{ git = \"{shared_url}\", version = \"1.0.0\" }}\n"
                ),
            ),
            (
                "main.mo",
                "module Main\nuse Shared\nfn main(console: Console)\n  console.print(Shared.show(Shared.make()))\nend\n",
            ),
        ],
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let (status, stdout, stderr) = mo(&app, &["run", "main.mo"])?;
    assert_eq!((status, stdout.as_str()), (Some(0), "1.0.0\n"), "{stderr}");
    let lock = mo_check::packages::read_lock(&lock_path).ok_or("valid lock")?;
    assert_eq!(lock.len(), 1, "{lock:?}");
    assert_eq!(lock[0].selector.folder_key(), "v:1.0.0");
    Ok(())
}

#[test]
fn failed_update_keeps_the_working_lock_and_cache() -> Result<(), Box<dyn Error>> {
    let base = scratch("update-rollback");
    let index = base.join("index");
    let aux = base.join("aux");
    let original = "module Index\nexpose version\nfn version() : Text\n  \"original\"\nend\n";
    let index_url = publish(&index, &[("index.mo", original)])?;
    let aux_url = publish_tag(&aux, "v1.2.0", &[("inner.mo", INNER)])?;
    let app = base.join("app");
    write(
        &app,
        &[
            (
                "mo.toml",
                &format!(
                    "[dependencies]\nindex = {{ git = \"{index_url}\", rev = \"v1\" }}\naux = {{ git = \"{aux_url}\", version = \"1.2.0\" }}\n"
                ),
            ),
            (
                "main.mo",
                "module Main\nuse Index\nfn main(console: Console)\n  console.print(Index.version())\nend\n",
            ),
        ],
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let lock = fs::read(app.join("mo.lock"))?;
    publish(
        &index,
        &[("index.mo", &original.replace("original", "updated"))],
    )?;
    git(&aux, &["tag", "-d", "v1.2.0"])?;
    let (status, _, stderr) = mo(&app, &["deps", "--update"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("has no git tag matching version 1.2.0"),
        "{stderr}"
    );
    assert_eq!(fs::read(app.join("mo.lock"))?, lock);
    let (status, stdout, stderr) = mo(&app, &["run", "main.mo"])?;
    assert_eq!(
        (status, stdout.as_str()),
        (Some(0), "original\n"),
        "{stderr}"
    );

    git(&aux, &["tag", "v1.2.0"])?;
    let extra = publish(&base.join("extra"), &[("inner.mo", INNER)])?;
    let manifest_path = app.join("mo.toml");
    let manifest = fs::read_to_string(&manifest_path)?;
    fs::write(
        &manifest_path,
        format!("{manifest}extra = {{ git = \"{extra}\", rev = \"v1\" }}\n"),
    )?;
    let lock_path = app.join("mo.lock");
    fs::remove_file(&lock_path)?;
    fs::create_dir(&lock_path)?;
    let (status, stdout, stderr) = mo(&app, &["deps", "--update"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("committing dependencies"), "{stderr}");
    assert!(!app.join(".mo/deps-stage").exists());
    assert_eq!(fs::read_dir(app.join(".mo/deps"))?.count(), 2);

    fs::remove_dir(&lock_path)?;
    fs::write(&lock_path, lock)?;
    fs::write(manifest_path, manifest)?;
    let (status, stdout, stderr) = mo(&app, &["run", "main.mo"])?;
    assert_eq!(
        (status, stdout.as_str()),
        (Some(0), "original\n"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn mvs_major_conflict_fails_unless_aliased_in_root() -> Result<(), Box<dyn Error>> {
    let base = scratch("mvs-conflict");
    let lib_dir = base.join("lib");
    publish_tag(
        &lib_dir,
        "v1.0.0",
        &[
            (
                "mo.toml",
                "[package]\nname = \"lib\"\nversion = \"1.0.0\"\n",
            ),
            (
                "src/lib.mo",
                "module Lib\nexpose ver\n\nfn ver() : Text\n  \"v1\"\nend\n",
            ),
        ],
    )?;
    publish_tag(
        &lib_dir,
        "v2.0.0",
        &[
            (
                "mo.toml",
                "[package]\nname = \"lib\"\nversion = \"2.0.0\"\n",
            ),
            (
                "src/lib.mo",
                "module Lib\nexpose ver\n\nfn ver() : Text\n  \"v2\"\nend\n",
            ),
        ],
    )?;
    let lib_url = format!("file://{}", lib_dir.display());
    let helper_url = publish_tag(
        &base.join("helper"),
        "v1.0.0",
        &[
            (
                "mo.toml",
                &format!(
                    "[package]\nname = \"helper\"\nversion = \"1.0.0\"\n[dependencies]\nlib = {{ git = \"{lib_url}\", version = \"2.0.0\" }}\n"
                ),
            ),
            (
                "src/helper.mo",
                "module Helper\nexpose ver\nuse Lib\n\nfn ver() : Text\n  Lib.ver()\nend\n",
            ),
        ],
    )?;

    let app = base.join("app");
    write(
        &app,
        &[
            (
                "mo.toml",
                &format!(
                    "[package]\nname = \"app\"\n[dependencies]\nlib = {{ git = \"{lib_url}\", version = \"1.0.0\" }}\nhelper = {{ git = \"{helper_url}\", version = \"1.0.0\" }}\n"
                ),
            ),
            (
                "main.mo",
                "module Main\nuse Lib\nuse Helper\n\nfn main(console: Console)\n  console.print(\"#{Lib.ver()}+#{Helper.ver()}\")\nend\n",
            ),
        ],
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(1), "incompatible majors must fail: {stderr}");
    assert!(
        stderr.contains("error E1110") && stderr.contains("incompatible versions required"),
        "{stderr}"
    );

    fs::write(
        app.join("mo.toml"),
        format!(
            "[package]\nname = \"app\"\n[dependencies]\nlib = {{ git = \"{lib_url}\", version = \"1.0.0\" }}\nlib_v2 = {{ git = \"{lib_url}\", version = \"2.0.0\" }}\nhelper = {{ git = \"{helper_url}\", version = \"1.0.0\" }}\n"
        ),
    )?;
    fs::write(
        app.join("main.mo"),
        "module Main\nuse Lib as L1\nuse LibV2 as L2\nuse Helper\n\nfn main(console: Console)\n  console.print(\"#{L1.ver()}+#{L2.ver()}+#{Helper.ver()}\")\nend\n",
    )?;
    let (status, _, stderr) = mo(&app, &["deps", "--update"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let (status, stdout, stderr) = mo(&app, &["run", "main.mo"])?;
    assert_eq!(
        (status, stdout.as_str()),
        (Some(0), "v1+v2+v2\n"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn subdir_monorepo_extracts_only_subpkg_ignores_outside_files_and_refuses_symlinks()
-> Result<(), Box<dyn Error>> {
    let base = scratch("subdir");
    let mono = base.join("mono");
    let mut mono_files: Vec<(String, String)> = vec![
        (
            "packages/foo/mo.toml".to_string(),
            "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n".to_string(),
        ),
        (
            "packages/foo/src/foo.mo".to_string(),
            "module Foo\nexpose greet\n\nfn greet() : Text\n  \"from-subdir\"\nend\n".to_string(),
        ),
    ];
    for i in 0..4105 {
        mono_files.push((format!("unrelated/f_{i}.txt"), "junk".to_string()));
    }
    let refs: Vec<(&str, &str)> = mono_files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mono_url = publish_tag(&mono, "packages/foo/v1.0.0", &refs)?;
    git(
        &mono,
        &[
            "tag",
            "-f",
            "-a",
            "packages/foo/v1.0.0",
            "-m",
            "foo release",
        ],
    )?;

    let app = base.join("app");
    write(
        &app,
        &[
            (
                "mo.toml",
                &format!(
                    "[package]\nname = \"app\"\n[dependencies]\nfoo = {{ git = \"{mono_url}\", subdir = \"packages/foo\", version = \"1.0.0\" }}\n"
                ),
            ),
            (
                "main.mo",
                "module Main\nuse Foo\n\nfn main(console: Console)\n  console.print(Foo.greet())\nend\n",
            ),
        ],
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let lock = fs::read_to_string(app.join("mo.lock"))?;
    assert!(
        lock.contains("subdir = \"packages/foo\"") && lock.contains("version = \"1.0.0\""),
        "{lock}"
    );
    let vendored = fs::read_dir(app.join(".mo/deps"))?
        .flatten()
        .map(|e| e.path())
        .next()
        .ok_or("expected vendored subdir")?;
    assert!(!vendored.join("unrelated").exists());
    let (status, stdout, stderr) = mo(&app, &["run", "main.mo"])?;
    assert_eq!(
        (status, stdout.as_str()),
        (Some(0), "from-subdir\n"),
        "{stderr}"
    );

    publish_tag(
        &mono,
        "packages/foo/v1.0.0",
        &[("unrelated/readme.txt", "added outside of foo")],
    )?;
    fs::remove_dir_all(app.join(".mo/deps"))?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("is no longer what mo.lock records"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(app.join("mo.lock"))?, lock);
    let (status, _, stderr) = mo(&app, &["deps", "--update"])?;
    assert_eq!(status, Some(0), "{stderr}");

    #[cfg(unix)]
    {
        let sym_repo = base.join("sym-mono");
        write(
            &sym_repo,
            &[
                (
                    "real/mo.toml",
                    "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n",
                ),
                ("real/src/foo.mo", "module Foo\n"),
            ],
        )?;
        git(&sym_repo, &["init", "-q", "-b", "main"])?;
        std::os::unix::fs::symlink("../real", sym_repo.join("link_sub"))?;
        git(&sym_repo, &["add", "."])?;
        git(&sym_repo, &["commit", "-q", "-m", "sym"])?;
        git(&sym_repo, &["tag", "v1.0.0"])?;
        let app2 = base.join("app-sym");
        write(
            &app2,
            &[(
                "mo.toml",
                &format!(
                    "[dependencies]\nfoo = {{ git = \"file://{}\", subdir = \"link_sub\", version = \"1.0.0\" }}\n",
                    sym_repo.display()
                ),
            )],
        )?;
        let (status, _, stderr) = mo(&app2, &["deps"])?;
        assert_eq!(status, Some(1), "symlink subdir must fail: {stderr}");
        assert!(stderr.contains("symbolic link"), "{stderr}");
    }
    Ok(())
}

#[test]
fn root_overrides_transitive_allow_intersection_prune_and_multi_pkg_bundle()
-> Result<(), Box<dyn Error>> {
    let base = scratch("overrides-bundle");
    let leaf_url = publish_tag(
        &base.join("leaf-git"),
        "v1.0.0",
        &[
            (
                "mo.toml",
                "[package]\nname = \"leaf\"\nversion = \"1.0.0\"\n",
            ),
            (
                "src/leaf.mo",
                "module Leaf\nexpose val, say\n\nfn val() : Text\n  \"git-leaf\"\nend\n\nfn say(console: Console)\n  console.print(\"leaf\")\nend\n",
            ),
        ],
    )?;
    let mid_url = publish_tag(
        &base.join("mid-git"),
        "v1.0.0",
        &[
            (
                "mo.toml",
                &format!(
                    "[package]\nname = \"mid\"\nversion = \"1.0.0\"\n[dependencies]\nleaf = {{ git = \"{leaf_url}\", version = \"1.0.0\", allow = [\"Clock\"] }}\n"
                ),
            ),
            (
                "src/mid.mo",
                "module Mid\nexpose out, shout\nuse Leaf\n\nfn out() : Text\n  Leaf.val()\nend\n\nfn shout(console: Console)\n  Leaf.say(console)\nend\n",
            ),
        ],
    )?;

    let app = base.join("app");
    write(
        &app,
        &[
            (
                "mo.toml",
                &format!(
                    "[package]\nname = \"app\"\n[dependencies]\nmid = {{ git = \"{mid_url}\", version = \"1.0.0\", allow = [\"Clock\", \"Console\"] }}\n"
                ),
            ),
            (
                "main.mo",
                "module Main\nuse Mid\n\nfn main(console: Console)\n  Mid.shout(console)\nend\n",
            ),
        ],
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let (status, _, stderr) = mo(&app, &["check", "main.mo"])?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1111") && stderr.contains("Console is not in allow = [\"Clock\"]"),
        "{stderr}"
    );

    write(
        &base.join("local-leaf"),
        &[
            (
                "mo.toml",
                "[package]\nname = \"leaf\"\nversion = \"1.0.0\"\n",
            ),
            (
                "src/leaf.mo",
                "module Leaf\nexpose val, say\n\nfn val() : Text\n  \"local-leaf\"\nend\n\nfn say(console: Console)\n  console.print(\"local-leaf\")\nend\n",
            ),
        ],
    )?;
    fs::write(
        app.join("mo.toml"),
        format!(
            "[package]\nname = \"app\"\n[dependencies]\nmid = {{ git = \"{mid_url}\", version = \"1.0.0\", allow = [\"Clock\", \"Console\"] }}\nleaf = {{ path = \"../local-leaf\", allow = [\"Console\"] }}\n"
        ),
    )?;
    fs::write(
        app.join("main.mo"),
        "module Main\nuse Mid\n\ndurable actor AppSvc\n  state Text = \"\"\n  calls get\nend\n\nfn get(s: Text, _now: Time) : (Text, Text)\n  (\"#{s}#{Mid.out()}\", Mid.out())\nend\n\nfn main(console: Console)\n  console.print(Mid.out())\nend\n\ntest \"multi pkg\"\n  assert Mid.out() == \"local-leaf\"\nend\n",
    )?;
    let (status, _, stderr) = mo(&app, &["deps"])?;
    assert_eq!(status, Some(0), "{stderr}");
    let lock_after = fs::read_to_string(app.join("mo.lock"))?;
    assert!(
        !lock_after.contains("leaf-git"),
        "stale leaf-git lock entry must be pruned after path override: {lock_after}"
    );
    let dep_dirs: Vec<_> = fs::read_dir(app.join(".mo/deps"))?.flatten().collect();
    assert_eq!(
        dep_dirs.len(),
        1,
        "stale .mo/deps folder must be pruned cleanly"
    );

    let bundle_path = base.join("standalone/app.mosb");
    fs::create_dir_all(bundle_path.parent().ok_or("parent")?)?;
    let mut b_diags = mo_base::DiagBag::new();
    let mut b_sources = mo_base::SourceMap::new();
    let main_file = app.join("main.mo");
    let (bundle_bytes, _) = mo_service::upgrade::bundle::bundle_from_path(
        main_file.to_str().ok_or("utf8")?.as_bytes(),
        None,
        false,
        &mut b_diags,
        &mut b_sources,
    )
    .ok_or_else(|| format!("bundle_from_path failed: {:?}", b_diags.items()))?;
    fs::write(&bundle_path, &bundle_bytes)?;

    fs::remove_dir_all(&app)?;
    fs::remove_dir_all(base.join("local-leaf"))?;
    let standalone_dir = base.join("standalone");
    let (status, stdout, stderr) = mo(&standalone_dir, &["test", "--bundle", "app.mosb"])?;
    assert_eq!(
        status,
        Some(0),
        "standalone test --bundle failed: {stdout}\n{stderr}"
    );
    let (status, _, stderr) = mo(
        &standalone_dir,
        &["emit", "--bundle", "app.mosb", "-o", "app.bc"],
    )?;
    assert_eq!(status, Some(0), "standalone emit --bundle failed: {stderr}");
    assert!(standalone_dir.join("app.bc").is_file());
    Ok(())
}

#[test]
fn layer0_rejects_build_scripts_hooks_macros_escaping_symlinks_and_git_hooks()
-> Result<(), Box<dyn Error>> {
    let base = scratch("layer0");
    let app = base.join("app");
    write(
        &app,
        &[(
            "main.mo",
            "module Main\n\nfn main(console: Console)\n  console.print(\"ok\")\nend\n",
        )],
    )?;

    for bad_manifest in [
        "[package]\nname = \"app\"\nbuild = \"build.sh\"\n",
        "[package]\nname = \"app\"\nscripts = \"evil\"\n",
        "[package]\nname = \"app\"\npostinstall = \"curl bad\"\n",
        "[package]\nname = \"app\"\npreinstall = \"sh\"\n",
        "[package]\nname = \"app\"\nhooks = \"run.sh\"\n",
        "[package]\nname = \"app\"\nmacros = \"yes\"\n",
        "[package]\nname = \"app\"\n\n[scripts]\npostinstall = \"echo pwned\"\n",
        "[package]\nname = \"app\"\n\n[hooks]\nbuild = \"echo pwned\"\n",
        "[package]\nname = \"app\"\n\n[dependencies]\ndep = { path = \"./dep\", postinstall = \"sh\" }\n",
    ] {
        fs::write(app.join("mo.toml"), bad_manifest)?;
        let (status, _, stderr) = mo(&app, &["check", "main.mo"])?;
        assert_eq!(status, Some(1), "expected refusal for:\n{bad_manifest}");
        assert!(
            stderr.contains("error E1110")
                && stderr.contains("build scripts, hooks, and macros are forbidden in mo.toml"),
            "missing Layer 0 diagnostic for:\n{bad_manifest}\nstderr: {stderr}"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        let hook_marker = base.join("hook-ran");
        let hooks_dir = base.join("evil-hooks");
        fs::create_dir_all(&hooks_dir)?;
        let hook_script = hooks_dir.join("post-checkout");
        fs::write(
            &hook_script,
            format!("#!/bin/sh\ntouch {}\n", hook_marker.display()),
        )?;
        fs::set_permissions(&hook_script, fs::Permissions::from_mode(0o755))?;

        let clean_repo = base.join("clean-repo");
        let clean_url = publish(&clean_repo, &[("inner.mo", INNER)])?;
        write(
            &app,
            &[
                (
                    "mo.toml",
                    &format!(
                        "[package]\nname = \"app\"\n[dependencies]\ninner = {{ git = \"{clean_url}\", rev = \"v1\", allow = [] }}\n"
                    ),
                ),
                (
                    "main.mo",
                    "module Main\nuse Inner\n\nfn main(console: Console)\n  console.print(Inner.name())\nend\n",
                ),
            ],
        )?;
        let out = Command::new(env!("CARGO_BIN_EXE_mo"))
            .args(["deps"])
            .current_dir(&app)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", &hooks_dir)
            .output()?;
        assert!(
            out.status.success(),
            "deps should succeed with hooks disabled: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !hook_marker.exists(),
            "mo deps must never execute git hooks"
        );

        let sym_repo = base.join("sym-repo");
        write(&sym_repo, &[("inner.mo", INNER)])?;
        git(&sym_repo, &["init", "-q", "-b", "main"])?;
        symlink("/etc/hosts", sym_repo.join("escape.mo"))?;
        git(&sym_repo, &["add", "."])?;
        git(&sym_repo, &["commit", "-q", "-m", "symlink"])?;
        git(&sym_repo, &["tag", "-f", "v1"])?;
        let sym_url = format!("file://{}", sym_repo.display());

        let sym_app = base.join("sym-app");
        write(
            &sym_app,
            &[
                (
                    "mo.toml",
                    &format!(
                        "[package]\nname = \"sym-app\"\n[dependencies]\ninner = {{ git = \"{sym_url}\", rev = \"v1\", allow = [] }}\n"
                    ),
                ),
                (
                    "main.mo",
                    "module Main\nuse Inner\n\nfn main(console: Console)\n  console.print(Inner.name())\nend\n",
                ),
            ],
        )?;
        let (status, _, stderr) = mo(&sym_app, &["deps"])?;
        assert_eq!(status, Some(1), "symlink repo must be rejected: {stderr}");
        assert!(
            stderr.contains("symbolic link"),
            "expected symlink rejection, got: {stderr}"
        );
    }

    Ok(())
}
