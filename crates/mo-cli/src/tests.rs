use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::cli::{Command, EmitKind, parse_cli, valid_install_name};
use crate::execute::execute_cli;
use crate::identity::runtime_identity_hex;
use crate::install::{build_launcher_script, derive_tool_name};

fn argv(words: &[&str]) -> Vec<Vec<u8>> {
    words.iter().map(|s| s.as_bytes().to_vec()).collect()
}

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-cli-unit-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn runtime_identity_is_the_executable_sha256() {
    use sha2::{Digest, Sha256};

    let executable = std::env::current_exe().unwrap();
    let bytes = fs::read(executable).unwrap();
    let expected: [u8; 32] = Sha256::digest(bytes).into();
    let hex = runtime_identity_hex().expect("runtime digest");
    assert_eq!(mo_service::binary::hex_decode_exact(&hex), Some(expected));
    assert_eq!(hex, hex.to_ascii_lowercase());
}

#[test]
fn doc_lists_exports_and_reports_their_signatures_and_reference() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let cases: &[(&[&str], &str)] = &[
        (
            &["mo", "doc", "--json", "Text.split"],
            concat!(
                r#"{"query":"Text.split","entries":["Text.split","fn(text: Text, separator: Text) : List(Text)","`split(separator: Text) : List(Text)`: the separator isn't empty, and empty pieces are kept, so `\"\".split(\",\")` is `[\"\"]`."]}"#,
                "\n",
            ),
        ),
        (
            &["mo", "doc", "--list", "Unicode16"],
            "Unicode16.digit?\nUnicode16.display_width\nUnicode16.graphemes\nUnicode16.letter?\nUnicode16.lowercase\nUnicode16.normalize_nfc\nUnicode16.uppercase\n",
        ),
        (
            &["mo", "doc", "operations"],
            "Run mo guide operations for the embedded operations guide.\n",
        ),
    ];
    for &(args, expected) in cases {
        let cli = parse_cli(&argv(args)).unwrap();
        assert_eq!(execute_cli(&cli, &mut out, &mut err), 0, "{args:?}");
        assert_eq!(out, expected.as_bytes(), "{args:?}");
        assert!(err.is_empty(), "{args:?}: {err:?}");
        out.clear();
    }

    let cli = parse_cli(&argv(&["mo", "doc", "--list", "Text.ThisDoesNotExist"])).unwrap();
    assert_eq!(execute_cli(&cli, &mut out, &mut err), 2);
    assert!(out.is_empty());
    assert_eq!(err, b"mo: unknown documentation query\n");
}

