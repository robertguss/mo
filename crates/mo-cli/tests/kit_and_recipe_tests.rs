#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| manifest.to_path_buf(), Path::to_path_buf)
}

fn scratch(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-kit-recipe-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::create_dir_all(&dir);
    dir
}

fn run_mo(cwd: &Path, args: &[&str]) -> Result<(Option<i32>, String, String), Box<dyn Error>> {
    let out = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(args)
        .current_dir(cwd)
        .output()?;
    Ok((
        out.status.code(),
        String::from_utf8(out.stdout)?,
        String::from_utf8(out.stderr)?,
    ))
}

#[test]
fn mo_kit_list_show_add_dry_run_overwrite_and_local_from() -> Result<(), Box<dyn Error>> {
    let root = repo_root();
    let work = scratch("kits");

    let (status, stdout, stderr) = run_mo(&work, &["kit", "list"])?;
    assert_eq!(status, Some(0), "{stderr}");
    for expected in ["arvo-auth", "arvo-web", "mcp-service", "worker-pool"] {
        assert!(
            stdout.contains(expected),
            "missing {expected} in:\n{stdout}"
        );
    }

    let (status, stdout, stderr) = run_mo(&work, &["kit", "list", "--json"])?;
    assert_eq!(status, Some(0), "{stderr}");
    assert!(stdout.contains("\"record\":\"kit-list\""), "{stdout}");
    assert!(stdout.contains("\"name\":\"arvo-auth\""), "{stdout}");

    let (status, stdout, stderr) = run_mo(&work, &["kit", "show", "arvo-auth", "--json"])?;
    assert_eq!(status, Some(0), "{stderr}");
    assert!(stdout.contains("\"record\":\"kit-show\""), "{stdout}");
    assert!(stdout.contains("\"audit.mo\""), "{stdout}");

    let (status, _, stderr) = run_mo(&work, &["kit", "show", "nonexistent-kit"])?;
    assert_eq!(status, Some(1));
    assert!(stderr.contains("unknown kit"), "{stderr}");

    let target = work.join("my-app");
    let target_str = target.to_str().ok_or("utf8")?;
    let (status, stdout, stderr) = run_mo(
        &work,
        &["kit", "add", "arvo-auth", "--dir", target_str, "--dry-run"],
    )?;
    assert_eq!(status, Some(0), "{stderr}");
    assert!(stdout.contains("would copy kit arvo-auth"), "{stdout}");
    assert!(!target.exists(), "dry-run must not create target dir");

    let (status, stdout, stderr) =
        run_mo(&work, &["kit", "add", "arvo-auth", "--dir", target_str])?;
    assert_eq!(status, Some(0), "{stderr}");
    assert!(stdout.contains("added kit arvo-auth"), "{stdout}");
    assert!(target.join("auth.mo").is_file());
    assert!(target.join("session.mo").is_file());

    let (status, _, stderr) = run_mo(&target, &["test", "--seconds", "10", "auth.mo"])?;
    assert_eq!(status, Some(0), "copied kit must pass mo test: {stderr}");

    fs::write(target.join("auth.mo"), "module Auth\n")?;
    let (status, _, stderr) = run_mo(&work, &["kit", "add", "arvo-auth", "--dir", target_str])?;
    assert_eq!(status, Some(1), "must refuse overwrite without --force");
    assert!(stderr.contains("without --force"), "{stderr}");
    assert_eq!(fs::read_to_string(target.join("auth.mo"))?, "module Auth\n");

    let (status, _, stderr) = run_mo(
        &work,
        &["kit", "add", "arvo-auth", "--dir", target_str, "--force"],
    )?;
    assert_eq!(status, Some(0), "--force must overwrite cleanly: {stderr}");
    assert!(fs::read_to_string(target.join("auth.mo"))?.len() > 100);

    let local_kit = work.join("local-kit");
    fs::create_dir_all(&local_kit)?;
    fs::write(
        local_kit.join("kit.toml"),
        "[kit]\nname = \"tiny-kit\"\nsummary = \"Local kit\"\nrequires = []\ncapabilities = []\nfiles = [\"greet.mo\"]\n",
    )?;
    fs::write(
        local_kit.join("greet.mo"),
        "module Greet\nexpose hi\n\nfn hi() : Text\n  \"hi\"\nend\n\ntest \"hi\"\n  assert hi() == \"hi\"\nend\n",
    )?;
    let local_dest = work.join("local-dest");
    let (status, stdout, stderr) = run_mo(
        &work,
        &[
            "kit",
            "add",
            "--from",
            local_kit.to_str().ok_or("utf8")?,
            "--dir",
            local_dest.to_str().ok_or("utf8")?,
            "--json",
        ],
    )?;
    assert_eq!(status, Some(0), "{stderr}");
    assert!(stdout.contains("\"kit\":\"tiny-kit\""), "{stdout}");
    let (status, _, stderr) = run_mo(&local_dest, &["test", "greet.mo"])?;
    assert_eq!(status, Some(0), "{stderr}");

    let bad_kit = work.join("bad-kit");
    fs::create_dir_all(&bad_kit)?;
    fs::write(
        bad_kit.join("kit.toml"),
        "[kit]\nname = \"bad\"\nsummary = \"bad\"\npostinstall = \"sh\"\nfiles = [\"a.mo\"]\n",
    )?;
    let (status, _, stderr) = run_mo(
        &work,
        &["kit", "add", "--from", bad_kit.to_str().ok_or("utf8")?],
    )?;
    assert_eq!(status, Some(1));
    assert!(stderr.contains("Layer 0"), "{stderr}");

    let starter_dir = work.join("arvo-starter-smoke");
    fs::create_dir_all(&starter_dir)?;
    for file in ["main.mo", "routes.mo"] {
        fs::copy(
            root.join("examples/arvo-starter").join(file),
            starter_dir.join(file),
        )?;
    }
    let starter_str = starter_dir.to_str().ok_or("utf8")?;
    for kit in ["arvo-auth", "arvo-web"] {
        let (status, _, stderr) = run_mo(&work, &["kit", "add", kit, "--dir", starter_str])?;
        assert_eq!(status, Some(0), "kit add {kit} failed: {stderr}");
    }
    let (status, stdout, stderr) = run_mo(&starter_dir, &["test", "--seconds", "10", "main.mo"])?;
    assert_eq!(
        status,
        Some(0),
        "arvo-starter assembled via mo kit add must pass mo test:\n{stdout}\n{stderr}"
    );

    let single_step_dir = work.join("single-step-web");
    let single_step_str = single_step_dir.to_str().ok_or("utf8")?;
    let (status, stdout, stderr) = run_mo(
        &work,
        &["kit", "add", "arvo-web", "--dir", single_step_str, "--json"],
    )?;
    assert_eq!(status, Some(0), "transitive kit add failed: {stderr}");
    assert!(
        stdout.contains("\"kit\":\"arvo-auth\"") && stdout.contains("\"kit\":\"arvo-web\""),
        "{stdout}"
    );
    assert!(single_step_dir.join("auth.mo").exists());
    assert!(single_step_dir.join("inertia.mo").exists());

    let multi_dir = work.join("multi-kit-add");
    let multi_str = multi_dir.to_str().ok_or("utf8")?;
    let (status, stdout, stderr) = run_mo(
        &work,
        &[
            "kit",
            "add",
            "arvo-auth",
            "arvo-web",
            "worker-pool",
            "--dir",
            multi_str,
        ],
    )?;
    assert_eq!(status, Some(0), "multi kit add failed: {stderr}");
    assert!(
        stdout.contains("added kit arvo-auth")
            && stdout.contains("added kit arvo-web")
            && stdout.contains("added kit worker-pool"),
        "{stdout}"
    );
    assert!(multi_dir.join("jobs.mo").exists());
    assert!(multi_dir.join("inertia.mo").exists());

    let conflict_dir = work.join("atomic-conflict");
    fs::create_dir_all(&conflict_dir)?;
    fs::write(conflict_dir.join("inertia.mo"), "module Inertia\n")?;
    let conflict_str = conflict_dir.to_str().ok_or("utf8")?;
    let (status, _, stderr) = run_mo(
        &work,
        &["kit", "add", "arvo-auth", "arvo-web", "--dir", conflict_str],
    )?;
    assert_eq!(status, Some(1), "conflicting multi-kit add must fail");
    assert!(stderr.contains("without --force"), "{stderr}");
    assert!(
        !conflict_dir.join("auth.mo").exists(),
        "atomic preflight must prevent writing first kit when second kit conflicts"
    );

    let _ = fs::remove_dir_all(&work);
    Ok(())
}

