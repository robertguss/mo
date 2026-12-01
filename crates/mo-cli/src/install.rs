//! `mo install` implementation (`src/tools/install.c` parity).

use std::env;
use std::fs;
#[cfg(feature = "experimental-gui")]
use std::fs::File;
#[cfg(feature = "experimental-gui")]
use std::io::Read;
use std::io::Write;

use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_LIMIT_HOST_PATH_SIZE, MO_LIMIT_INSTALL_NAME, MO_LIMIT_INSTALL_SCRIPT, MO_LIMIT_PATH_SIZE,
};

use crate::cli::{Cli, valid_install_name};
use crate::fs_util::{
    bytes_to_path, io_error_message, names_a_source, os_str_to_bytes, path_to_bytes,
    write_atomic_file,
};
#[cfg(feature = "experimental-gui")]
use crate::fs_util::{copy_atomic_file, lstat_regular};
use crate::identity::executable_path;

fn install_error(diags: &mut DiagBag, message: &str, detail: Option<&[u8]>) {
    let mut d = Diagnostic::new(ErrorCode::ToolPipeline, Span::NONE, message);
    if let Some(lbl) = detail {
        d = d.with_primary_text(lbl);
    }
    let _ = diags.push(d);
}

/// Derives a valid tool name from `source_path` (`src/tools/install.c:derive_tool_name`).
///
/// For `main.mo`, uses the canonical parent directory name; otherwise strips `.mo`.
#[must_use]
pub fn derive_tool_name(source_path: &[u8]) -> Option<String> {
    let slash = source_path.iter().rposition(|&b| b == b'/');
    let base = match slash {
        Some(pos) => &source_path[pos + 1..],
        None => source_path,
    };
    if base == b"main.mo" {
        let parent_bytes: Vec<u8> = match slash {
            None => b".".to_vec(),
            Some(0) => b"/".to_vec(),
            Some(pos) => {
                if (pos as u64) >= MO_LIMIT_PATH_SIZE {
                    return None;
                }
                source_path[..pos].to_vec()
            }
        };
        let resolved_bytes = fs::canonicalize(bytes_to_path(&parent_bytes))
            .map(|p| path_to_bytes(&p))
            .unwrap_or(parent_bytes);
        let dir_name = match resolved_bytes.iter().rposition(|&b| b == b'/') {
            Some(pos) => &resolved_bytes[pos + 1..],
            None => resolved_bytes.as_slice(),
        };
        if !valid_install_name(dir_name) {
            return None;
        }
        return std::str::from_utf8(dir_name).ok().map(str::to_string);
    }
    let stem = base.strip_suffix(b".mo").unwrap_or(base);
    if stem.is_empty() || (stem.len() as u64) > MO_LIMIT_INSTALL_NAME || !valid_install_name(stem) {
        return None;
    }
    std::str::from_utf8(stem).ok().map(str::to_string)
}

fn mkdir_parents(dir: &[u8]) -> Result<(), String> {
    let mut len = dir.len();
    if len == 0 || (len as u64) >= MO_LIMIT_HOST_PATH_SIZE {
        return Err("File name too long".to_string());
    }
    while len > 1 && dir[len - 1] == b'/' {
        len -= 1;
    }
    let trimmed = &dir[..len];
    let start = usize::from(trimmed[0] == b'/');
    for i in start..=trimmed.len() {
        if i < trimmed.len() && trimmed[i] != b'/' {
            continue;
        }
        let prefix = &trimmed[..i];
        let p = bytes_to_path(prefix);
        match fs::metadata(p.as_ref()) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err("Not a directory".to_string());
                }
            }
            Err(_) => {
                if let Err(err) = fs::create_dir(p.as_ref())
                    && err.kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(io_error_message(&err));
                }
            }
        }
    }
    Ok(())
}

fn resolve_existing_dir(path: &[u8]) -> Result<Vec<u8>, String> {
    let resolved = fs::canonicalize(bytes_to_path(path)).map_err(|e| io_error_message(&e))?;
    let meta = fs::metadata(&resolved).map_err(|e| io_error_message(&e))?;
    if !meta.is_dir() {
        return Err("Not a directory".to_string());
    }
    let bytes = path_to_bytes(&resolved);
    if bytes.is_empty() || (bytes.len() as u64) >= MO_LIMIT_HOST_PATH_SIZE {
        return Err("File name too long".to_string());
    }
    Ok(bytes)
}

