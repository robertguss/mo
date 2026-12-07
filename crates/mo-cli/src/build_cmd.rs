#[cfg(any(target_os = "macos", test))]
mod macho;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_LIMIT_BUNDLE_BYTES, MO_LIMIT_BUNDLE_FILES, MO_LIMIT_BUNDLE_PATH_BYTES,
    MO_LIMIT_BYTECODE_SIZE, MO_LIMIT_HOST_PATH_SIZE,
};
use sha2::{Digest, Sha256};

use crate::cli::{Cli, Command};
use crate::fs_util::{bytes_to_path, names_a_source, os_str_to_bytes, path_to_bytes};

const MAGIC: &[u8] = b"MOBN\x01";
const FOOTER: &[u8] = b"MOBNDL01";
const FOOTER_SIZE: u64 = 48;
const MAX_PAYLOAD: u64 = MO_LIMIT_BYTECODE_SIZE
    + MO_LIMIT_BUNDLE_BYTES
    + MO_LIMIT_BUNDLE_FILES * (MO_LIMIT_BUNDLE_PATH_BYTES + 16)
    + 2 * MO_LIMIT_HOST_PATH_SIZE
    + 32;

struct PrivateDir(PathBuf);

impl PrivateDir {
    fn create(parent: &Path) -> io::Result<Self> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        for _ in 0..64 {
            let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".mo-bundle-{}-{seq}", std::process::id()));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not make bundle staging directory",
        ))
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn append_bytes(buffer: &mut Vec<u8>, bytes: &[u8]) {
    buffer.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    buffer.extend_from_slice(bytes);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> io::Result<&'a [u8]> {
        let (head, rest) = self
            .0
            .split_at_checked(size)
            .ok_or_else(|| invalid("truncated bundle"))?;
        self.0 = rest;
        Ok(head)
    }

    fn u64(&mut self) -> io::Result<u64> {
        let raw = self
            .take(8)?
            .try_into()
            .map_err(|_| invalid("invalid bundle length"))?;
        Ok(u64::from_le_bytes(raw))
    }

    fn bytes(&mut self, limit: u64) -> io::Result<&'a [u8]> {
        let count = self.u64()?;
        if count > limit {
            return Err(invalid("bundle field exceeds its limit"));
        }
        self.take(count as usize)
    }
}

fn asset_files(root: &Path) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut files = Vec::new();
    let mut observed_bytes = 0;
    let mut work = vec![(root.to_path_buf(), PathBuf::new())];
    let mut seen = 0;
    while let Some((path, relative)) = work.pop() {
        let meta = fs::symlink_metadata(&path)?;
        let path_bytes = path_to_bytes(&relative);
        if path_bytes.len() as u64 > MO_LIMIT_BUNDLE_PATH_BYTES {
            return Err(invalid("asset path exceeds MO_LIMIT_BUNDLE_PATH_BYTES"));
        }
        if meta.file_type().is_dir() {
            for child in fs::read_dir(&path)? {
                seen += 1;
                if seen > MO_LIMIT_BUNDLE_FILES {
                    return Err(invalid("asset tree exceeds MO_LIMIT_BUNDLE_FILES"));
                }
                let child = child?;
                work.push((child.path(), relative.join(child.file_name())));
            }
        } else if meta.file_type().is_file() && !relative.as_os_str().is_empty() {
            let remaining = MO_LIMIT_BUNDLE_BYTES - observed_bytes;
            let mut data = Vec::new();
            File::open(&path)?
                .take(remaining + 1)
                .read_to_end(&mut data)?;
            observed_bytes += data.len() as u64;
            if observed_bytes > MO_LIMIT_BUNDLE_BYTES {
                return Err(invalid("assets exceed MO_LIMIT_BUNDLE_BYTES"));
            }
            files.push((path_bytes, data));
        } else {
            return Err(invalid("assets must be regular files and directories"));
        }
    }
    files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

fn payload(cli: &Cli, wire: &[u8]) -> io::Result<Vec<u8>> {
    let mut bytes = MAGIC.to_vec();
    append_bytes(&mut bytes, cli.root.as_deref().unwrap_or_default());
    append_bytes(&mut bytes, cli.state_dir.as_deref().unwrap_or_default());
    append_bytes(&mut bytes, wire);
    let files = cli
        .asset_dir
        .as_deref()
        .map(bytes_to_path)
        .map(|root| asset_files(&root))
        .transpose()?
        .unwrap_or_default();
    bytes.extend_from_slice(&(files.len() as u64).to_le_bytes());
    for (name, data) in files {
        append_bytes(&mut bytes, &name);
        append_bytes(&mut bytes, &data);
    }
    bytes.push(match cli.engine {
        mo_vm::Engine::Vm => 0,
        mo_vm::Engine::Jit => 1,
    });
    Ok(bytes)
}

