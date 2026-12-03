#[cfg(feature = "windowing")]
use std::process::Command;

/// Native file or folder chooser mode requested by `Display`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDialogMode {
    OpenFile,
    SaveFile,
    OpenFolder,
}

impl FileDialogMode {
    pub fn from_raw(code: i64) -> Result<Self, String> {
        match code {
            0 => Ok(Self::OpenFile),
            1 => Ok(Self::SaveFile),
            2 => Ok(Self::OpenFolder),
            _ => Err(format!("invalid file dialog mode: {code}")),
        }
    }
}

/// Runs the platform's native OS file or folder chooser dialog using OS CLI tools
/// (`osascript` on macOS, `zenity` or `kdialog` on Linux, PowerShell Windows Forms
/// on Windows). Returns `Ok(None)` if the user cancelled.
#[cfg(feature = "windowing")]
pub fn run_native_file_dialog(
    mode: FileDialogMode,
    title: &str,
    default_name: &str,
    filter_ext: &str,
) -> Result<Option<String>, String> {
    if cfg!(target_os = "macos") {
        run_macos_dialog(mode, title, default_name, filter_ext)
    } else if cfg!(target_os = "windows") {
        run_windows_dialog(mode, title, default_name, filter_ext)
    } else {
        run_linux_dialog(mode, title, default_name, filter_ext)
    }
}