#[cfg(unix)]
#[test]
fn build_refusals_preserve_the_existing_binary_and_imported_source() {
    let dir = temp_dir("build-refusal");
    let main = dir.join("main.mo");
    let helper = dir.join("helper.mo");
    let output = dir.join("main");
    let assets = dir.join("assets");
    let helper_source = b"module Helper\nexpose value\nfn value() : Int\n  42\nend\n";
    fs::write(&helper, helper_source).unwrap();
    fs::write(
        &main,
        b"module Main\nuse Helper\nfn main() : Int\n  Helper.value()\nend\n",
    )
    .unwrap();
    fs::write(&output, b"previous build").unwrap();
    fs::create_dir(&assets).unwrap();
    std::os::unix::fs::symlink(&helper, assets.join("link")).unwrap();

    let main = main.to_str().unwrap();
    let cases: &[(&[&str], &str)] = &[
        (
            &[
                "mo",
                "build",
                main,
                "-o",
                output.to_str().unwrap(),
                "--asset-dir",
                assets.to_str().unwrap(),
            ],
            "assets must be regular files and directories",
        ),
        (
            &["mo", "build", main, "-o", helper.to_str().unwrap()],
            "standalone executable cannot replace a source file",
        ),
    ];
    for &(args, reason) in cases {
        let cli = parse_cli(&argv(args)).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(execute_cli(&cli, &mut out, &mut err), 1, "{args:?}");
        assert!(out.is_empty());
        let stderr = String::from_utf8(err).unwrap();
        assert!(
            stderr.contains("E1404") && stderr.contains(reason),
            "{stderr}"
        );
    }
    assert_eq!(fs::read(output).unwrap(), b"previous build");
    assert_eq!(fs::read(helper).unwrap(), helper_source);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn task_workers_restore_values_in_input_order_and_race_returns_a_member() {
    let dir = temp_dir("task-workers");
    let path = dir.join("main.mo");
    fs::write(
        &path,
        r##"module Main
use Task

fn main(processes: Processes) : Int
  prefix = "worker"
  ordered = Task.map_bounded(processes, [3, 1, 2], 2, fn(n) "#{prefix}:#{n * n}" end)
  assert ordered == ["worker:9", "worker:1", "worker:4"]
  pair = Task.both(processes, fn() [1, 2] end, fn() "right" end)
  assert pair == ([1, 2], "right")
  results = Task.all(processes, [fn() 10 end, fn() 20 end, fn() 30 end])
  assert results == [10, 20, 30]
  winner = Task.race(processes, [fn() "first" end, fn() "second" end])
  assert winner == Some("first") or winner == Some("second")
  assert Task.race[Int](processes, []) == None
  0
end
"##,
    )
    .unwrap();
    let cli = parse_cli(&argv(&["mo", "run", path.to_str().unwrap()])).unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        0,
        "{}",
        String::from_utf8_lossy(&err)
    );
    assert!(out.is_empty() && err.is_empty());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cli_parser_commands_flags_and_errors() {
    let v = parse_cli(&argv(&["mo", "--version"])).expect("version");
    assert_eq!(v.command, Command::Version);
    let v2 = parse_cli(&argv(&["mo", "-V"])).expect("short version");
    assert_eq!(v2.command, Command::Version);
    assert!(parse_cli(&argv(&["mo", "--version", "extra"])).is_err());

    let c = parse_cli(&argv(&["mo", "check", "--emit=core", "main.mo"])).expect("check core");
    assert_eq!(c.command, Command::Check);
    assert_eq!(c.emit, EmitKind::Core);
    assert_eq!(c.file(0), b"main.mo");

    assert!(parse_cli(&argv(&["mo", "check", "--json", "--emit=core", "main.mo"])).is_err());
    assert!(parse_cli(&argv(&["mo", "check", "--emit=bad", "main.mo"])).is_err());

    let r = parse_cli(&argv(&[
        "mo",
        "run",
        "--max-heap",
        "16MiB",
        "--max-stack",
        "2MiB",
        "--max-depth",
        "128",
        "app.mo",
        "--not-a-mo-flag",
        "arg2",
    ]))
    .expect("run");
    assert_eq!(r.command, Command::Run);
    assert_eq!(r.limits.heap_size, 16 << 20);
    assert_eq!(r.limits.stack_size, 2 << 20);
    assert_eq!(r.limits.call_depth, 128);
    assert_eq!(r.arguments, argv(&["--not-a-mo-flag", "arg2"]));

    let bad = vec![b"mo".to_vec(), vec![0xff, b'\n', b'"']];
    let err = parse_cli(&bad).expect_err("unknown non-utf8 command");
    assert!(err.message.contains("\\xff\\x0a\\x22"), "{}", err.message);

    let fmt = parse_cli(&argv(&["mo", "format", "--stdin"])).expect("format stdin");
    assert!(fmt.stdin_mode);
    assert!(parse_cli(&argv(&["mo", "format", "--stdin", "a.mo"])).is_err());

    let f = parse_cli(&argv(&[
        "mo",
        "fetch",
        "--admin-socket",
        "/tmp/a.sock",
        "--export",
        "failure",
        "42",
        "--out",
        "out.bin",
    ]))
    .expect("fetch");
    assert_eq!(f.command, Command::Fetch);
    assert_eq!(f.upgrade.fetch_failure, 42);

    assert!(valid_install_name(b"my_tool-1.2"));
    assert!(!valid_install_name(b"-bad"));
    assert!(!valid_install_name(b".bad"));
    assert!(!valid_install_name(b"a/b"));
}

#[test]
fn derive_name_and_launcher_script() {
    assert_eq!(
        derive_tool_name(b"foo/bar/hello.mo").as_deref(),
        Some("hello")
    );
    assert_eq!(
        derive_tool_name(b"my-tool/main.mo").as_deref(),
        Some("my-tool")
    );
    let script = build_launcher_script("demo", b"/usr/local/bin/mo", Some(b"/tmp/r'1"), None)
        .expect("launcher");
    let text = String::from_utf8(script).expect("utf8 script");
    assert!(text.starts_with("#!/bin/sh\n"));
    assert!(text.contains("'/tmp/r'\\''1'"));
    assert!(text.contains(".mo-libexec/demo.bc"));
}

#[test]
fn end_to_end_check_emit_run_format_fix_test_install() {
    let dir = temp_dir("e2e");
    let main_mo = dir.join("main.mo");
    let src = "\
module Main

fn double(n: Int) : Int
  examples
    double(4) == 8
  end
  n + n
end

test \"double works\"
  assert double(5) == 10
end

fn main() : Int
  double(21)
end
";
    fs::write(&main_mo, src).expect("write main.mo");
    let main_str = main_mo.to_str().expect("utf8 path");

    let mut out = Vec::new();
    let mut err = Vec::new();
    let cli = parse_cli(&argv(&["mo", "--version"])).expect("parse");
    assert_eq!(execute_cli(&cli, &mut out, &mut err), 0);
    assert_eq!(out, b"mo 0.9.5\n");
    assert!(err.is_empty());

    out.clear();
    err.clear();
    let cli = parse_cli(&argv(&["mo", "check", main_str])).expect("parse");
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        0,
        "err={}",
        String::from_utf8_lossy(&err)
    );
    assert!(out.is_empty() && err.is_empty());

    out.clear();
    err.clear();
    let cli = parse_cli(&argv(&["mo", "run", main_str])).expect("parse");
    assert_eq!(execute_cli(&cli, &mut out, &mut err), 42);

    let bc_path = dir.join("out.bc");
    let bc_str = bc_path.to_str().expect("utf8 path");
    out.clear();
    err.clear();
    let cli = parse_cli(&argv(&["mo", "emit", main_str, "-o", bc_str])).expect("parse");
    assert_eq!(execute_cli(&cli, &mut out, &mut err), 0);
    assert!(bc_path.exists());

    out.clear();
    err.clear();
    let cli = parse_cli(&argv(&["mo", "run", bc_str])).expect("parse");
    assert_eq!(execute_cli(&cli, &mut out, &mut err), 42);

    out.clear();
    err.clear();
    let cli = parse_cli(&argv(&["mo", "test", "--list", "--json", main_str])).expect("parse");
    assert_eq!(execute_cli(&cli, &mut out, &mut err), 0);
    let listed = String::from_utf8(out.clone()).expect("utf8");
    assert!(listed.contains("\"record\":\"version\""));
    assert!(listed.contains("Main.double.example.1"));
    assert!(listed.contains("Main.test.1"));

    out.clear();
    err.clear();
    let cli = parse_cli(&argv(&["mo", "test", main_str])).expect("parse");
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        0,
        "out={} err={}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let tested = String::from_utf8(out.clone()).expect("utf8");
    assert!(tested.contains("passed Main.double.example.1"), "{tested}");
    assert!(tested.contains("passed Main.test.1"), "{tested}");
    assert!(
        tested.contains("2 passed, 0 failed, 0 stopped\n"),
        "{tested}"
    );

    let bin_dir = dir.join("bin");
    let bin_str = bin_dir.to_str().expect("utf8 path");
    out.clear();
    err.clear();
    let cli = parse_cli(&argv(&[
        "mo",
        "install",
        "--name",
        "doubler",
        "--bin-dir",
        bin_str,
        main_str,
    ]))
    .expect("parse");
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        0,
        "{}",
        String::from_utf8_lossy(&err)
    );
    assert!(bin_dir.join("doubler").exists());
    assert!(bin_dir.join(".mo-libexec/doubler.bc").exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_help_flags_and_serve_root_hint() {
    for flag in ["--help", "-h"] {
        let cli = parse_cli(&argv(&["mo", flag])).expect("top-level help");
        assert!(cli.help);
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(execute_cli(&cli, &mut out, &mut err), 0);
        assert!(err.is_empty());
        let text = String::from_utf8(out).expect("utf8 help");
        assert!(text.contains("usage: mo <command>"), "{text}");
        assert!(text.contains("serve"), "{text}");
        assert!(text.contains("install"), "{text}");
    }

    let subcommands = [
        ("check", "--emit=core|bytecode|symbols"),
        ("run", "--sandbox"),
        ("test", "--only NAME"),
        ("format", "--stdin"),
        ("fix", "--lib DIR"),
        ("guide", "--reference"),
        ("doc", "--list"),
        ("emit", "-o FILE"),
        ("serve", "--data DIR"),
        ("fetch", "--admin-socket PATH"),
        ("push", "--admin-socket PATH"),
        ("replay", "--failure ID"),
        ("query", "--max-work N"),
        ("rehearse", "--candidate FILE"),
        ("history", "--recover"),
        ("diff", "--json"),
        ("install", "--bin-dir DIR"),
    ];
    for (cmd, expected_flag) in subcommands {
        for flag in ["--help", "-h"] {
            let cli = parse_cli(&argv(&["mo", cmd, flag])).expect("subcommand help");
            assert!(cli.help, "cmd={cmd} flag={flag}");
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(execute_cli(&cli, &mut out, &mut err), 0);
            assert!(err.is_empty());
            let text = String::from_utf8(out).expect("utf8 help");
            assert!(
                text.contains(&format!("usage: mo {cmd}")),
                "cmd={cmd} text={text}"
            );
            assert!(text.contains(expected_flag), "cmd={cmd} text={text}");
        }
    }

    let run_cli = parse_cli(&argv(&["mo", "run", "app.mo", "--help"])).expect("run with arg");
    assert!(!run_cli.help);
    assert_eq!(run_cli.arguments, argv(&["--help"]));

    for wrong in ["--root", "--state-dir"] {
        let err = parse_cli(&argv(&["mo", "serve", wrong, "/tmp/data", "app.mo"]))
            .expect_err("serve rejects --root/--state-dir");
        assert!(
            err.message.starts_with(&format!(
                "flag is not accepted by this command: \"{wrong}\""
            )),
            "{}",
            err.message
        );
        assert!(err.message.contains("--data DIR"), "{}", err.message);
        assert!(!err.message.contains('\n'), "{}", err.message);
    }
}

#[test]
fn mo_index_emits_compiler_exact_symbols_edges_and_specs() {
    let dir = temp_dir("index");
    let main_path = dir.join("app.mo");
    fs::write(
        &main_path,
        "module App\n\n\
         struct User\n  id: Int\n  name: Text\nend\n\n\
         enum Role\n  Admin\n  Member(level: Int)\nend\n\n\
         fn helper(x: Int) : Int\n  examples\n    helper(2) == 4\n  end\n  promise \"doubles inputs\"\n    result == x * 2\n  end\n  x * 2\nend\n\n\
         fn greet(console: Console, u: User) : Int\n  v = helper(u.id)\n  console.print(\"hi #{u.name}\")\n  v\nend\n\n\
         test \"helper works\"\n  assert helper(3) == 6\nend\n",
    )
    .expect("write app.mo");

    let main_str = main_path.to_str().expect("utf8 path");
    let cli = parse_cli(&argv(&["mo", "check", "--emit=symbols", main_str]))
        .expect("parse check symbols");
    assert_eq!(cli.emit, EmitKind::Symbols);
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        0,
        "out={} err={}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let json = String::from_utf8(out).expect("utf8 index json");
    assert!(json.contains("\"schema_version\":1"), "{json}");
    assert!(json.contains("\"entry_module\":\"App\""), "{json}");
    assert!(json.contains("\"structs\":[{\"name\":\"User\""), "{json}");
    assert!(json.contains("\"enums\":[{\"name\":\"Role\""), "{json}");
    assert!(json.contains("\"name\":\"greet\""), "{json}");
    assert!(json.contains("\"capabilities\":[\"Console\"]"), "{json}");
    assert!(json.contains("\"calls\":[\"App.helper\"]"), "{json}");
    assert!(json.contains("\"examples\":1"), "{json}");
    assert!(json.contains("\"kind\":\"test\""), "{json}");
    assert!(json.contains("\"label\":\"helper works\""), "{json}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mo_sandbox_run_enforces_manifest_readonly_and_max_work() {
    let dir = temp_dir("sandbox");
    let data_dir = dir.join("work");
    fs::create_dir_all(&data_dir).expect("create work dir");
    fs::write(data_dir.join("note.txt"), "hello sandbox").expect("write note.txt");

    let ok_path = dir.join("sandbox-ok.mo");
    fs::write(
        &ok_path,
        "module SandboxOk\n\n\
         fn main(console: Console, rf: ReadFiles) : Int\n\
           case rf.read_text(\"note.txt\")\n\
             Ok(t): console.print(t)\n\
             Error(_): console.print(\"err\")\n\
           end\n\
           0\n\
         end\n",
    )
    .expect("write sandbox-ok.mo");
    assert!(
        parse_cli(&argv(&["mo", "run", "--read-only", "app.mo"]))
            .expect_err("run --read-only without --sandbox")
            .message
            .contains("--read-only requires --sandbox")
    );
    assert!(
        parse_cli(&argv(&["mo", "run", "--json", "app.mo"]))
            .expect_err("run --json without --sandbox")
            .message
            .contains("--json on run requires --sandbox")
    );
    let cli = parse_cli(&argv(&[
        "mo",
        "run",
        "--sandbox",
        "--read-only",
        "--json",
        "--root",
        data_dir.to_str().unwrap(),
        ok_path.to_str().unwrap(),
    ]))
    .expect("parse sandbox ok");
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        0,
        "out={} err={}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let out_str = String::from_utf8(out).expect("utf8");
    assert!(out_str.contains("\"ok\":true"), "{out_str}");
    assert!(
        out_str.contains("\"stdout\":\"hello sandbox\\n\""),
        "{out_str}"
    );

    let files_path = dir.join("sandbox-files.mo");
    fs::write(
        &files_path,
        "module SandboxFiles\n\n\
         fn main(files: Files) : Int\n\
           case files.write_text(\"x\", \"y\")\n\
             Ok(_): 0\n\
             Error(_): 1\n\
           end\n\
         end\n",
    )
    .expect("write sandbox-files.mo");
    let cli = parse_cli(&argv(&[
        "mo",
        "run",
        "--sandbox",
        "--read-only",
        "--json",
        files_path.to_str().unwrap(),
    ]))
    .expect("parse sandbox files");
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        3,
        "out={} err={}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let out_str = String::from_utf8(out).expect("utf8");
    assert!(
        out_str.contains("Files capability is forbidden in --read-only mode"),
        "{out_str}"
    );

    let cmd_path = dir.join("sandbox-cmd.mo");
    fs::write(
        &cmd_path,
        "module SandboxCmd\nuse Command\n\n\
         fn main(c: Command) : Int\n\
           case c.run(\"echo\", [\"hi\"], 1.second)\n\
             Ok(_): 0\n\
             Error(_): 1\n\
           end\n\
         end\n",
    )
    .expect("write sandbox-cmd.mo");
    let cli = parse_cli(&argv(&[
        "mo",
        "run",
        "--sandbox",
        "--json",
        cmd_path.to_str().unwrap(),
    ]))
    .expect("parse sandbox cmd");
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        3,
        "out={} err={}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let out_str = String::from_utf8(out).expect("utf8");
    assert!(
        out_str.contains("Command capability is forbidden"),
        "{out_str}"
    );

    let net_path = dir.join("sandbox-net.mo");
    fs::write(
        &net_path,
        "module SandboxNet\n\n\
         fn main(net: Network) : Int\n\
           _scoped = net.allow_hosts([\"example.com\"])\n\
           0\n\
         end\n",
    )
    .expect("write sandbox-net.mo");
    let cli = parse_cli(&argv(&[
        "mo",
        "run",
        "--sandbox",
        "--json",
        net_path.to_str().unwrap(),
    ]))
    .expect("parse sandbox net");
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        3,
        "out={} err={}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let out_str = String::from_utf8(out).expect("utf8");
    assert!(
        out_str.contains("Network capability requires --allow-hosts"),
        "{out_str}"
    );

    let loop_path = dir.join("sandbox-loop.mo");
    fs::write(
        &loop_path,
        "module SandboxLoop\n\n\
         fn main() : Int\n\
           var i = 0\n\
           while i >= 0\n\
             i += 1\n\
           end\n\
           0\n\
         end\n",
    )
    .expect("write sandbox-loop.mo");
    let cli = parse_cli(&argv(&[
        "mo",
        "run",
        "--sandbox",
        "--max-work",
        "200",
        "--json",
        loop_path.to_str().unwrap(),
    ]))
    .expect("parse sandbox loop");
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(execute_cli(&cli, &mut out, &mut err), 70);
    let out_str = String::from_utf8(out).expect("utf8");
    assert!(out_str.contains("\"ok\":false"), "{out_str}");
    assert!(out_str.contains("\"exit_code\":70"), "{out_str}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn workspace_cache_types_broken_overlays() {
    use std::sync::Arc;

    use crate::WorkspaceCache;
    use crate::analysis::hit_at;

    let dir = temp_dir("workspace");
    let main = dir.join("main.mo");
    let helper = dir.join("helper.mo");
    let source = "module Main\nuse Helper\n\nstruct User\n  age: Int\nend\n\nfn years(user: User) : Int\n  age = Helper.identity(user.age)\n  user.\n  age";
    fs::write(&main, "module Main\n").unwrap();
    fs::write(
        &helper,
        "module Helper\nexpose identity\nfn identity(x: Int) : Int\n  x\nend\n",
    )
    .unwrap();
    let entry = main.as_os_str().as_encoded_bytes();
    let mut cache = WorkspaceCache::default();
    let mut overlay = [(entry.to_vec(), source.as_bytes().to_vec())];
    let first = cache.analyze(entry, None, &overlay);
    assert!(first.diags.has_any());

    overlay[0].1.push(b' ');
    let second = cache.analyze(entry, None, &overlay);
    let user = (source.find("user.\n").unwrap() + 1) as u32;
    let age = (source.rfind("age").unwrap() + 1) as u32;
    let after = hit_at(&second, 0, age).expect("retain types after the trailing dot");
    let receiver = hit_at(&second, 0, user).expect("retain the incomplete member receiver");
    assert_eq!(receiver.ty, "Main.User");
    assert_eq!(after.ty, "Int");

    let syntax = |analysis: &crate::Analysis| {
        Arc::clone(
            &analysis
                .program
                .as_ref()
                .unwrap()
                .modules
                .modules
                .iter()
                .find(|m| m.name == "Helper")
                .unwrap()
                .syntax,
        )
    };
    assert!(Arc::ptr_eq(&syntax(&first), &syntax(&second)));
    fs::write(
        &helper,
        "module Helper\nexpose identity\nfn identity(x: Text) : Text\n  x\nend\n",
    )
    .unwrap();
    let third = cache.analyze(entry, None, &overlay);
    assert!(!Arc::ptr_eq(&syntax(&second), &syntax(&third)));
    assert!(
        third
            .diags
            .items()
            .iter()
            .any(|diag| diag.code == mo_def::ErrorCode::ArgumentType),
        "{:?}",
        third.diags.items()
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn workspace_cache_analyze_with_specs_reuses_syntax_cache_in_single_pass() {
    use std::sync::Arc;

    use crate::WorkspaceCache;

    let dir = temp_dir("workspace-specs");
    let main = dir.join("main.mo");
    let helper = dir.join("helper.mo");
    let main_src = "module Main\nuse Helper\n\nfn inc(x: Int) : Int\n  examples\n    inc(1) == 2\n  end\n  Helper.identity(x) + 1\nend\n";
    fs::write(&main, "module Main\n").unwrap();
    fs::write(
        &helper,
        "module Helper\nexpose identity\nfn identity(x: Int) : Int\n  x\nend\n",
    )
    .unwrap();
    let entry = main.as_os_str().as_encoded_bytes();
    let mut cache = WorkspaceCache::default();
    let mut overlay = [(entry.to_vec(), main_src.as_bytes().to_vec())];

    let first = cache.analyze_with_specs(entry, None, &overlay);
    assert!(!first.diags.has_any(), "{:?}", first.diags.items());
    assert!(!first.program.as_ref().unwrap().specs.is_empty());

    overlay[0].1.push(b'\n');
    let second = cache.analyze_with_specs(entry, None, &overlay);
    assert!(!second.diags.has_any(), "{:?}", second.diags.items());
    assert!(!second.program.as_ref().unwrap().specs.is_empty());

    let helper_syntax = |analysis: &crate::Analysis| {
        Arc::clone(
            &analysis
                .program
                .as_ref()
                .unwrap()
                .modules
                .modules
                .iter()
                .find(|m| m.name == "Helper")
                .unwrap()
                .syntax,
        )
    };
    assert!(Arc::ptr_eq(&helper_syntax(&first), &helper_syntax(&second)));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reuse_reports_if_case_and_deep_field_updates() {
    let dir = temp_dir("reuse");
    let source = dir.join("main.mo");
    let program = r#"module Main

enum Chain
  Empty
  CellLink(number: Int, next: Chain)
end

enum Toggle
  On
  Off
end

struct Inner
  count: Int
  marker: Int
end

struct Middle
  inner: Inner
end

struct Outer
  middle: Middle
end

fn with_if(s: Chain, increase: Bool) : Chain
  case s
    Empty: Empty
    CellLink(number: n, next: next):
      if increase
        CellLink(number: n + 1, next: next)
      else
        CellLink(number: n - 1, next: next)
      end
  end
end

fn with_case(s: Chain, toggle: Toggle) : Chain
  case s
    Empty: Empty
    CellLink(number: n, next: next):
      case toggle
        On: CellLink(number: n + 1, next: next)
        Off: CellLink(number: n - 1, next: next)
      end
  end
end

fn deeply(input: Outer) : Outer
  var value = input
  value.middle.inner.count = 7
  value
end

fn main() : Int
  chain = CellLink(number: 5, next: Empty)
  changed = with_if(chain, true)
  other = with_case(chain, Off)
  initial = Outer(middle: Middle(inner: Inner(count: 2, marker: 41)))
  adjusted = deeply(initial)
  if changed == CellLink(number: 6, next: Empty) and other == CellLink(number: 4, next: Empty) and chain == CellLink(number: 5, next: Empty) and adjusted.middle.inner.count == 7 and adjusted.middle.inner.marker == 41 and initial.middle.inner.count == 2: 0 else: 1
end
"#;
    fs::write(&source, program).unwrap();
    let path = source.to_str().unwrap();
    let cli = parse_cli(&argv(&["mo", "check", "--reuse", "--json", path])).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        execute_cli(&cli, &mut out, &mut err),
        0,
        "{}",
        String::from_utf8_lossy(&out)
    );
    let report = String::from_utf8(out).unwrap();
    for (name, resets, reuses) in [("with_if", 1, 2), ("with_case", 1, 2), ("deeply", 3, 3)] {
        let line = report
            .lines()
            .find(|line| line.contains(&format!("\"function\":\"Main.{name}\"")))
            .unwrap();
        assert!(line.contains("\"parameters\":[\"owned\""), "{line}");
        assert_eq!(
            line.matches("\"opcode\":\"RESET\"").count(),
            resets,
            "{line}"
        );
        assert_eq!(
            line.matches("\"opcode\":\"REUSE\"").count(),
            reuses,
            "{line}"
        );
        assert_eq!(line.matches("\"span\":").count(), resets + reuses, "{line}");
        assert!(line.contains("\"allocations\":0"), "{line}");
    }
    let cli = parse_cli(&argv(&["mo", "run", path])).unwrap();
    assert_eq!(
        execute_cli(&cli, &mut Vec::new(), &mut err),
        0,
        "{}",
        String::from_utf8_lossy(&err)
    );
    fs::remove_dir_all(dir).unwrap();
}