fn footer_at(file: &mut File, end: u64) -> io::Result<Option<(u64, [u8; 32], u64)>> {
    if end < FOOTER_SIZE {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(end - FOOTER_SIZE))?;
    let mut raw = [0u8; FOOTER_SIZE as usize];
    file.read_exact(&mut raw)?;
    if &raw[40..] != FOOTER {
        return Ok(None);
    }
    let mut reader = Reader(&raw);
    let start = reader.u64()?;
    let digest = reader
        .take(32)?
        .try_into()
        .map_err(|_| invalid("invalid bundle digest"))?;
    let size = end
        .checked_sub(FOOTER_SIZE)
        .and_then(|end| end.checked_sub(start))
        .ok_or_else(|| invalid("bundle offset exceeds file size"))?;
    if size > MAX_PAYLOAD || size < MAGIC.len() as u64 {
        return Err(invalid("bundle payload length outside its limit"));
    }
    Ok(Some((start, digest, size)))
}

fn footer(file: &mut File) -> io::Result<Option<(u64, [u8; 32], u64)>> {
    let end = file.metadata()?.len();
    let trailer = footer_at(file, end)?;
    #[cfg(target_os = "macos")]
    if trailer.is_none()
        && let Some(end) = macho::bundle_end(file)?
    {
        return footer_at(file, end);
    }
    Ok(trailer)
}

fn build(cli: &Cli, path: &[u8], sources: &SourceMap, wire: &[u8]) -> io::Result<()> {
    if names_a_source(path, sources) {
        return Err(invalid(
            "standalone executable cannot replace a source file",
        ));
    }
    let dest = bytes_to_path(path);
    if fs::symlink_metadata(&dest).is_ok_and(|meta| !meta.is_file()) {
        return Err(invalid("output is not a regular file"));
    }
    mo_bytecode::load(wire).map_err(|err| invalid(err.reason))?;
    let staged = PrivateDir::create(
        dest.parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?;
    let stage = staged.0.join("app");
    let executable = std::env::current_exe()?;
    let bytes = payload(cli, wire)?;
    let mut trailer = [0; FOOTER_SIZE as usize];
    trailer[8..40].copy_from_slice(&Sha256::digest(&bytes));
    trailer[40..].copy_from_slice(FOOTER);

    #[cfg(not(target_os = "macos"))]
    {
        let mut executable = File::open(executable)?;
        let base_size =
            footer(&mut executable)?.map_or(executable.metadata()?.len(), |(start, _, _)| start);
        executable.rewind()?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stage)?;
        if io::copy(&mut executable.take(base_size), &mut output)? != base_size {
            return Err(invalid("base executable changed during bundling"));
        }
        trailer[..8].copy_from_slice(&base_size.to_le_bytes());
        output.write_all(&bytes)?;
        output.write_all(&trailer)?;
        output.sync_all()?;
    }
    #[cfg(target_os = "macos")]
    {
        fs::copy(executable, &stage)?;
        sign(&stage, &["--remove-signature"])?;
        let mut binary = fs::read(&stage)?;
        macho::insert(&mut binary, &trailer, &bytes)?;
        fs::write(&stage, binary)?;
        sign(&stage, &["-s", "-", "--force"])?;
        if footer(&mut File::open(&stage)?)?.is_none() {
            return Err(invalid("signed application has no bundle trailer"));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(&stage, &dest)
}

#[cfg(target_os = "macos")]
fn sign(path: &Path, flags: &[&str]) -> io::Result<()> {
    let signed = std::process::Command::new("/usr/bin/codesign")
        .args(flags)
        .arg(path)
        .output()?;
    if signed.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "could not sign bundled application: {}",
            String::from_utf8_lossy(&signed.stderr)
        )))
    }
}

