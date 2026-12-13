use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;

use mo_base::{DiagBag, SourceMap};
use mo_def::ErrorCode;
use mo_def::limits::{MO_LIMIT_BUNDLE_BYTES, MO_LIMIT_EXPORT_BYTES};
use mo_service::binary::bundle::{BUNDLE_MAGIC, BundleFile, read_bundle, write_bundle};
use mo_service::binary::compile_context::read_compile_context;
use mo_service::binary::export::read_export;
use mo_service::binary::hex_encode;
use mo_service::history::build_refusal;
use mo_service::upgrade::bundle::{BundleSource, bundle_from_path_opts};
use mo_service::upgrade::compile::compile_image_sync_for;
use mo_service::upgrade::{UpgradeReport, compare_programs, program_metadata, run_migration_state};

pub struct RehearseOptions<'a> {
    pub artifact: &'a Path,
    pub old_bundle: &'a Path,
    pub candidate: &'a Path,
    pub actor: Option<&'a str>,
    pub migration: Option<&'a str>,
    pub migration_file: Option<&'a [u8]>,
    pub compile_context: Option<&'a Path>,
    pub library: Option<&'a Path>,
    pub json: bool,
    pub build_digest: [u8; 32],
}

#[cfg(unix)]
pub(crate) fn read_bounded_regular_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut out = Vec::with_capacity((meta.len() as usize).min(limit as usize));
    let mut chunk = [0u8; 8192];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if (out.len() + n) as u64 > limit {
                    return None;
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(out)
}

#[cfg(not(unix))]
pub(crate) fn read_bounded_regular_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

fn load_rehearse_bundle(
    path: &Path,
    library: Option<&Path>,
    candidate: Option<&RehearseOptions<'_>>,
) -> Option<Vec<u8>> {
    let bytes = read_bounded_regular_file(path, MO_LIMIT_BUNDLE_BYTES)?;
    let mut diags = DiagBag::new();
    if bytes.starts_with(BUNDLE_MAGIC) {
        if let Some(opts) = candidate
            && let Some(path) = opts.migration_file
        {
            let content =
                mo_service::upgrade::bundle::migration_source(path, opts.migration, &mut diags)?;
            let mut parsed = read_bundle(&bytes)?;
            parsed.files.push(BundleFile {
                path: mo_check::load::MIGRATION_FILE.to_owned(),
                content,
            });
            return Some(write_bundle(&parsed.entry, &parsed.files)?.0);
        }
        return Some(bytes);
    }
    if path.extension().is_some_and(|ext| ext == "mo") {
        let mut sources = SourceMap::new();
        let raw = path.as_os_str().as_encoded_bytes();
        let (bundle, _) = match candidate {
            Some(opts) => mo_service::upgrade::bundle::bundle_candidate(
                raw,
                library,
                false,
                opts.migration_file,
                opts.migration,
                &mut diags,
                &mut sources,
            ),
            None => bundle_from_path_opts(raw, library, false, false, &mut diags, &mut sources),
        }?;
        return Some(bundle);
    }
    Some(bytes)
}

