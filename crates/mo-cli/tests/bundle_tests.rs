#![forbid(unsafe_code)]
#![cfg(unix)]

use std::fs;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn built_program_uses_embedded_assets_and_keeps_its_arguments() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "mo-bundle-test-{}-{}",
        std::process::id(),
        now.as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let assets = dir.join("assets");
    let isolated = dir.join("isolated");
    let source = dir.join("main.mo");
    let bundle = isolated.join("bundle");
    fs::create_dir_all(assets.join("nested")).unwrap();
    fs::create_dir_all(isolated.join("nested")).unwrap();
    fs::write(assets.join("nested/message.txt"), b"embedded data").unwrap();
    fs::write(isolated.join("nested/message.txt"), b"disk data").unwrap();
    fs::write(
        &source,
        r##"module Main

fn main(read: ReadFiles, console: Console, args: Args) : Int
  data = read.read_text("nested/message.txt") or stop "asset is missing"
  arg = args.list.first or stop "argument is missing"
  console.print("#{data}:#{arg}")
  0
end
"##,
    )
    .unwrap();

    let build = Command::new(env!("CARGO_BIN_EXE_mo"))
        .arg("build")
        .arg(&source)
        .arg("-o")
        .arg(&bundle)
        .arg("--asset-dir")
        .arg(&assets)
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");

    fs::remove_file(source).unwrap();
    fs::remove_dir_all(assets).unwrap();
    let run = Command::new(bundle)
        .arg("argument with spaces")
        .current_dir(isolated)
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(run.stdout, b"embedded data:argument with spaces\n");
    assert!(run.stderr.is_empty(), "{run:?}");
    fs::remove_dir_all(dir).unwrap();
}