fn append_bytes(buf: &mut Vec<u8>, limit: usize, data: &[u8]) -> bool {
    if data.len() > limit.saturating_sub(buf.len()) {
        return false;
    }
    buf.extend_from_slice(data);
    true
}

fn append_shell_quoted(buf: &mut Vec<u8>, limit: usize, s: &[u8]) -> bool {
    if !append_bytes(buf, limit, b"'") {
        return false;
    }
    for &b in s {
        if b == b'\'' {
            if !append_bytes(buf, limit, b"'\\''") {
                return false;
            }
        } else if !append_bytes(buf, limit, &[b]) {
            return false;
        }
    }
    append_bytes(buf, limit, b"'")
}

#[cfg(feature = "experimental-gui")]
fn join_path(dir: &[u8], child: &str) -> Result<Vec<u8>, ()> {
    let mut out = Vec::with_capacity(dir.len() + 1 + child.len());
    out.extend_from_slice(dir);
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(child.as_bytes());
    if (out.len() as u64) >= MO_LIMIT_HOST_PATH_SIZE {
        return Err(());
    }
    Ok(out)
}

#[cfg(feature = "experimental-gui")]
fn ensure_resolved_dir(dir: &[u8], desc: &str, diags: &mut DiagBag) -> Option<Vec<u8>> {
    if (dir.len() as u64) >= MO_LIMIT_HOST_PATH_SIZE || dir.is_empty() {
        install_error(diags, "install directory path is too long", Some(dir));
        return None;
    }
    if let Err(err) = mkdir_parents(dir) {
        install_error(
            diags,
            &format!("could not create {desc}"),
            Some(err.as_bytes()),
        );
        return None;
    }
    match resolve_existing_dir(dir) {
        Ok(r) => Some(r),
        Err(err) => {
            install_error(
                diags,
                &format!("could not resolve {desc}"),
                Some(err.as_bytes()),
            );
            None
        }
    }
}

#[cfg(feature = "experimental-gui")]
fn validate_png_icon(icon_path: &[u8], diags: &mut DiagBag) -> Result<Vec<u8>, ()> {
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    if lstat_regular(icon_path).is_none() {
        install_error(diags, "could not open --icon PNG file", Some(icon_path));
        return Err(());
    }
    let resolved = match fs::canonicalize(bytes_to_path(icon_path)) {
        Ok(p) => path_to_bytes(&p),
        Err(err) => {
            install_error(
                diags,
                "could not resolve --icon PNG file",
                Some(io_error_message(&err).as_bytes()),
            );
            return Err(());
        }
    };
    let mut f = match File::open(bytes_to_path(&resolved).as_ref()) {
        Ok(file) => file,
        Err(err) => {
            install_error(
                diags,
                "could not read --icon PNG file",
                Some(io_error_message(&err).as_bytes()),
            );
            return Err(());
        }
    };
    let mut magic = [0u8; 8];
    if f.read_exact(&mut magic).is_err() || magic != PNG_MAGIC {
        install_error(diags, "--icon must be a valid PNG file", Some(icon_path));
        return Err(());
    }
    Ok(resolved)
}