pub(crate) fn write(
    cli: &Cli,
    sources: &SourceMap,
    wire: &[u8],
    output: &mut dyn Write,
    diags: &mut DiagBag,
) {
    let Some(path) = &cli.output else {
        return;
    };
    let result = build(cli, path, sources, wire).and_then(|()| {
        if cli.json {
            let mut writer = mo_base::render::RenderWriter::new(
                (MO_LIMIT_HOST_PATH_SIZE * 6) as usize,
                mo_base::render::TerminalEncoding::Utf8,
                mo_base::render::DisplayMetrics::BASIC,
            );
            writer.text("{\"record\":\"build\",\"output\":");
            writer.json_bytes(path);
            writer.text("}\n");
            output.write_all(&writer.finish().map_err(io::Error::other)?)?;
        }
        Ok(())
    });
    if let Err(err) = result {
        let _ = diags.push(
            Diagnostic::new(
                ErrorCode::ToolPipeline,
                Span::NONE,
                "standalone executable could not be built",
            )
            .with_primary_text(err.to_string()),
        );
    }
}

pub fn maybe_run_bundled_app() -> Option<i32> {
    let mut executable = File::open(std::env::current_exe().ok()?).ok()?;
    let outcome = match footer(&mut executable) {
        Ok(Some((start, digest, size))) => run_payload(&mut executable, start, digest, size),
        Ok(None) => return None,
        Err(err) => Err(err),
    };
    Some(match outcome {
        Ok(status) => status,
        Err(err) => {
            let _ = writeln!(io::stderr(), "mo: invalid bundled application: {err}");
            1
        }
    })
}

fn run_payload(executable: &mut File, start: u64, digest: [u8; 32], size: u64) -> io::Result<i32> {
    executable.seek(SeekFrom::Start(start))?;
    let mut payload = vec![0; size as usize];
    executable.read_exact(&mut payload)?;
    if <[u8; 32]>::from(Sha256::digest(&payload)) != digest {
        return Err(invalid("SHA-256 mismatch"));
    }
    let mut reader = Reader(&payload);
    if reader.take(MAGIC.len())? != MAGIC {
        return Err(invalid("unknown bundle version"));
    }
    let root = reader.bytes(MO_LIMIT_HOST_PATH_SIZE)?;
    let state = reader.bytes(MO_LIMIT_HOST_PATH_SIZE)?;
    let wire = reader.bytes(MO_LIMIT_BYTECODE_SIZE)?;
    let assets = reader.u64()?;
    if assets > MO_LIMIT_BUNDLE_FILES {
        return Err(invalid("bundle exceeds MO_LIMIT_BUNDLE_FILES"));
    }
    let mount = if assets == 0 {
        None
    } else {
        Some(PrivateDir::create(&std::env::temp_dir())?)
    };
    let mut remaining = MO_LIMIT_BUNDLE_BYTES;
    if let Some(mount) = &mount {
        for _ in 0..assets {
            let raw = reader.bytes(MO_LIMIT_BUNDLE_PATH_BYTES)?;
            let name = bytes_to_path(raw);
            if raw.is_empty()
                || name
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(invalid("invalid asset path"));
            }
            let data = reader.bytes(remaining)?;
            remaining -= data.len() as u64;
            let path = mount.0.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o400);
            }
            options.open(path)?.write_all(data)?;
        }
    }
    let engine = match reader.0 {
        [] | [0] => mo_vm::Engine::Vm,
        [1] if mo_vm::Engine::Jit.is_available() => mo_vm::Engine::Jit,
        [1] => return Err(invalid("engine jit is unavailable in this build")),
        _ => return Err(invalid("invalid bundle engine preference")),
    };

    let cli = Cli {
        command: Command::Run,
        engine,
        root: (!root.is_empty()).then(|| root.to_vec()),
        state_dir: (!state.is_empty()).then(|| state.to_vec()),
        bundled_assets: mount.as_ref().map(|dir| dir.0.clone()),
        arguments: std::env::args_os()
            .skip(1)
            .map(|arg| os_str_to_bytes(&arg))
            .collect(),
        ..Cli::default()
    };
    let (mut out, mut err) = (io::stdout(), io::stderr());
    let mut diags = DiagBag::new();
    let status = crate::run::run_bytecode_wire(&cli, wire, &mut out, &mut err, &mut diags);
    let diagnostics = crate::render::write_diagnostics(
        &mut out,
        &mut err,
        false,
        Command::Run,
        &SourceMap::new(),
        &mut diags,
        None,
    );
    Ok(if status == 0 { diagnostics } else { status })
}