const GOOD_SLUGIFY: &str = r#"module Slugify
expose Options(..), default_options, slugify, slugify_with

struct Options
  separator: Char
  max_length: Int
end

fn default_options() : Options
  Options(separator: '-', max_length: 0)
end

fn slugify(input: Text) : Text
  slugify_with(input, default_options())
end

fn slugify_with(input: Text, opts: Options) : Text
  var out: List(Char) = []
  var pending_sep = false
  for ch in input.ascii_lowercase.chars
    is_alnum = (ch >= 'a' and ch <= 'z') or (ch >= '0' and ch <= '9')
    if is_alnum
      if pending_sep and not out.empty?
        out = out.append(opts.separator)
      end
      out = out.append(ch)
      pending_sep = false
    else
      pending_sep = true
    end
  end
  if opts.max_length > 0 and out.size > opts.max_length
    out = out.take(opts.max_length)
    while out.last == Some(opts.separator)
      (_, rest) = out.pop_last
      out = rest
    end
  end
  Text.from_chars(out)
end
"#;

const GOOD_LRU_CACHE: &str = r#"module LruCache
expose LruCache, new, size, capacity, get, put, remove, keys

struct LruCache(K, V)
  cap: Int
  entries: List((K, V))
end

fn new[K, V](cap: Int) : LruCache(K, V)
  bounded = if cap < 0: 0 else: cap
  LruCache(cap: bounded, entries: [])