fn build_script_with_paths(
    local_mo_rel: &str,
    bc_rel: &str,
    fallback_mo: &[u8],
    baked_root: Option<&[u8]>,
    baked_state: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let limit = MO_LIMIT_INSTALL_SCRIPT as usize;
    let compiler_mo = if fallback_mo.is_empty() {
        b"mo".as_slice()
    } else {
        fallback_mo
    };
    let mut script = Vec::with_capacity(512);
    let ok = append_bytes(
        &mut script,
        limit,
        b"#!/bin/sh\ndir=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\nif [ -x \"$dir/",
    ) && append_bytes(&mut script, limit, local_mo_rel.as_bytes())
        && append_bytes(&mut script, limit, b"\" ]; then\n  mo_bin=\"$dir/")
        && append_bytes(&mut script, limit, local_mo_rel.as_bytes())
        && append_bytes(&mut script, limit, b"\"\nelif [ -x ")
        && append_shell_quoted(&mut script, limit, compiler_mo)
        && append_bytes(&mut script, limit, b" ]; then\n  mo_bin=")
        && append_shell_quoted(&mut script, limit, compiler_mo)
        && append_bytes(&mut script, limit, b"\nelse\n  mo_bin=mo\nfi\nroot_arg=")
        && append_shell_quoted(&mut script, limit, baked_root.unwrap_or(b""))
        && append_bytes(&mut script, limit, b"\nstate_arg=")
        && append_shell_quoted(&mut script, limit, baked_state.unwrap_or(b""))
        && append_bytes(
            &mut script,
            limit,
            b"\nwhile [ $# -gt 0 ]; do\n\
              case \"$1\" in\n\
                --mo-root)\n\
                  [ $# -ge 2 ] || exec \"$mo_bin\" run --root\n\
                  root_arg=$2\n\
                  shift 2\n\
                  ;;\n\
                --mo-state-dir)\n\
                  [ $# -ge 2 ] || exec \"$mo_bin\" run --state-dir\n\
                  state_arg=$2\n\
                  shift 2\n\
                  ;;\n\
                *)\n\
                  break\n\
                  ;;\n\
              esac\n\
            done\n\
            set -- \"$dir/",
        )
        && append_bytes(&mut script, limit, bc_rel.as_bytes())
        && append_bytes(
            &mut script,
            limit,
            b"\" \"$@\"\n\
              if [ -n \"$state_arg\" ]; then\n\
                set -- --state-dir \"$state_arg\" \"$@\"\n\
              fi\n\
              if [ -n \"$root_arg\" ]; then\n\
                set -- --root \"$root_arg\" \"$@\"\n\
              fi\n\
              exec \"$mo_bin\" run \"$@\"\n",
        );
    if ok { Some(script) } else { None }
}

/// Builds the `/bin/sh` launcher script matching `src/tools/install.c:build_launcher_script`.
#[must_use]
pub fn build_launcher_script(
    tool_name: &str,
    fallback_mo: &[u8],
    baked_root: Option<&[u8]>,
    baked_state: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let bc_rel = format!(".mo-libexec/{tool_name}.bc");
    build_script_with_paths("mo", &bc_rel, fallback_mo, baked_root, baked_state)
}

#[cfg(feature = "experimental-gui")]
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(feature = "experimental-gui")]
fn desktop_exec_escape(path_str: &str) -> String {
    let mut out = String::with_capacity(path_str.len() + 2);
    out.push('"');
    for ch in path_str.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(feature = "experimental-gui")]
fn build_icns_from_png(png_bytes: &[u8]) -> Option<Vec<u8>> {
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    if png_bytes.len() < 24 || png_bytes[..8] != PNG_MAGIC {
        return None;
    }
    let width = if &png_bytes[12..16] == b"IHDR" {
        u32::from_be_bytes([png_bytes[16], png_bytes[17], png_bytes[18], png_bytes[19]])
    } else {
        256
    };
    let ostype = if width <= 128 {
        *b"ic07"
    } else if width <= 256 {
        *b"ic08"
    } else if width <= 512 {
        *b"ic09"
    } else {
        *b"ic10"
    };
    let entry_len = u32::try_from(8usize.checked_add(png_bytes.len())?).ok()?;
    let total_len = u32::try_from(8usize.checked_add(entry_len as usize)?).ok()?;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&ostype);
    out.extend_from_slice(&entry_len.to_be_bytes());
    out.extend_from_slice(png_bytes);
    Some(out)
}

/// Parameters controlling desktop application packaging under `--app`.
#[cfg(feature = "experimental-gui")]
pub struct AppBundleParams<'a> {
    pub tool_name: &'a str,
    pub dest_dir: &'a [u8],
    pub self_mo: &'a [u8],
    pub baked_root: Option<&'a [u8]>,
    pub baked_state: Option<&'a [u8]>,
    pub standalone: bool,
    pub icon_src: Option<&'a [u8]>,
}

