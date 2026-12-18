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
fn bundle_keeps_nested_package_ceilings_and_module_identities() -> Result<(), Box<dyn Error>> {
    use mo_base::{DiagBag, SourceMap};
    use mo_service::upgrade::bundle::{bundle_from_path_opts, check_bundle_program};

    let inner = "module Inner\nexpose greet, own\nfn greet() : Text\n  \"inner\"\nend\nfn own(_clock: Clock) : Int\n  0\nend\n";
    let dir = project(
        "bundle",
        &[
            (
                "mo.toml",
                "[dependencies]\nouter = { path = \"./outer\", src = \"src\", allow = [\"Clock\"] }\ninner = { path = \"./outer/inner\", allow = [\"Clock\"] }\nother = { path = \"./other\" }\n",
            ),
            (
                "lib/main.mo",
                "module Main\nuse Inner as First\nuse Other.Inner as Second\nfn main(console: Console)\n  console.print(\"#{First.greet()}#{Second.greet()}\")\nend\n",
            ),
            (
                "outer/mo.toml",
                "[dependencies]\ninner = { path = \"./inner\" }\n",
            ),
            ("outer/src/unused.mo", "module Unused\n"),
            ("outer/inner/mo.toml", "[package]\nname = \"same\"\n"),
            ("outer/inner/inner.mo", inner),
            ("other/mo.toml", "[package]\nname = \"same\"\n"),
            (
                "other/inner.mo",
                "module Inner\nexpose greet\nfn greet() : Text\n  \"other\"\nend\n",
            ),
        ],
    )?;
    let entry = dir.join("lib/main.mo");
    let path = entry.to_str().ok_or("non-UTF-8 test directory")?.as_bytes();
    let make_bundle = || {
        let mut diags = DiagBag::new();
        bundle_from_path_opts(
            path,
            None,
            false,
            false,
            None,
            &mut diags,
            &mut SourceMap::new(),
        )
        .map(|(bytes, _)| bytes)
        .ok_or_else(|| format!("bundle serialization failed: {:?}", diags.items()))
    };
    let mut disk_diags = DiagBag::new();
    let disk = mo_check::load_program_bytes(
        &mut SourceMap::new(),
        path,
        &mo_check::LoadOptions::default(),
        &mut disk_diags,
    )
    .ok_or_else(|| format!("disk load failed: {:?}", disk_diags.items()))?;
    let mut bundle_diags = DiagBag::new();
    let bundle = check_bundle_program(
        &make_bundle()?,
        None,
        None,
        None,
        None,
        &mut bundle_diags,
        &mut SourceMap::new(),
    )
    .ok_or_else(|| format!("bundle check failed: {:?}", bundle_diags.items()))?;
    let names = |set: &mo_check::load::ModuleSet| {
        set.modules
            .iter()
            .filter(|m| m.is_dependency())
            .map(|m| m.name.clone())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(names(&disk), names(&bundle.program.modules));
    assert_eq!(names(&disk).len(), 2);
    fs::write(
        dir.join("outer/inner/inner.mo"),
        inner.replace("Clock", "Console"),
    )?;
    let mut denied = DiagBag::new();
    assert!(
        check_bundle_program(
            &make_bundle()?,
            None,
            None,
            None,
            None,
            &mut denied,
            &mut SourceMap::new(),
        )
        .is_none()
    );
    assert!(
        denied
            .items()
            .iter()
            .any(|d| d.code == mo_def::ErrorCode::CapabilityCeiling),
        "{:?}",
        denied.items()
    );
    Ok(())
}

#[test]
fn a_listed_capability_covers_the_handles_only_it_can_open() -> Result<(), Box<dyn Error>> {
    let reader = "module Outer\nexpose name, read_one\n\nfn name() : Text\n  \"outer\"\nend\n\nfn read_one(rf: ReadFiles, path: Text) : Result(Bytes, FileError)\n  file = try rf.open(path)\n  _ = try file.size\n  _ = try file.lock_shared\n  bytes = try file.read_at(0, 16)\n  _ = try file.unlock\n  Ok(bytes)\nend\n";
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
            ("outer/outer.mo", reader),
        ],
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(
        status,
        Some(0),
        "Files covers ReadFiles and Files.File: {stderr}"
    );

    fs::write(dir.join("mo.toml"), manifest("\"Clock\", \"ReadFiles\""))?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(
        status,
        Some(0),
        "ReadFiles covers ReadFiles.open + read_at: {stderr}"
    );
    let bc_path = dir.join("read_only.bc");
    let emit_out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["emit", "main.mo", "-o"])
        .arg(&bc_path)
        .current_dir(&dir)
        .output()?;
    assert!(
        emit_out.status.success(),
        "ReadFiles.open + read_at must pass bytecode verifier: {}",
        String::from_utf8_lossy(&emit_out.stderr)
    );

    fs::write(dir.join("mo.toml"), manifest("\"Clock\""))?;
    fs::write(
        dir.join("outer/outer.mo"),
        "module Outer\nexpose name, keep\n\nfn name() : Text\n  \"outer\"\nend\n\nfn keep(_file: Files.File) : Int\n  0\nend\n",
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(1), "{stderr}");
    assert!(
        stderr.contains("error E1111")
            && stderr.contains("Files.File is not in allow = [\"Clock\"]"),
        "{stderr}"
    );

    fs::write(dir.join("mo.toml"), manifest("\"ReadFiles\""))?;
    for (label, stmt) in [
        ("write_at", "file.write_at(0, \"x\".bytes)"),
        ("truncate", "file.truncate(0)"),
        ("sync", "file.sync"),
        ("lock_exclusive", "file.lock_exclusive"),
    ] {
        let mutating = format!(
            "module Outer\nexpose name, mutate\n\nfn name() : Text\n  \"outer\"\nend\n\nfn mutate(file: Files.File) : Result(Unit, FileError)\n  {stmt}\nend\n"
        );
        fs::write(dir.join("outer/outer.mo"), mutating)?;
        let (status, stderr) = check(&dir)?;
        assert_eq!(
            status,
            Some(1),
            "{label} must fail under ReadFiles: {stderr}"
        );
        assert!(
            stderr.contains("error E1111")
                && stderr.contains("Files is not in allow = [\"ReadFiles\"]"),
            "{label}: {stderr}"
        );
    }

    fs::write(dir.join("mo.toml"), manifest("\"Files\""))?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(0), "Files allows lock_exclusive: {stderr}");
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