end

fn size[K, V](cache: LruCache(K, V)) : Int
  cache.entries.size
end

fn capacity[K, V](cache: LruCache(K, V)) : Int
  cache.cap
end

fn get[K, V](cache: LruCache(K, V), key: K) : (Option(V), LruCache(K, V)) where K: Equal
  var found: Option(V) = None
  var rest: List((K, V)) = []
  for entry in cache.entries
    if entry.0 == key
      found = Some(entry.1)
    else
      rest = rest.append(entry)
    end
  end
  case found
    None: (None, cache)
    Some(val): (Some(val), LruCache(cap: cache.cap, entries: rest.append((key, val))))
  end
end

fn put[K, V](cache: LruCache(K, V), key: K, value: V) : LruCache(K, V) where K: Equal
  return LruCache(cap: 0, entries: []) if cache.cap == 0
  var rest: List((K, V)) = []
  for entry in cache.entries
    if entry.0 != key
      rest = rest.append(entry)
    end
  end
  updated = rest.append((key, value))
  trimmed = if updated.size > cache.cap: updated.drop(1) else: updated
  LruCache(cap: cache.cap, entries: trimmed)
end

fn remove[K, V](cache: LruCache(K, V), key: K) : LruCache(K, V) where K: Equal
  var rest: List((K, V)) = []
  for entry in cache.entries
    if entry.0 != key
      rest = rest.append(entry)
    end
  end
  LruCache(cap: cache.cap, entries: rest)
end

fn keys[K, V](cache: LruCache(K, V)) : List(K)
  cache.entries.map(fn(e) e.0 end)