/// Creates a macOS `<tool_name>.app` bundle inside `params.dest_dir`.
#[cfg(feature = "experimental-gui")]
pub fn install_macos_app_bundle(
    params: &AppBundleParams<'_>,
    sources: &SourceMap,
    wire: &[u8],
    diags: &mut DiagBag,
) -> Option<Vec<u8>> {
    let real_dest = ensure_resolved_dir(params.dest_dir, "app install directory", diags)?;
    let bundle_name = format!("{}.app", params.tool_name);
    let Ok(app_dir_raw) = join_path(&real_dest, &bundle_name) else {
        install_error(
            diags,
            "installed app path is too long",
            Some(params.tool_name.as_bytes()),
        );
        return None;
    };
    let Ok(contents_raw) = join_path(&app_dir_raw, "Contents") else {
        install_error(
            diags,
            "installed app path is too long",
            Some(params.tool_name.as_bytes()),
        );
        return None;
    };
    let Ok(macos_raw) = join_path(&contents_raw, "MacOS") else {
        install_error(
            diags,
            "installed app path is too long",
            Some(params.tool_name.as_bytes()),
        );
        return None;
    };
    let Ok(res_raw) = join_path(&contents_raw, "Resources") else {
        install_error(
            diags,
            "installed app path is too long",
            Some(params.tool_name.as_bytes()),
        );
        return None;
    };

    let macos_dir = ensure_resolved_dir(&macos_raw, "Contents/MacOS directory", diags)?;
    let res_dir = ensure_resolved_dir(&res_raw, "Contents/Resources directory", diags)?;
    let contents_dir = ensure_resolved_dir(&contents_raw, "Contents directory", diags)?;
    let app_dir = ensure_resolved_dir(&app_dir_raw, "app bundle directory", diags)?;

    let Ok(plist_path) = join_path(&contents_dir, "Info.plist") else {
        install_error(
            diags,
            "installed app path is too long",
            Some(params.tool_name.as_bytes()),
        );
        return None;
    };
    let Ok(launcher_path) = join_path(&macos_dir, params.tool_name) else {
        install_error(
            diags,
            "installed app path is too long",
            Some(params.tool_name.as_bytes()),
        );
        return None;
    };
    let Ok(bc_path) = join_path(&res_dir, &format!("{}.bc", params.tool_name)) else {
        install_error(
            diags,
            "installed app path is too long",
            Some(params.tool_name.as_bytes()),
        );
        return None;
    };
    if names_a_source(&plist_path, sources)
        || names_a_source(&launcher_path, sources)
        || names_a_source(&bc_path, sources)
    {
        install_error(
            diags,
            "installed app can't replace a source file",
            Some(&app_dir),
        );
        return None;
    }

    let bc_rel = format!("../Resources/{}.bc", params.tool_name);
    let Some(script) = build_script_with_paths(
        "mo",
        &bc_rel,
        params.self_mo,
        params.baked_root,
        params.baked_state,
    ) else {
        install_error(
            diags,
            "launcher script exceeds output budget",
            Some(params.tool_name.as_bytes()),
        );
        return None;
    };

    if let Err(err) = write_atomic_file(&res_dir, params.tool_name, &bc_path, wire, 0o644) {
        install_error(
            diags,
            "bytecode could not be installed",
            Some(err.as_bytes()),
        );
        return None;
    }
    if let Err(err) =
        write_atomic_file(&macos_dir, params.tool_name, &launcher_path, &script, 0o755)
    {
        install_error(
            diags,
            "launcher could not be installed",
            Some(err.as_bytes()),
        );
        return None;
    }

    if params.standalone {
        let Ok(mo_dest) = join_path(&macos_dir, "mo") else {
            install_error(
                diags,
                "installed app path is too long",
                Some(params.tool_name.as_bytes()),
            );
            return None;
        };
        if names_a_source(&mo_dest, sources) {
            install_error(
                diags,
                "installed app can't replace a source file",
                Some(&mo_dest),
            );
            return None;
        }
        if let Err(err) = copy_atomic_file(&macos_dir, "mo", params.self_mo, &mo_dest, 0o755) {
            install_error(
                diags,
                "standalone mo runtime could not be bundled",
                Some(err.as_bytes()),
            );
            return None;
        }
    }

    if let Some(icon_src) = params.icon_src {
        let Ok(icon_dest) = join_path(&res_dir, &format!("{}.icns", params.tool_name)) else {
            install_error(
                diags,
                "installed app path is too long",
                Some(params.tool_name.as_bytes()),
            );
            return None;
        };
        if names_a_source(&icon_dest, sources) {
            install_error(
                diags,
                "installed app can't replace a source file",
                Some(&icon_dest),
            );
            return None;
        }
        let png_bytes = match fs::read(bytes_to_path(icon_src).as_ref()) {
            Ok(b) => b,
            Err(err) => {
                install_error(
                    diags,
                    "icon could not be read",
                    Some(io_error_message(&err).as_bytes()),
                );
                return None;
            }
        };
        let Some(icns_bytes) = build_icns_from_png(&png_bytes) else {
            install_error(diags, "--icon must be a valid PNG file", Some(icon_src));
            return None;
        };
        if let Err(err) =
            write_atomic_file(&res_dir, params.tool_name, &icon_dest, &icns_bytes, 0o644)
        {
            install_error(diags, "icon could not be installed", Some(err.as_bytes()));
            return None;
        }
    }

    let esc = xml_escape(params.tool_name);
    let icon_entry = if params.icon_src.is_some() {
        format!("  <key>CFBundleIconFile</key>\n  <string>{esc}.icns</string>\n")
    } else {
        String::new()
    };
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
           <key>CFBundleName</key>\n\
           <string>{esc}</string>\n\
           <key>CFBundleDisplayName</key>\n\
           <string>{esc}</string>\n\
           <key>CFBundleIdentifier</key>\n\
           <string>dev.mo.app.{esc}</string>\n\
           <key>CFBundleExecutable</key>\n\
           <string>{esc}</string>\n\
           <key>CFBundlePackageType</key>\n\
           <string>APPL</string>\n\
           <key>CFBundleShortVersionString</key>\n\
           <string>1.0</string>\n\
           <key>NSHighResolutionCapable</key>\n\
           <true/>\n\
         {icon_entry}</dict>\n\
         </plist>\n"
    );
    if let Err(err) = write_atomic_file(
        &contents_dir,
        params.tool_name,
        &plist_path,
        plist.as_bytes(),
        0o644,
    ) {
        install_error(
            diags,
            "Info.plist could not be written",
            Some(err.as_bytes()),
        );
        return None;
    }

    Some(app_dir)
}