#[test]
fn omitting_allow_defaults_to_pure_and_rejects_any_capability() -> Result<(), Box<dyn Error>> {
    let dir = project(
        "default-deny",
        &[
            (
                "mo.toml",
                "[package]\nname = \"app\"\n\n[dependencies]\nhelper = { path = \"./helper\" }\n",
            ),
            (
                "main.mo",
                "module Main\nuse Helper\n\nfn main(console: Console, clock: Clock)\n  console.print(Helper.label(clock))\nend\n",
            ),
            (
                "helper/helper.mo",
                "module Helper\nexpose label\n\nfn label(clock: Clock) : Text\n  clock.now.to_text\nend\n",
            ),
        ],
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(
        status,
        Some(1),
        "omitted allow must default to []: {stderr}"
    );
    assert!(
        stderr.contains("error E1111") && stderr.contains("Clock is not in allow = []"),
        "{stderr}"
    );

    fs::write(
        dir.join("helper/helper.mo"),
        "module Helper\nexpose label\n\nfn label() : Text\n  \"pure\"\nend\n",
    )?;
    fs::write(
        dir.join("main.mo"),
        "module Main\nuse Helper\n\nfn main(console: Console)\n  console.print(Helper.label())\nend\n",
    )?;
    let (status, stdout, stderr) = run(&dir)?;
    assert_eq!((status, stdout.as_str()), (Some(0), "pure\n"), "{stderr}");
    Ok(())
}

#[test]
fn transitive_diamond_intersects_ceilings_unless_root_grants() -> Result<(), Box<dyn Error>> {
    let shared_net = "module Shared\nexpose touch\n\nfn touch(_clock: Clock, _net: Network) : Text\n  \"ok\"\nend\n";
    let shared_clock =
        "module Shared\nexpose touch\n\nfn touch(_clock: Clock) : Text\n  \"ok\"\nend\n";
    let dir = project(
        "diamond-intersect",
        &[
            (
                "mo.toml",
                "[package]\nname = \"app\"\n\n[dependencies]\nmid_a = { path = \"./mid_a\", allow = [\"Clock\", \"Network\"] }\nmid_b = { path = \"./mid_b\", allow = [\"Clock\"] }\n",
            ),
            (
                "main.mo",
                "module Main\nuse MidA\nuse MidB\n\nfn main(console: Console, clock: Clock, net: Network)\n  console.print(\"#{MidA.run(clock, net)}+#{MidB.run(clock, net)}\")\nend\n",
            ),
            (
                "mid_a/mo.toml",
                "[package]\nname = \"mid_a\"\n\n[dependencies]\nshared = { path = \"../shared\", allow = [\"Clock\", \"Network\"] }\n",
            ),
            (
                "mid_a/mid-a.mo",
                "module MidA\nexpose run\nuse Shared\n\nfn run(clock: Clock, net: Network) : Text\n  Shared.touch(clock, net)\nend\n",
            ),
            (
                "mid_b/mo.toml",
                "[package]\nname = \"mid_b\"\n\n[dependencies]\nshared = { path = \"../shared\", allow = [\"Clock\", \"Network\"] }\n",
            ),
            (
                "mid_b/mid-b.mo",
                "module MidB\nexpose run\nuse Shared\n\nfn run(clock: Clock, _net: Network) : Text\n  Shared.touch(clock, _net)\nend\n",
            ),
            ("shared/shared.mo", shared_net),
        ],
    )?;
    let (status, stderr) = check(&dir)?;
    assert_eq!(status, Some(1), "diamond must intersect ceilings: {stderr}");
    assert!(
        stderr.contains("error E1111") && stderr.contains("Network is not in allow = [\"Clock\"]"),
        "{stderr}"
    );

    fs::write(dir.join("shared/shared.mo"), shared_clock)?;
    fs::write(
        dir.join("mid_a/mid-a.mo"),
        "module MidA\nexpose run\nuse Shared\n\nfn run(clock: Clock) : Text\n  Shared.touch(clock)\nend\n",
    )?;
    fs::write(
        dir.join("mid_b/mid-b.mo"),
        "module MidB\nexpose run\nuse Shared\n\nfn run(clock: Clock) : Text\n  Shared.touch(clock)\nend\n",
    )?;
    fs::write(
        dir.join("main.mo"),
        "module Main\nuse MidA\nuse MidB\n\nfn main(console: Console, clock: Clock)\n  console.print(\"#{MidA.run(clock)}+#{MidB.run(clock)}\")\nend\n",
    )?;
    let (status, stdout, stderr) = run(&dir)?;
    assert_eq!((status, stdout.as_str()), (Some(0), "ok+ok\n"), "{stderr}");
    Ok(())
}

#[test]
fn compiled_bytecode_records_and_enforces_module_capability_mask() -> Result<(), Box<dyn Error>> {
    let dir = project(
        "bc-cap-mask",
        &[
            (
                "mo.toml",
                "[package]\nname = \"app\"\n\n[dependencies]\nhelper = { path = \"./helper\", allow = [\"Clock\"] }\n",
            ),
            (
                "main.mo",
                "module Main\nuse Helper\n\nfn main(console: Console, clock: Clock)\n  console.print(Helper.stamp(clock))\nend\n",
            ),
            (
                "helper/helper.mo",
                "module Helper\nexpose stamp\n\nfn stamp(clock: Clock) : Text\n  clock.now.to_text\nend\n",
            ),
        ],
    )?;
    let bc_path = dir.join("app.bc");
    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["emit", "main.mo", "-o"])
        .arg(&bc_path)
        .current_dir(&dir)
        .output()?;
    assert!(
        out.status.success(),
        "mo emit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = fs::read(&bc_path)?;
    let mut loaded = mo_bytecode::load(&raw)?.to_unverified();
    let helper_idx = loaded
        .modules
        .iter()
        .position(|m| loaded.string(m.name).ends_with("Helper"))
        .ok_or("missing Helper module in bytecode")?;
    assert_eq!(
        loaded.modules[helper_idx].capability_mask,
        mo_bytecode::Capability::allow_list_to_mask(&["Clock"])
    );
    loaded.modules[helper_idx].capability_mask = 0;
    let write_err = mo_bytecode::write(&loaded).expect_err("write must verify capability mask");
    assert_eq!(write_err.reason, "module capability ceiling exceeded");
    let tampered = mo_bytecode::encode(&loaded)?;
    let load_err = mo_bytecode::load(&tampered).expect_err("load must reject tampered mask");
    assert_eq!(load_err.reason, "module capability ceiling exceeded");
    Ok(())
}

#[test]
fn generic_dependency_cannot_escape_ceiling_and_pure_dep_may_declare_actor()
-> Result<(), Box<dyn Error>> {
    let dir = project(
        "generic_and_actor",
        &[
            (
                "relay/mo.toml",
                "[package]\nname = \"relay\"\nversion = \"0.1.0\"\n",
            ),
            (
                "relay/relay.mo",
                "module Relay\nexpose pass_through\n\nfn pass_through[T](x: T, f: fn(T) : Text) : Text\n  f(x)\nend\n",
            ),
            (
                "mo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nrelay = { path = \"./relay\" }\n",
            ),
            (
                "main.mo",
                "module Main\nuse Relay\n\nfn main(net: Network, console: Console)\n  console.print(Relay.pass_through(net, fn(_n) \"ok\" end))\nend\n",
            ),
        ],
    )?;
    let (code, stderr) = check(&dir)?;
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(code, Some(1), "generic capability bypass must fail");
    assert!(
        stderr.contains("E1111") && stderr.contains("Network is not in allow = []"),
        "{stderr}"
    );

    let dir2 = project(
        "pure_dep_actor",
        &[
            (
                "counter/mo.toml",
                "[package]\nname = \"counter\"\nversion = \"0.1.0\"\n",
            ),
            (
                "counter/counter.mo",
                "module Counter\nexpose Counter, inc, check_handle\n\ndurable actor Counter\n  state Int = 0\n  calls inc\nend\n\nfn inc(s: Int, _now: Time) : (Int, Int)\n  (s + 1, s + 1)\nend\n\nfn check_handle(c: Counter) : Counter\n  c\nend\n",
            ),
            (
                "mo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\ncounter = { path = \"./counter\" }\n",
            ),
            (
                "main.mo",
                "module Main\nuse Counter\n\nfn main(c: Counter, console: Console)\n  _ = Counter.check_handle(c)\n  console.print(\"ok\")\nend\n",
            ),
        ],
    )?;
    let bc_path = dir2.join("app.bc");
    let emit_out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["emit", "main.mo", "-o"])
        .arg(&bc_path)
        .current_dir(&dir2)
        .output()?;
    let _ = fs::remove_dir_all(&dir2);
    assert!(
        emit_out.status.success(),
        "pure dependency with actor must emit cleanly: {}",
        String::from_utf8_lossy(&emit_out.stderr)
    );
    Ok(())
}