end
"#;

#[test]
fn mo_check_recipe_verifies_slugify_and_lru_cache_and_rejects_violations()
-> Result<(), Box<dyn Error>> {
    let root = repo_root();
    let work = scratch("recipes");
    let slug_recipe = root.join("recipes/slugify");
    let lru_recipe = root.join("recipes/lru-cache");

    let good_slug = work.join("slugify.mo");
    fs::write(&good_slug, GOOD_SLUGIFY)?;
    let (status, stdout, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            slug_recipe.to_str().ok_or("utf8")?,
            good_slug.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(
        status,
        Some(0),
        "valid slugify must pass:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("recipe slugify (Slugify) passed"),
        "{stdout}"
    );

    let (status, stdout, stderr) = run_mo(
        &work,
        &[
            "check",
            "--json",
            "--recipe",
            slug_recipe.join("recipe.toml").to_str().ok_or("utf8")?,
            good_slug.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(0), "{stderr}");
    assert!(
        stdout.contains("\"record\":\"recipe-check\"") && stdout.contains("\"verdict\":\"pass\""),
        "{stdout}"
    );

    let good_lru = work.join("lru-cache.mo");
    fs::write(&good_lru, GOOD_LRU_CACHE)?;
    let (status, stdout, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            lru_recipe.to_str().ok_or("utf8")?,
            good_lru.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(
        status,
        Some(0),
        "valid lru-cache must pass:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("recipe lru-cache (LruCache) passed"),
        "{stdout}"
    );

    let missing_export = work.join("missing.mo");
    fs::write(
        &missing_export,
        GOOD_SLUGIFY.replace(
            "expose Options(..), default_options, slugify, slugify_with",
            "expose Options(..), slugify",
        ),
    )?;
    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            slug_recipe.to_str().ok_or("utf8")?,
            missing_export.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1), "missing export must fail");
    assert!(!stderr.is_empty());

    let wrong_sig = work.join("wrong-sig.mo");
    fs::write(
        &wrong_sig,
        GOOD_SLUGIFY.replace(
            "fn slugify(input: Text) : Text\n  slugify_with(input, default_options())\nend",
            "fn slugify(input: Text) : Int\n  input.byte_count\nend",
        ),
    )?;
    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            slug_recipe.to_str().ok_or("utf8")?,
            wrong_sig.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1), "signature mismatch must fail");
    assert!(stderr.contains("error E"), "{stderr}");

    let disallowed_cap = work.join("cap-escape.mo");
    fs::write(
        &disallowed_cap,
        format!("{GOOD_SLUGIFY}\nfn sneaky(net: Network) : Network\n  net\nend\n"),
    )?;
    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            slug_recipe.to_str().ok_or("utf8")?,
            disallowed_cap.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1), "disallowed capability must fail");
    assert!(
        stderr.contains("error E1111") && stderr.contains("Network is not in allow = []"),
        "{stderr}"
    );

    let buggy_behavior = work.join("buggy.mo");
    fs::write(
        &buggy_behavior,
        "module Slugify\nexpose Options(..), default_options, slugify, slugify_with\n\nstruct Options\n  separator: Char\n  max_length: Int\nend\n\nfn default_options() : Options\n  Options(separator: '-', max_length: 0)\nend\n\nfn slugify(input: Text) : Text\n  input\nend\n\nfn slugify_with(input: Text, _opts: Options) : Text\n  input\nend\n",
    )?;
    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            slug_recipe.to_str().ok_or("utf8")?,
            buggy_behavior.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1), "violated promise/test must fail");
    assert!(
        stderr.contains("failed") && stderr.contains("recipe slugify"),
        "{stderr}"
    );

    let omit_allow_dir = work.join("omit-allow-recipe");
    fs::create_dir_all(&omit_allow_dir)?;
    fs::write(
        omit_allow_dir.join("recipe.toml"),
        "[recipe]\nname = \"pure-default\"\nmodule = \"Pure\"\nexports = [\"ping\"]\n",
    )?;
    fs::write(
        omit_allow_dir.join("spec.mo"),
        "module Spec\nuse Pure\n\ntest \"ping\"\n  assert Pure.ping() == \"pong\"\nend\n",
    )?;
    let impure = work.join("impure.mo");
    fs::write(
        &impure,
        "module Pure\nexpose ping\n\nfn ping() : Text\n  \"pong\"\nend\n\nfn leak(f: Files) : Files\n  f\nend\n",
    )?;
    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            omit_allow_dir.to_str().ok_or("utf8")?,
            impure.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1), "omitted allow must default to []");
    assert!(
        stderr.contains("error E1111") && stderr.contains("Files is not in allow = []"),
        "{stderr}"
    );

    let _ = fs::remove_dir_all(&work);
    Ok(())
}