#[cfg(feature = "experimental-gui")]
fn install_linux_desktop_app(
    bin_dir_opt: Option<&[u8]>,
    params: &AppBundleParams<'_>,
    sources: &SourceMap,
    wire: &[u8],
    diags: &mut DiagBag,
) -> Option<Vec<u8>> {
    let tool_name = params.tool_name;
    let home_bytes = || -> Option<Vec<u8>> {
        env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(|h| os_str_to_bytes(&h))
    };
    let (raw_bin, raw_apps, raw_icons) = match bin_dir_opt {
        Some(dir) => {
            let Ok(apps) = join_path(dir, "applications") else {
                install_error(diags, "install directory path is too long", Some(dir));
                return None;
            };
            let Ok(icons) = join_path(dir, "icons") else {
                install_error(diags, "install directory path is too long", Some(dir));
                return None;
            };
            (dir.to_vec(), apps, icons)
        }
        None => {
            let Some(home) = home_bytes() else {
                install_error(diags, "HOME is not set; pass --bin-dir DIR", None);
                return None;
            };
            let Ok(bin) = join_path(&home, ".local/bin") else {
                install_error(diags, "install directory path is too long", Some(&home));
                return None;
            };
            let data_home = env::var_os("XDG_DATA_HOME")
                .filter(|d| !d.is_empty())
                .map(|d| os_str_to_bytes(&d))
                .or_else(|| join_path(&home, ".local/share").ok());
            let Some(data_dir) = data_home else {
                install_error(diags, "install directory path is too long", Some(&home));
                return None;
            };
            let Ok(apps) = join_path(&data_dir, "applications") else {
                install_error(diags, "install directory path is too long", Some(&data_dir));
                return None;
            };
            let Ok(icons) = join_path(&data_dir, "icons/hicolor/256x256/apps") else {
                install_error(diags, "install directory path is too long", Some(&data_dir));
                return None;
            };
            (bin, apps, icons)
        }
    };

    let real_bin = ensure_resolved_dir(&raw_bin, "install directory", diags)?;
    let Ok(raw_libexec) = join_path(&real_bin, ".mo-libexec") else {
        install_error(diags, "install directory path is too long", Some(&real_bin));
        return None;
    };
    let libexec_dir = ensure_resolved_dir(&raw_libexec, ".mo-libexec directory", diags)?;
    let apps_dir = ensure_resolved_dir(&raw_apps, "applications directory", diags)?;

    let Ok(launcher_path) = join_path(&real_bin, tool_name) else {
        install_error(
            diags,
            "installed tool path is too long",
            Some(tool_name.as_bytes()),
        );
        return None;
    };
    let Ok(bc_path) = join_path(&libexec_dir, &format!("{tool_name}.bc")) else {
        install_error(
            diags,
            "installed tool path is too long",
            Some(tool_name.as_bytes()),
        );
        return None;
    };
    let Ok(desktop_path) = join_path(&apps_dir, &format!("{tool_name}.desktop")) else {
        install_error(
            diags,
            "installed tool path is too long",
            Some(tool_name.as_bytes()),
        );
        return None;
    };

    if names_a_source(&launcher_path, sources)
        || names_a_source(&bc_path, sources)
        || names_a_source(&desktop_path, sources)
    {
        install_error(
            diags,
            "installed app can't replace a source file",
            Some(&desktop_path),
        );
        return None;
    }

    let bc_rel = format!(".mo-libexec/{tool_name}.bc");
    let Some(script) = build_script_with_paths(
        ".mo-libexec/mo",
        &bc_rel,
        params.self_mo,
        params.baked_root,
        params.baked_state,
    ) else {
        install_error(
            diags,
            "launcher script exceeds output budget",
            Some(tool_name.as_bytes()),
        );
        return None;
    };

    if let Err(err) = write_atomic_file(&libexec_dir, tool_name, &bc_path, wire, 0o644) {
        install_error(
            diags,
            "bytecode could not be installed",
            Some(err.as_bytes()),
        );
        return None;
    }
    if let Err(err) = write_atomic_file(&real_bin, tool_name, &launcher_path, &script, 0o755) {
        install_error(
            diags,
            "launcher could not be installed",
            Some(err.as_bytes()),
        );
        return None;
    }

    if params.standalone {
        let Ok(mo_dest) = join_path(&libexec_dir, "mo") else {
            install_error(
                diags,
                "installed app path is too long",
                Some(tool_name.as_bytes()),
            );
            return None;
        };
        if names_a_source(&mo_dest, sources) {
            install_error(
                diags,
                "installed app can't replace a source file",
                Some(&mo_dest),
            );
            return None;
        }
        if let Err(err) = copy_atomic_file(&libexec_dir, "mo", params.self_mo, &mo_dest, 0o755) {
            install_error(
                diags,
                "standalone mo runtime could not be bundled",
                Some(err.as_bytes()),
            );
            return None;
        }
    }

    let mut icon_line = String::new();
    if let Some(icon_src_path) = params.icon_src {
        let icons_dir = ensure_resolved_dir(&raw_icons, "icons directory", diags)?;
        let Ok(icon_dest) = join_path(&icons_dir, &format!("{tool_name}.png")) else {
            install_error(
                diags,
                "installed app path is too long",
                Some(tool_name.as_bytes()),
            );
            return None;
        };
        if names_a_source(&icon_dest, sources) {
            install_error(
                diags,
                "installed app can't replace a source file",
                Some(&icon_dest),
            );
            return None;
        }
        if let Err(err) = copy_atomic_file(&icons_dir, tool_name, icon_src_path, &icon_dest, 0o644)
        {
            install_error(diags, "icon could not be installed", Some(err.as_bytes()));
            return None;
        }
        let Ok(icon_str) = std::str::from_utf8(&icon_dest) else {
            install_error(diags, "icon path must be UTF-8", Some(&icon_dest));
            return None;
        };
        icon_line = format!("Icon={icon_str}\n");
    }

    let Ok(launcher_str) = std::str::from_utf8(&launcher_path) else {
        install_error(diags, "launcher path must be UTF-8", Some(&launcher_path));
        return None;
    };
    let exec_val = desktop_exec_escape(launcher_str);
    let desktop_entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name={tool_name}\n\
         Exec={exec_val}\n\
         Terminal=false\n\
         Categories=Utility;\n\
         {icon_line}"
    );
    if let Err(err) = write_atomic_file(
        &apps_dir,
        tool_name,
        &desktop_path,
        desktop_entry.as_bytes(),
        0o644,
    ) {
        install_error(
            diags,
            ".desktop entry could not be written",
            Some(err.as_bytes()),
        );
        return None;
    }

    Some(desktop_path)
}