#[cfg(any(feature = "windowing", test))]
fn sanitize_ext(filter_ext: &str) -> String {
    filter_ext
        .trim()
        .trim_start_matches("*.")
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

#[cfg(feature = "windowing")]
fn trim_dialog_output(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(feature = "windowing")]
fn run_macos_dialog(
    mode: FileDialogMode,
    title: &str,
    default_name: &str,
    filter_ext: &str,
) -> Result<Option<String>, String> {
    let ext = sanitize_ext(filter_ext);
    let script = match mode {
        FileDialogMode::OpenFile => {
            if ext.is_empty() {
                "on run argv\nset p to choose file with prompt (item 1 of argv)\nPOSIX path of p\nend run"
            } else {
                "on run argv\nset p to choose file of type {item 3 of argv} with prompt (item 1 of argv)\nPOSIX path of p\nend run"
            }
        }
        FileDialogMode::SaveFile => {
            if default_name.is_empty() {
                "on run argv\nset p to choose file name with prompt (item 1 of argv)\nPOSIX path of p\nend run"
            } else {
                "on run argv\nset p to choose file name with prompt (item 1 of argv) default name (item 2 of argv)\nPOSIX path of p\nend run"
            }
        }
        FileDialogMode::OpenFolder => {
            "on run argv\nset p to choose folder with prompt (item 1 of argv)\nPOSIX path of p\nend run"
        }
    };
    let effective_title = if title.is_empty() { "Select" } else { title };
    let out = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .arg("--")
        .arg(effective_title)
        .arg(default_name)
        .arg(&ext)
        .output()
        .map_err(|e| format!("failed to launch osascript: {e}"))?;

    if out.status.success() {
        return Ok(trim_dialog_output(&out.stdout));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("(-128)") || stderr.to_ascii_lowercase().contains("user canceled") {
        return Ok(None);
    }
    Err(format!("osascript dialog failed: {}", stderr.trim()))
}

#[cfg(feature = "windowing")]
fn run_linux_dialog(
    mode: FileDialogMode,
    title: &str,
    default_name: &str,
    filter_ext: &str,
) -> Result<Option<String>, String> {
    let ext = sanitize_ext(filter_ext);
    match try_zenity(mode, title, default_name, &ext) {
        Ok(res) => return Ok(res),
        Err(ToolAttempt::Missing) => {}
        Err(ToolAttempt::Failed(msg)) => return Err(msg),
    }
    match try_kdialog(mode, title, default_name, &ext) {
        Ok(res) => Ok(res),
        Err(ToolAttempt::Missing) => {
            Err("no native file dialog helper found (tried zenity and kdialog)".to_string())
        }
        Err(ToolAttempt::Failed(msg)) => Err(msg),
    }
}

#[cfg(feature = "windowing")]
enum ToolAttempt {
    Missing,
    Failed(String),
}

#[cfg(feature = "windowing")]
fn try_zenity(
    mode: FileDialogMode,
    title: &str,
    default_name: &str,
    ext: &str,
) -> Result<Option<String>, ToolAttempt> {
    let mut cmd = Command::new("zenity");
    cmd.arg("--file-selection");
    if !title.is_empty() {
        cmd.arg(format!("--title={title}"));
    }
    match mode {
        FileDialogMode::OpenFile => {}
        FileDialogMode::SaveFile => {
            cmd.arg("--save").arg("--confirm-overwrite");
            if !default_name.is_empty() {
                cmd.arg(format!("--filename={default_name}"));
            }
        }
        FileDialogMode::OpenFolder => {
            cmd.arg("--directory");
        }
    }
    if !ext.is_empty() && mode != FileDialogMode::OpenFolder {
        cmd.arg(format!("--file-filter=*.{ext} | *.{ext}"));
        cmd.arg("--file-filter=All files | *");
    }
    run_dialog_process(cmd, "zenity")
}

#[cfg(feature = "windowing")]
fn try_kdialog(
    mode: FileDialogMode,
    title: &str,
    default_name: &str,
    ext: &str,
) -> Result<Option<String>, ToolAttempt> {
    let mut cmd = Command::new("kdialog");
    if !title.is_empty() {
        cmd.arg("--title").arg(title);
    }
    match mode {
        FileDialogMode::OpenFile => {
            cmd.arg("--getopenfilename").arg(".");
            if !ext.is_empty() {
                cmd.arg(format!("*.{ext}"));
            }
        }
        FileDialogMode::SaveFile => {
            let start = if default_name.is_empty() {
                "."
            } else {
                default_name
            };
            cmd.arg("--getsavefilename").arg(start);
            if !ext.is_empty() {
                cmd.arg(format!("*.{ext}"));
            }
        }
        FileDialogMode::OpenFolder => {
            cmd.arg("--getexistingdirectory").arg(".");
        }
    }
    run_dialog_process(cmd, "kdialog")
}

#[cfg(feature = "windowing")]
fn run_dialog_process(mut cmd: Command, name: &str) -> Result<Option<String>, ToolAttempt> {
    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ToolAttempt::Missing),
        Err(e) => return Err(ToolAttempt::Failed(format!("failed to run {name}: {e}"))),
    };
    if out.status.success() {
        return Ok(trim_dialog_output(&out.stdout));
    }
    // Exit status 1 is standard cancellation on zenity and kdialog.
    if out.status.code() == Some(1) {
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(ToolAttempt::Failed(format!(
        "{name} dialog failed: {}",
        stderr.trim()
    )))
}

#[cfg(feature = "windowing")]
fn run_windows_dialog(
    mode: FileDialogMode,
    title: &str,
    default_name: &str,
    filter_ext: &str,
) -> Result<Option<String>, String> {
    let ext = sanitize_ext(filter_ext);
    let script = match mode {
        FileDialogMode::OpenFile => {
            "Add-Type -AssemblyName System.Windows.Forms; \
             $d = New-Object System.Windows.Forms.OpenFileDialog; \
             if ($env:MO_DLG_TITLE) { $d.Title = $env:MO_DLG_TITLE }; \
             if ($env:MO_DLG_EXT) { $d.Filter = ($env:MO_DLG_EXT + ' files (*.' + $env:MO_DLG_EXT + ')|*.' + $env:MO_DLG_EXT + '|All files (*.*)|*.*') }; \
             if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { [Console]::Out.Write($d.FileName) }"
        }
        FileDialogMode::SaveFile => {
            "Add-Type -AssemblyName System.Windows.Forms; \
             $d = New-Object System.Windows.Forms.SaveFileDialog; \
             if ($env:MO_DLG_TITLE) { $d.Title = $env:MO_DLG_TITLE }; \
             if ($env:MO_DLG_NAME) { $d.FileName = $env:MO_DLG_NAME }; \
             if ($env:MO_DLG_EXT) { $d.Filter = ($env:MO_DLG_EXT + ' files (*.' + $env:MO_DLG_EXT + ')|*.' + $env:MO_DLG_EXT + '|All files (*.*)|*.*') }; \
             if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { [Console]::Out.Write($d.FileName) }"
        }
        FileDialogMode::OpenFolder => {
            "Add-Type -AssemblyName System.Windows.Forms; \
             $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
             if ($env:MO_DLG_TITLE) { $d.Description = $env:MO_DLG_TITLE }; \
             if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { [Console]::Out.Write($d.SelectedPath) }"
        }
    };
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
        .env("MO_DLG_TITLE", title)
        .env("MO_DLG_NAME", default_name)
        .env("MO_DLG_EXT", ext)
        .output()
        .map_err(|e| format!("failed to launch powershell dialog: {e}"))?;

    if out.status.success() {
        return Ok(trim_dialog_output(&out.stdout));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!("windows dialog failed: {}", stderr.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_from_raw_validates_bounds() {
        assert_eq!(FileDialogMode::from_raw(0), Ok(FileDialogMode::OpenFile));
        assert_eq!(FileDialogMode::from_raw(1), Ok(FileDialogMode::SaveFile));
        assert_eq!(FileDialogMode::from_raw(2), Ok(FileDialogMode::OpenFolder));
        assert!(FileDialogMode::from_raw(-1).is_err());
        assert!(FileDialogMode::from_raw(3).is_err());
    }

    #[test]
    fn sanitize_ext_strips_punctuation() {
        assert_eq!(sanitize_ext("*.html"), "html");
        assert_eq!(sanitize_ext(".png"), "png");
        assert_eq!(sanitize_ext(" txt;rm "), "txtrm");
    }
}