#[test]
fn kit_and_recipe_security_and_cli_regressions() -> Result<(), Box<dyn Error>> {
    let root = repo_root();
    let work = scratch("regressions");

    let (status, _, stderr) = run_mo(&work, &["kit"])?;
    assert_eq!(
        status,
        Some(2),
        "mo kit without subcommand must exit 2: {stderr}"
    );
    assert!(stderr.contains("usage: mo kit"), "{stderr}");

    let (status, _, stderr) = run_mo(&work, &["kit", "list", "extra"])?;
    assert_eq!(status, Some(2), "mo kit list extra must exit 2: {stderr}");

    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            root.join("recipes/slugify").to_str().ok_or("utf8")?,
            "--emit=core",
            "dummy.mo",
        ],
    )?;
    assert_eq!(
        status,
        Some(2),
        "--recipe + --emit=core must exit 2: {stderr}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let victim = work.join("victim.txt");
        fs::write(&victim, "DO NOT OVERWRITE")?;
        let sym_dest = work.join("sym-dest");
        fs::create_dir_all(&sym_dest)?;
        symlink(&victim, sym_dest.join("auth.mo"))?;
        let (status, _, stderr) = run_mo(
            &work,
            &[
                "kit",
                "add",
                "arvo-auth",
                "--dir",
                sym_dest.to_str().ok_or("utf8")?,
                "--force",
            ],
        )?;
        assert_eq!(
            status,
            Some(1),
            "--force must refuse symlink target: {stderr}"
        );
        assert_eq!(fs::read_to_string(&victim)?, "DO NOT OVERWRITE");

        let real_dir = work.join("real-dest");
        fs::create_dir_all(&real_dir)?;
        let dir_link = work.join("dir-link");
        symlink(&real_dir, &dir_link)?;
        let (status, _, stderr) = run_mo(
            &work,
            &[
                "kit",
                "add",
                "mcp-service",
                "--dir",
                dir_link.to_str().ok_or("utf8")?,
            ],
        )?;
        assert_eq!(
            status,
            Some(0),
            "--dir symlink to existing dir must work: {stderr}"
        );
    }

    let dup_recipe = work.join("dup-recipe");
    fs::create_dir_all(&dup_recipe)?;
    fs::write(
        dup_recipe.join("recipe.toml"),
        "[recipe]\nname = \"dup\"\nmodule = \"Dup\"\nallow = []\nallow = [\"Files\"]\nexports = [\"f\"]\n",
    )?;
    fs::write(dup_recipe.join("spec.mo"), "module Spec\n")?;
    let dummy = work.join("dup.mo");
    fs::write(&dummy, "module Dup\nexpose f\nfn f() : Int\n  1\nend\n")?;
    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            dup_recipe.to_str().ok_or("utf8")?,
            dummy.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1), "duplicate allow key must fail: {stderr}");
    assert!(stderr.contains("duplicate key"), "{stderr}");

    let vacuous_slug = work.join("vacuous-slug.mo");
    fs::write(
        &vacuous_slug,
        GOOD_SLUGIFY.replace(
            "fn slugify_with(input: Text, opts: Options) : Text",
            "fn slugify_with(input: Text, opts: Options) : Text\n  return \"\" if opts.max_length > 0",
        ),
    )?;
    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            root.join("recipes/slugify").to_str().ok_or("utf8")?,
            vacuous_slug.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(
        status,
        Some(1),
        "broken slugify returning empty for max_length > 0 must fail: {stderr}"
    );

    let cap_escape = work.join("cap-json.mo");
    fs::write(
        &cap_escape,
        format!("{GOOD_SLUGIFY}\nfn sneaky(net: Network) : Network\n  net\nend\n"),
    )?;
    let (status, stdout, _) = run_mo(
        &work,
        &[
            "check",
            "--json",
            "--recipe",
            root.join("recipes/slugify").to_str().ok_or("utf8")?,
            cap_escape.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1));
    let first_line = stdout.lines().next().unwrap_or("");
    assert!(
        first_line.starts_with("{\"record\":\"version\",")
            && first_line.contains("\"command\":\"check\"")
            && stdout.contains("\"code\":\"E1111\""),
        "JSON check failure must start with version record and include E1111:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&work);
    Ok(())
}