/// Installs compiled bytecode `.mo-libexec/<name>.bc` and its `/bin/sh` launcher
/// (`src/tools/install.c:mo_install_program`).
pub fn install_program(
    cli: &Cli,
    sources: &SourceMap,
    wire: &[u8],
    output: &mut dyn Write,
    diags: &mut DiagBag,
) {
    let tool_name = match &cli.install_name {
        Some(raw) => match std::str::from_utf8(raw) {
            Ok(s) => s.to_string(),
            Err(_) => {
                install_error(
                    diags,
                    "could not derive a valid tool name; pass --name NAME",
                    Some(raw),
                );
                return;
            }
        },
        None => {
            let source_path = cli.file(0);
            match derive_tool_name(source_path) {
                Some(name) => name,
                None => {
                    install_error(
                        diags,
                        "could not derive a valid tool name; pass --name NAME",
                        Some(source_path),
                    );
                    return;
                }
            }
        }
    };

    let baked_root = match &cli.root {
        Some(r) => match resolve_existing_dir(r) {
            Ok(resolved) => Some(resolved),
            Err(err) => {
                install_error(diags, "could not open --root folder", Some(err.as_bytes()));
                return;
            }
        },
        None => None,
    };
    let baked_state = match &cli.state_dir {
        Some(s) => match resolve_existing_dir(s) {
            Ok(resolved) => Some(resolved),
            Err(err) => {
                install_error(
                    diags,
                    "could not open --state-dir folder",
                    Some(err.as_bytes()),
                );
                return;
            }
        },
        None => None,
    };

    let self_mo = executable_path().unwrap_or_else(|| b"mo".to_vec());

    #[cfg(feature = "experimental-gui")]
    if cli.install_app {
        let icon_src = match &cli.install_icon {
            Some(raw_icon) => match validate_png_icon(raw_icon, diags) {
                Ok(resolved) => Some(resolved),
                Err(()) => return,
            },
            None => None,
        };
        let installed_target = if cfg!(target_os = "macos") {
            let dest = match &cli.bin_dir {
                Some(d) => d.clone(),
                None => {
                    let Some(home_os) = env::var_os("HOME").filter(|h| !h.is_empty()) else {
                        install_error(diags, "HOME is not set; pass --bin-dir DIR", None);
                        return;
                    };
                    let home = os_str_to_bytes(&home_os);
                    match join_path(&home, "Applications") {
                        Ok(d) => d,
                        Err(()) => {
                            install_error(diags, "install directory path is too long", Some(&home));
                            return;
                        }
                    }
                }
            };
            let params = AppBundleParams {
                tool_name: &tool_name,
                dest_dir: &dest,
                self_mo: &self_mo,
                baked_root: baked_root.as_deref(),
                baked_state: baked_state.as_deref(),
                standalone: cli.install_standalone,
                icon_src: icon_src.as_deref(),
            };
            install_macos_app_bundle(&params, sources, wire, diags)
        } else {
            let params = AppBundleParams {
                tool_name: &tool_name,
                dest_dir: &[],
                self_mo: &self_mo,
                baked_root: baked_root.as_deref(),
                baked_state: baked_state.as_deref(),
                standalone: cli.install_standalone,
                icon_src: icon_src.as_deref(),
            };
            install_linux_desktop_app(cli.bin_dir.as_deref(), &params, sources, wire, diags)
        };
        let Some(target_path) = installed_target else {
            return;
        };
        let mut line = Vec::with_capacity(10 + target_path.len() + 1);
        line.extend_from_slice(b"installed ");
        line.extend_from_slice(&target_path);
        line.push(b'\n');
        if let Err(err) = output.write_all(&line).and_then(|()| output.flush()) {
            install_error(
                diags,
                "install output could not be written",
                Some(io_error_message(&err).as_bytes()),
            );
        }
        return;
    }
    #[cfg(not(feature = "experimental-gui"))]
    if cli.install_app {
        install_error(
            diags,
            "--app requires mo built with --features experimental-gui",
            Some(b"--app"),
        );
        return;
    }

    let target_bin: Vec<u8> = match &cli.bin_dir {
        Some(dir) => {
            if dir.is_empty() || (dir.len() as u64) >= MO_LIMIT_HOST_PATH_SIZE {
                install_error(diags, "install directory path is too long", Some(dir));
                return;
            }
            dir.clone()
        }
        None => {
            let Some(home_os) = env::var_os("HOME").filter(|h| !h.is_empty()) else {
                install_error(diags, "HOME is not set; pass --bin-dir DIR", None);
                return;
            };
            let home = os_str_to_bytes(&home_os);
            let mut buf = Vec::with_capacity(home.len() + 11);
            buf.extend_from_slice(&home);
            buf.extend_from_slice(b"/.local/bin");
            if (buf.len() as u64) >= MO_LIMIT_HOST_PATH_SIZE {
                install_error(diags, "install directory path is too long", Some(&home));
                return;
            }
            buf
        }
    };

    if let Err(err) = mkdir_parents(&target_bin) {
        install_error(
            diags,
            "could not create install directory",
            Some(err.as_bytes()),
        );
        return;
    }
    let real_bin = match resolve_existing_dir(&target_bin) {
        Ok(r) => r,
        Err(err) => {
            install_error(
                diags,
                "could not resolve install directory",
                Some(err.as_bytes()),
            );
            return;
        }
    };

    let mut libexec_dir = Vec::with_capacity(real_bin.len() + 13);
    libexec_dir.extend_from_slice(&real_bin);
    libexec_dir.extend_from_slice(b"/.mo-libexec");
    if (libexec_dir.len() as u64) >= MO_LIMIT_HOST_PATH_SIZE {
        install_error(diags, "install directory path is too long", Some(&real_bin));
        return;
    }
    if let Err(err) = mkdir_parents(&libexec_dir) {
        install_error(
            diags,
            "could not create .mo-libexec directory",
            Some(err.as_bytes()),
        );
        return;
    }

    let mut bc_path = Vec::with_capacity(libexec_dir.len() + 1 + tool_name.len() + 3);
    bc_path.extend_from_slice(&libexec_dir);
    bc_path.push(b'/');
    bc_path.extend_from_slice(tool_name.as_bytes());
    bc_path.extend_from_slice(b".bc");

    let mut launcher_path = Vec::with_capacity(real_bin.len() + 1 + tool_name.len());
    launcher_path.extend_from_slice(&real_bin);
    launcher_path.push(b'/');
    launcher_path.extend_from_slice(tool_name.as_bytes());

    if (bc_path.len() as u64) >= MO_LIMIT_HOST_PATH_SIZE
        || (launcher_path.len() as u64) >= MO_LIMIT_HOST_PATH_SIZE
    {
        install_error(
            diags,
            "installed tool path is too long",
            Some(tool_name.as_bytes()),
        );
        return;
    }

    if names_a_source(&bc_path, sources) || names_a_source(&launcher_path, sources) {
        install_error(
            diags,
            "installed tool can't replace a source file",
            Some(&launcher_path),
        );
        return;
    }

    let Some(script) = build_launcher_script(
        &tool_name,
        &self_mo,
        baked_root.as_deref(),
        baked_state.as_deref(),
    ) else {
        install_error(
            diags,
            "launcher script exceeds output budget",
            Some(tool_name.as_bytes()),
        );
        return;
    };

    if let Err(err) = write_atomic_file(&libexec_dir, &tool_name, &bc_path, wire, 0o644) {
        install_error(
            diags,
            "bytecode could not be installed",
            Some(err.as_bytes()),
        );
        return;
    }
    if let Err(err) = write_atomic_file(&real_bin, &tool_name, &launcher_path, &script, 0o755) {
        install_error(
            diags,
            "launcher could not be installed",
            Some(err.as_bytes()),
        );
        return;
    }

    let mut line = Vec::with_capacity(10 + launcher_path.len() + 1);
    line.extend_from_slice(b"installed ");
    line.extend_from_slice(&launcher_path);
    line.push(b'\n');
    if let Err(err) = output.write_all(&line).and_then(|()| output.flush()) {
        install_error(
            diags,
            "install output could not be written",
            Some(io_error_message(&err).as_bytes()),
        );
    }
}