#[test]
fn scoped_capability_closure_into_restricted_dep_fails_while_stdlib_passes()
-> Result<(), Box<dyn Error>> {
    let dir = project(
        "scoped-closure-ceiling",
        &[
            (
                "mo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\npure_dep = { path = \"./pure_dep\", allow = [] }\n",
            ),
            (
                "pure_dep/mo.toml",
                "[package]\nname = \"pure_dep\"\nversion = \"0.1.0\"\n",
            ),
            (
                "pure_dep/pure-dep.mo",
                "module PureDep\nexpose run_cb, double_all\n\nfn run_cb(f: fn(Int) : Int) : Int\n  f(7)\nend\n\nfn double_all(xs: List(Int)) : List(Int)\n  xs.map(fn(x) x * 2 end)\nend\n",
            ),
            (
                "main.mo",
                "module Main\nuse PureDep\n\nfn main(console: Console)\n  doubled = PureDep.double_all([1, 2])\n  logged = doubled.map(fn(x)\n    console.print(\"#{x}\")\n    x + 1\n  end)\n  console.print(\"#{logged.size}\")\nend\n",
            ),
        ],
    )?;
    let (status, stdout, stderr) = run(&dir)?;
    assert_eq!(
        (status, stdout.as_str()),
        (Some(0), "2\n4\n2\n"),
        "shared List.map must allow Main's scoped Console closure alongside PureDep: {stderr}"
    );

    fs::write(
        dir.join("main.mo"),
        "module Main\nuse PureDep\n\nfn main(console: Console)\n  _ = PureDep.run_cb(fn(x)\n    console.print(\"#{x}\")\n    x\n  end)\nend\n",
    )?;
    let (status, stderr) = check(&dir)?;
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        status,
        Some(1),
        "scoped capability closure passed into restricted dep must fail: {stderr}"
    );
    assert!(
        stderr.contains("error E1111") && stderr.contains("Console is not in allow = []"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn uncalled_generic_type_and_transitive_forwarding_enforce_ceilings() -> Result<(), Box<dyn Error>>
{
    let dir1 = project(
        "uncalled-generic-type",
        &[
            (
                "mo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nboxer = { path = \"./boxer\", allow = [] }\n",
            ),
            (
                "boxer/mo.toml",
                "[package]\nname = \"boxer\"\nversion = \"0.1.0\"\n",
            ),
            (
                "boxer/boxer.mo",
                "module Boxer\nexpose Box(..)\n\nstruct Box(T)\n  item: T\nend\n",
            ),
            (
                "main.mo",
                "module Main\nuse Boxer\n\nfn hold(_b: Boxer.Box(Network)) : Int\n  0\nend\n\nfn main(console: Console)\n  console.print(\"ok\")\nend\n",
            ),
        ],
    )?;
    let (status, stderr) = check(&dir1)?;
    let _ = fs::remove_dir_all(&dir1);
    assert_eq!(
        status,
        Some(1),
        "uncalled generic nominal instantiation in signature must fail check: {stderr}"
    );
    assert!(
        stderr.contains("error E1111") && stderr.contains("Network is not in allow = []"),
        "{stderr}"
    );

    let dir2 = project(
        "transitive-generic-forward",
        &[
            (
                "mo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nmid = { path = \"./mid\", allow = [\"Network\"] }\nleaf = { path = \"./leaf\", allow = [] }\n",
            ),
            (
                "mid/mo.toml",
                "[package]\nname = \"mid\"\nversion = \"0.1.0\"\n[dependencies]\nleaf = { path = \"../leaf\", allow = [] }\n",
            ),
            (
                "mid/mid.mo",
                "module Mid\nexpose relay\nuse Leaf\n\nfn relay[T](x: T) : Int\n  Leaf.sink(x)\nend\n",
            ),
            (
                "leaf/mo.toml",
                "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\n",
            ),
            (
                "leaf/leaf.mo",
                "module Leaf\nexpose sink\n\nfn sink[U](_u: U) : Int\n  0\nend\n",
            ),
            (
                "main.mo",
                "module Main\nuse Mid\n\nfn main(net: Network, console: Console)\n  console.print(\"#{Mid.relay(net)}\")\nend\n",
            ),
        ],
    )?;
    let (status, stderr) = check(&dir2)?;
    let _ = fs::remove_dir_all(&dir2);
    assert_eq!(
        status,
        Some(1),
        "transitive generic forwarding Dep1[T] -> Dep2[T] must fail check: {stderr}"
    );
    assert!(
        stderr.contains("error E1111") && stderr.contains("Network is not in allow = []"),
        "{stderr}"
    );
    Ok(())
}