#[test]
fn recipe_and_kit_manifest_parser_rejects_malformed_and_hostile_inputs()
-> Result<(), Box<dyn Error>> {
    let work = scratch("manifest-neg");
    let dummy = work.join("demo.mo");
    fs::write(&dummy, "module Demo\nexpose f\nfn f() : Int\n  1\nend\n")?;

    let bad_manifests: &[(&str, &str)] = &[
        ("missing-section", "name = \"x\"\n"),
        ("unknown-section", "[other]\nname = \"x\"\n"),
        ("bad-quote", "[recipe]\nname = unquoted\n"),
        ("bad-escape", "[recipe]\nname = \"a\\x\"\n"),
        (
            "bad-list",
            "[recipe]\nname = \"a\"\nmodule = \"Demo\"\nallow = \"not-list\"\nexports = [\"f\"]\n",
        ),
        (
            "unterminated-list",
            "[recipe]\nname = \"a\"\nmodule = \"Demo\"\nallow = [\"Files]\nexports = [\"f\"]\n",
        ),
        (
            "unknown-cap",
            "[recipe]\nname = \"a\"\nmodule = \"Demo\"\nallow = [\"BogusCap\"]\nexports = [\"f\"]\n",
        ),
        ("missing-fields", "[recipe]\nname = \"a\"\n"),
        (
            "missing-spec",
            "[recipe]\nname = \"a\"\nmodule = \"Demo\"\nallow = []\nexports = [\"f\"]\nspec = \"nope.mo\"\n",
        ),
        (
            "traversal-spec",
            "[recipe]\nname = \"a\"\nmodule = \"Demo\"\nallow = []\nexports = [\"f\"]\nspec = \"../escape.mo\"\n",
        ),
        (
            "unknown-key",
            "[recipe]\nname = \"a\"\nmodule = \"Demo\"\nallow = []\nexports = [\"f\"]\nextra = \"bad\"\n",
        ),
    ];
    for (tag, toml) in bad_manifests {
        let rdir = work.join(format!("r-{tag}"));
        fs::create_dir_all(&rdir)?;
        fs::write(rdir.join("recipe.toml"), toml)?;
        let (status, _, stderr) = run_mo(
            &work,
            &[
                "check",
                "--recipe",
                rdir.to_str().ok_or("utf8")?,
                dummy.to_str().ok_or("utf8")?,
            ],
        )?;
        assert_eq!(status, Some(1), "recipe {tag} must fail; stderr={stderr}");
    }

    let missing_export_dir = work.join("r-missing-export");
    fs::create_dir_all(&missing_export_dir)?;
    fs::write(
        missing_export_dir.join("recipe.toml"),
        "[recipe]\nname = \"a\"\nmodule = \"Demo\"\nallow = []\nexports = [\"f\", \"missing_fn\"]\n",
    )?;
    fs::write(
        missing_export_dir.join("spec.mo"),
        "module Spec\nuse Demo\ntest \"t\"\n  assert Demo.f() == 1\nend\n",
    )?;
    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            missing_export_dir.to_str().ok_or("utf8")?,
            dummy.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1), "missing export must fail: {stderr}");

    let bad_kits: &[(&str, &str)] = &[
        (
            "missing-name",
            "[kit]\nsummary = \"x\"\nfiles = [\"a.mo\"]\n",
        ),
        (
            "empty-files",
            "[kit]\nname = \"k\"\nsummary = \"x\"\nfiles = []\n",
        ),
        (
            "traversal-file",
            "[kit]\nname = \"k\"\nsummary = \"x\"\nfiles = [\"../evil.mo\"]\n",
        ),
        (
            "missing-file",
            "[kit]\nname = \"k\"\nsummary = \"x\"\nfiles = [\"absent.mo\"]\n",
        ),
        (
            "bad-cap",
            "[kit]\nname = \"k\"\nsummary = \"x\"\ncapabilities = [\"Nope\"]\nfiles = [\"a.mo\"]\n",
        ),
    ];
    for (tag, toml) in bad_kits {
        let kdir = work.join(format!("k-{tag}"));
        fs::create_dir_all(&kdir)?;
        fs::write(kdir.join("kit.toml"), toml)?;
        let (status, _, stderr) = run_mo(
            &work,
            &["kit", "add", "--from", kdir.to_str().ok_or("utf8")?],
        )?;
        assert_eq!(status, Some(1), "kit {tag} must fail; stderr={stderr}");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real_r = work.join("r-real");
        fs::create_dir_all(&real_r)?;
        fs::write(
            real_r.join("recipe.toml"),
            "[recipe]\nname = \"a\"\nmodule = \"Demo\"\nallow = []\nexports = [\"f\"]\n",
        )?;
        let sym_r = work.join("r-symlink");
        symlink(&real_r, &sym_r)?;
        let (status, _, stderr) = run_mo(
            &work,
            &[
                "check",
                "--recipe",
                sym_r.to_str().ok_or("utf8")?,
                dummy.to_str().ok_or("utf8")?,
            ],
        )?;
        assert_eq!(status, Some(1), "symlinked recipe dir must fail: {stderr}");
    }

    let _ = fs::remove_dir_all(&work);
    Ok(())
}