pub fn run_rehearse(
    opts: &RehearseOptions<'_>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    let mut report = UpgradeReport {
        class: "artifact".to_string(),
        message: "cannot read a complete state export".to_string(),
        rehearsal: true,
        ..UpgradeReport::default()
    };

    let Some(artifact_bytes) = read_bounded_regular_file(opts.artifact, MO_LIMIT_EXPORT_BYTES)
    else {
        report.refuse(
            ErrorCode::UpgradeInvalidValue as u16,
            "artifact",
            "cannot read a complete state export",
        );
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    };
    let Some(exp) = read_export(&artifact_bytes).filter(|e| e.identity.kind == 1) else {
        report.refuse(
            ErrorCode::UpgradeInvalidValue as u16,
            "artifact",
            "cannot read a complete state export",
        );
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    };

    if build_refusal(&exp.identity.build, &exp.identity.label, &opts.build_digest).is_some() {
        report.refuse(
            ErrorCode::UpgradeSourceMismatch as u16,
            "build",
            format!(
                "export build {} differs from executing build {}",
                hex_encode(&exp.identity.build),
                hex_encode(&opts.build_digest)
            ),
        );
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    }

    let Some(old_bundle) = load_rehearse_bundle(opts.old_bundle, opts.library, None) else {
        report.refuse(
            ErrorCode::UpgradeBundleFormat as u16,
            "bundle",
            "bundle or compilation context cannot be read or validated",
        );
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    };
    let Some(candidate) = load_rehearse_bundle(opts.candidate, opts.library, Some(opts)) else {
        report.refuse(
            ErrorCode::UpgradeBundleFormat as u16,
            "bundle",
            "bundle or compilation context cannot be read or validated",
        );
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    };
    let recorded_context = match opts.compile_context {
        None => None,
        Some(ctx_path) => {
            let Some(bytes) = read_bounded_regular_file(ctx_path, MO_LIMIT_BUNDLE_BYTES) else {
                report.refuse(
                    ErrorCode::UpgradeBundleFormat as u16,
                    "bundle",
                    "bundle or compilation context cannot be read or validated",
                );
                return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
            };
            if read_compile_context(&bytes).is_none() {
                report.refuse(
                    ErrorCode::UpgradeBundleFormat as u16,
                    "bundle",
                    "bundle or compilation context cannot be read or validated",
                );
                return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
            }
            Some(bytes)
        }
    };

    let retained = recorded_context.as_deref();
    let Some(old_img) = compile_image_sync_for(
        BundleSource::Candidate(&old_bundle),
        None,
        None,
        retained,
        opts.library,
        opts.actor,
        opts.build_digest,
        0,
        &mut report,
    ) else {
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    };

    let exp_image_key = exp.identity.program ^ (u64::from(exp.identity.service) << 32);
    if old_img.program.image != exp_image_key
        || old_img.service != exp.identity.service
        || old_img.program.schema != exp.schema
    {
        report.refuse(
            ErrorCode::UpgradeSourceMismatch as u16,
            "program",
            format!(
                "export program {:016x} differs from old bundle program {:016x} (or service/schema differs)",
                exp.identity.program, old_img.program.image
            ),
        );
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    }

    let next_old = if retained.is_some() && opts.migration.is_none() {
        None
    } else {
        Some(old_bundle.as_slice())
    };
    let Some(next_img) = compile_image_sync_for(
        BundleSource::Candidate(&candidate),
        next_old,
        opts.migration,
        retained,
        opts.library,
        opts.actor,
        opts.build_digest,
        1,
        &mut report,
    ) else {
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    };

    let old_meta = program_metadata(&old_img.program);
    let next_meta = program_metadata(&next_img.program);
    if !compare_programs(
        &old_img.program,
        old_meta.as_ref(),
        &next_img.program,
        next_meta.as_ref(),
        opts.migration,
        &mut report,
    ) {
        return emit_rehearsal(opts.json, opts.migration, &report, output, errors);
    }

    let old_state_type_name = old_img
        .image
        .file()
        .types
        .get(old_img.image.file().services[old_img.service as usize].state_type)
        .name
        .as_deref();

    if run_migration_state(
        &next_img.image,
        next_img.service,
        opts.migration,
        old_state_type_name,
        exp.state,
        true,
        old_img.schema_synthesized || next_img.schema_synthesized,
        &mut report,
    )
    .is_some()
    {
        report.state_valid = true;
        report.head = exp.identity.sequence;
        report.message = "migrated state is valid; rehearsal is not upgrade acceptance".to_string();
    }

    emit_rehearsal(opts.json, opts.migration, &report, output, errors)
}

fn emit_rehearsal(
    json: bool,
    migration: Option<&str>,
    report: &UpgradeReport,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    if json {
        let mut s = report.to_json(migration);
        s.push('\n');
        let _ = output.write_all(s.as_bytes());
        let _ = output.flush();
    } else if report.code == 0 {
        let _ = output.write_all(report.to_text().as_bytes());
        let _ = output.flush();
    } else {
        let _ = errors.write_all(report.to_text().as_bytes());
        let _ = errors.flush();
    }
    if report.code == 0 { 0 } else { 1 }
}