#[test]
fn mo_check_recipe_rejects_actor_conflict_and_missing_dir() -> Result<(), Box<dyn Error>> {
    let root = repo_root();
    let work = scratch("recipe-conflicts");
    let slug_recipe = root.join("recipes/slugify");
    let target = work.join("slugify.mo");
    fs::write(&target, GOOD_SLUGIFY)?;

    let (status, _, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            slug_recipe.to_str().ok_or("utf8")?,
            "--actor",
            "A",
            target.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(
        status,
        Some(2),
        "--recipe with --actor must fail usage: {stderr}"
    );
    assert!(
        stderr.contains("--recipe") || stderr.contains("--actor"),
        "expected conflict diagnostic on stderr, got: {stderr}"
    );

    let missing_dir = work.join("no-such-recipe");
    let (status, stdout, stderr) = run_mo(
        &work,
        &[
            "check",
            "--recipe",
            missing_dir.to_str().ok_or("utf8")?,
            "--json",
            target.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_eq!(status, Some(1), "missing recipe dir must fail: {stderr}");
    assert!(
        stdout.contains("recipe") || stderr.contains("recipe"),
        "expected recipe error message; stdout={stdout} stderr={stderr}"
    );

    let _ = fs::remove_dir_all(&work);
    Ok(())
}
