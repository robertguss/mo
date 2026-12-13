use std::io::Write;
use std::path::{Path, PathBuf};

use mo_base::{
    DiagBag, Diagnostic, DisplayMetrics, RenderFormat, SourceMap, Span, TerminalEncoding,
    render_diagnostic_default,
};
use mo_def::ErrorCode;
use mo_def::limits::MO_CLI_SERVE_TICK_US;
use mo_vm::Limits;

pub const MO_EXIT_SERVICE_STOPPED: i32 = 69;
pub const MO_EXIT_STORE_BUSY: i32 = 75;

const UNICODE_METRICS: DisplayMetrics = DisplayMetrics {
    next_grapheme: mo_prim::unicode16::next_grapheme_bytes,
    display_width: mo_prim::unicode16::display_width_bytes,
};

fn emit_diag(errors: &mut dyn Write, code: ErrorCode, msg: &str) {
    let sources = SourceMap::new();
    let d = Diagnostic::new(code, Span::NONE, msg);
    if let Ok(buf) = render_diagnostic_default(
        &sources,
        &d,
        RenderFormat::Text,
        TerminalEncoding::Utf8,
        UNICODE_METRICS,
    ) {
        let _ = errors.write_all(&buf);
        let _ = errors.flush();
    } else {
        let _ = writeln!(errors, "error E{:04}: {msg}", code as u16);
    }
}

fn emit_diag_bag(errors: &mut dyn Write, sources: &SourceMap, diags: &mut DiagBag) {
    diags.sort();
    for d in diags.items() {
        if let Ok(buf) = render_diagnostic_default(
            sources,
            d,
            RenderFormat::Text,
            TerminalEncoding::Utf8,
            UNICODE_METRICS,
        ) {
            let _ = errors.write_all(&buf);
        }
    }
    let _ = errors.flush();
}

use crate::binary::compile_context::{
    read_compile_context, read_compile_metadata, write_compile_metadata,
};
use crate::binary::export::export_schema_digest;
use crate::binary::hex_encode;
use crate::listener::signals::{install_signal_handlers, is_signalled, reset_signal};
use crate::listener::{Listener, ListenerConfig, ListenerStatus};
use crate::protocol::MO_BUILD_LABEL;
use crate::protocol::server::{AdminConfig, ProtocolServer};
use crate::service_loop::{ServiceEvent, ServiceLoop, service_status_text};
use crate::store::programs::{ActivationStatus, StoreActivation, StoredProgram};
use crate::store::{ServiceStore, StoreRecord, StoreRecordKind, StoreStatus};
use crate::store_path::{RETIRED_STORE_MESSAGE, resolve_actor_identity, uses_retired_service};
use crate::upgrade::bundle::BundleSource;
use crate::upgrade::bundle::bundle_candidate;
use crate::upgrade::compile::{CompileJob, CompilePoll, compile_image_sync_for};
use crate::upgrade::{
    UpgradeChildren, UpgradeImage, UpgradeReport, compare_programs, program_metadata,
    run_migration_state,
};

pub struct ServeOptions<'a> {
    pub engine: mo_vm::Engine,
    pub entry_file: Option<&'a [u8]>,
    pub actor: Option<&'a str>,
    pub data_dir: &'a Path,
    pub port: u16,
    pub bind: Option<&'a str>,
    pub allow_host: Option<&'a str>,
    pub admin_socket: Option<&'a Path>,
    pub ready_file: Option<&'a Path>,
    pub library: Option<&'a Path>,
    pub upgrade: bool,
    pub adopt: bool,
    pub migration: Option<&'a str>,
    pub migration_file: Option<&'a [u8]>,
    pub unconfined: bool,
    pub limits: Limits,
    pub executable: PathBuf,
    pub build_digest: [u8; 32],
}

pub struct DurableBundleInput<'a> {
    pub engine: mo_vm::Engine,
    pub candidate: Option<(Vec<u8>, [u8; 32])>,
    pub initial_context: Option<&'a [u8]>,
    pub actor: Option<&'a str>,
    pub db_path: &'a Path,
    pub library: Option<&'a Path>,
    pub upgrade: bool,
    pub adopt: bool,
    pub migration: Option<&'a str>,
    pub unconfined: bool,
    pub limits: Limits,
    pub executable: &'a Path,
    pub build_digest: [u8; 32],
    pub now_monotonic_us: u64,
}

pub struct OwnedDurableBundleSpec {
    pub engine: mo_vm::Engine,
    pub candidate: Option<(Vec<u8>, [u8; 32])>,
    pub initial_context: Option<Vec<u8>>,
    pub actor: Option<String>,
    pub db_path: PathBuf,
    pub library: Option<PathBuf>,
    pub upgrade: bool,
    pub adopt: bool,
    pub migration: Option<String>,
    pub unconfined: bool,
    pub limits: Limits,
    pub executable: PathBuf,
    pub build_digest: [u8; 32],
    pub now_monotonic_us: u64,
}

impl OwnedDurableBundleSpec {
    #[must_use]
    pub fn as_input(&self) -> DurableBundleInput<'_> {
        DurableBundleInput {
            engine: self.engine,
            candidate: self.candidate.clone(),
            initial_context: self.initial_context.as_deref(),
            actor: self.actor.as_deref(),
            db_path: &self.db_path,
            library: self.library.as_deref(),
            upgrade: self.upgrade,
            adopt: self.adopt,
            migration: self.migration.as_deref(),
            unconfined: self.unconfined,
            limits: self.limits,
            executable: &self.executable,
            build_digest: self.build_digest,
            now_monotonic_us: self.now_monotonic_us,
        }
    }
}

pub struct OpenedDurableService {
    pub service_loop: ServiceLoop,
    pub program: StoredProgram,
    pub children: UpgradeChildren,
}

pub type PreActivateHook<'a> =
    &'a mut dyn FnMut(&UpgradeImage, UpgradeChildren, &mut dyn Write) -> Result<(), i32>;

pub fn open_or_upgrade_durable_service(
    spec: &DurableBundleInput<'_>,
    pre_activate: PreActivateHook<'_>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<OpenedDurableService, i32> {
    open_with_startup(spec, None, pre_activate, output, errors)
}

pub(crate) struct StartupArtifact {
    pub code: mo_vm::SharedProgram,
    pub service: u32,
    pub program: StoredProgram,
}

fn matches_startup(
    program: &StoredProgram,
    recorded: Option<&StoredProgram>,
    head_image: Option<u64>,
    initial_context: Option<&[u8]>,
) -> bool {
    match (recorded, head_image) {
        (None, None) => initial_context.is_none(),
        (Some(active), Some(image)) => {
            image == active.image
                && initial_context == Some(active.context.as_slice())
                && program == active
        }
        _ => false,
    }
}

impl StartupArtifact {
    fn instantiate(self) -> Option<UpgradeImage> {
        use mo_def::limits::{MO_LIMIT_UPGRADE_RESTART_HEAP, MO_LIMIT_UPGRADE_RESTART_WORK};
        let limits = Limits {
            heap_size: MO_LIMIT_UPGRADE_RESTART_HEAP as usize,
            ..Limits::default()
        };
        Some(UpgradeImage {
            image: self
                .code
                .instantiate(limits, MO_LIMIT_UPGRADE_RESTART_WORK)
                .ok()?,
            service: self.service,
            program: self.program,
            schema_synthesized: false,
        })
    }
}

pub(crate) fn open_with_startup(
    spec: &DurableBundleInput<'_>,
    startup: Option<StartupArtifact>,
    pre_activate: PreActivateHook<'_>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<OpenedDurableService, i32> {
    let mut store = match ServiceStore::open_wait(spec.db_path) {
        Ok(s) => s,
        Err(StoreStatus::Busy) => {
            let _ = writeln!(
                errors,
                "mo serve: could not open saved state at {}: {}; stopped waiting",
                spec.db_path.display(),
                StoreStatus::Busy.text().unwrap_or("store busy")
            );
            return Err(MO_EXIT_STORE_BUSY);
        }
        Err(st) => {
            emit_diag(
                errors,
                ErrorCode::ToolServiceStart,
                &format!(
                    "mo serve could not open saved state at {}: {}",
                    spec.db_path.display(),
                    st.text().unwrap_or("store error")
                ),
            );
            return Err(1);
        }
    };

    let recorded = match store.read_program() {
        Ok(p) => p,
        Err(_) => {
            let mut r = UpgradeReport::default();
            r.refuse(
                ErrorCode::UpgradeInvalidValue as u16,
                "store",
                "recorded program or saved state is invalid",
            );
            let _ = write!(errors, "{}", r.to_text());
            return Err(1);
        }
    };

    if recorded
        .as_ref()
        .is_some_and(|rec| uses_retired_service(&rec.bundle))
    {
        emit_diag(errors, ErrorCode::ToolServiceStart, RETIRED_STORE_MESSAGE);
        return Err(1);
    }

    let restart_records = match store.load() {
        Ok(recs) => recs,
        Err(_) => {
            let mut r = UpgradeReport::default();
            r.refuse(
                ErrorCode::UpgradeInvalidValue as u16,
                "store",
                "recorded program or saved state is invalid",
            );
            let _ = write!(errors, "{}", r.to_text());
            return Err(1);
        }
    };
    let head_info: Option<(StoreRecord, u64, u64, u64)> = if restart_records.is_empty() {
        None
    } else {
        let last_image = restart_records[restart_records.len() - 1].image;
        let last_seq = restart_records[restart_records.len() - 1].sequence;
        let log_records = (restart_records.len() - 1) as u64;
        let snap = restart_records[0].clone();
        Some((snap, last_image, last_seq, log_records))
    };

    let (bundle_bytes, cand_digest) = match &spec.candidate {
        Some((b, d)) => (b.clone(), *d),
        None => match &recorded {
            Some(prog) => (prog.bundle.clone(), prog.source),
            None => {
                let mut r = UpgradeReport::default();
                r.refuse(
                    ErrorCode::UpgradeSourceMismatch as u16,
                    "source",
                    "this folder has no recorded program; provide a source file",
                );
                let _ = write!(errors, "{}", r.to_text());
                return Err(1);
            }
        },
    };

    let mut report = UpgradeReport {
        candidate: Some(cand_digest),
        base: recorded.as_ref().map(|r| r.source),
        ..UpgradeReport::default()
    };
    let changed = recorded.as_ref().is_some_and(|r| r.source != cand_digest);
    if let Some(rec) = &recorded
        && changed
        && !spec.upgrade
    {
        report.refuse(
            ErrorCode::UpgradeSourceMismatch as u16,
            "source",
            format!(
                "source differs from recorded digest {}; use --upgrade",
                hex_encode(&rec.source)
            ),
        );
        let _ = write!(errors, "{}", report.to_text());
        return Err(1);
    }

    let qualified_name = |(module, name): (String, String)| format!("{module}.{name}");
    let actor_identity = resolve_actor_identity(&bundle_bytes, spec.actor).map(qualified_name);
    let owner = match store.read_actor_owner() {
        Ok(Some(owner)) if Some(owner.as_str()) != actor_identity.as_deref() => {
            emit_diag(
                errors,
                ErrorCode::ToolServiceStart,
                &format!("saved state belongs to actor `{owner}`"),
            );
            return Err(1);
        }
        Ok(owner) => owner,
        Err(st) => {
            emit_diag(
                errors,
                ErrorCode::ToolServiceStart,
                st.text().unwrap_or("invalid actor owner"),
            );
            return Err(1);
        }
    };
    if owner.is_none()
        && let Some(rec) = &recorded
    {
        let previous_actor = resolve_actor_identity(&rec.bundle, None)
            .or_else(|| {
                if spec.db_path.parent().and_then(Path::file_name)
                    != Some(std::ffi::OsStr::new("actors"))
                {
                    return None;
                }
                let stem = spec.db_path.file_stem()?.to_str()?;
                resolve_actor_identity(&rec.bundle, Some(stem)).filter(|(_, name)| name == stem)
            })
            .map(qualified_name);
        if previous_actor.is_none() || previous_actor != actor_identity {
            emit_diag(
                errors,
                ErrorCode::ToolServiceStart,
                "the recorded program does not identify this actor as the owner of saved state",
            );
            return Err(1);
        }
    }

    let children = UpgradeChildren::detect(spec.unconfined);
    if changed && !report.check_children(children) {
        let _ = write!(errors, "{}", report.to_text());
        return Err(1);
    }

    let mut old_compiled: Option<UpgradeImage> = None;
    let mut fallback_meta: Option<Vec<u8>> = None;
    let mut fallback_state = false;
    if changed {
        let Some(ref prev_prog) = recorded else {
            report.refuse(
                ErrorCode::UpgradeInvalidValue as u16,
                "store",
                "missing recorded program for upgrade",
            );
            let _ = write!(errors, "{}", report.to_text());
            return Err(1);
        };
        let mut old_report = UpgradeReport::default();
        if let Some(img) = compile_image_sync_for(
            BundleSource::Recorded(&prev_prog.bundle),
            None,
            None,
            Some(&prev_prog.context),
            spec.library,
            spec.actor,
            spec.build_digest,
            prev_prog.ordinal,
            &mut old_report,
        ) {
            old_compiled = Some(img);
        } else {
            let empty_tail = head_info
                .as_ref()
                .is_some_and(|(snap, _, seq, _)| snap.sequence == *seq);
            let raw_meta = read_compile_context(&prev_prog.context).and_then(|c| c.metadata);
            if !empty_tail || raw_meta.is_none() || program_metadata(prev_prog).is_none() {
                report.refuse(
                    ErrorCode::UpgradeRecordedCompile as u16,
                    "compile",
                    format!(
                        "recorded source cannot compile and its log tail cannot be replayed: {}",
                        old_report.message
                    ),
                );
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            }
            fallback_meta = raw_meta;
            fallback_state = true;
        }
    }

    let requested_migration = if changed { spec.migration } else { None };
    let next_ordinal = if changed {
        recorded.as_ref().map_or(1, |r| r.ordinal + 1)
    } else {
        recorded.as_ref().map_or(0, |r| r.ordinal)
    };

    let cand_old_input: Option<&[u8]> = if requested_migration.is_none() {
        None
    } else if fallback_state {
        fallback_meta.as_deref()
    } else {
        recorded.as_ref().map(|r| r.bundle.as_slice())
    };
    let cand_ctx_input: Option<&[u8]> = if !fallback_state || requested_migration.is_none() {
        recorded
            .as_ref()
            .map(|r| r.context.as_slice())
            .or(spec.initial_context)
    } else {
        None
    };

    let expected_recovery_image = head_info.as_ref().map(|(_, img, _, _)| *img);
    let mut cand_img = startup
        .filter(|artifact| {
            !changed
                && spec.migration.is_none()
                && artifact.program.source == cand_digest
                && artifact.program.build == spec.build_digest
                && artifact.program.bundle == bundle_bytes
        })
        .and_then(|mut artifact| {
            artifact.program.ordinal = next_ordinal;
            if !matches_startup(
                &artifact.program,
                recorded.as_ref(),
                expected_recovery_image,
                spec.initial_context,
            ) {
                return None;
            }
            artifact.instantiate()
        })
        .or_else(|| {
            compile_image_sync_for(
                BundleSource::Candidate(&bundle_bytes),
                cand_old_input,
                requested_migration,
                cand_ctx_input,
                spec.library,
                spec.actor,
                spec.build_digest,
                next_ordinal,
                &mut report,
            )
        });
    let mut schema_synthesized = cand_img.as_ref().is_some_and(|c| c.schema_synthesized);

    if cand_img.is_none()
        && fallback_state
        && requested_migration.is_some()
        && let Some(ref prev_prog) = recorded
        && let Some(schema_only) = build_schema_only_metadata(prev_prog)
    {
        report.code = 0;
        report.message.clear();
        report.detail.clear();
        cand_img = compile_image_sync_for(
            BundleSource::Candidate(&bundle_bytes),
            Some(&schema_only),
            requested_migration,
            None,
            spec.library,
            spec.actor,
            spec.build_digest,
            next_ordinal,
            &mut report,
        );
        if cand_img.is_some() {
            schema_synthesized = true;
        }
    }

    if changed
        && cand_img.is_some()
        && let Err((code, class, msg)) = run_startup_check_child(
            spec.executable,
            spec.library,
            &bundle_bytes,
            if schema_synthesized {
                recorded.as_ref().and_then(build_schema_only_metadata)
            } else {
                cand_old_input.map(<[u8]>::to_vec)
            }
            .as_deref(),
            requested_migration,
            if schema_synthesized {
                None
            } else {
                cand_ctx_input
            },
            children == UpgradeChildren::Confined,
            spec.build_digest,
            next_ordinal,
            spec.actor,
        )
    {
        report.refuse(code, class, msg);
        let _ = write!(errors, "{}", report.to_text());
        return Err(1);
    }

    let Some(mut cand_img) = cand_img else {
        if recorded.is_none() && head_info.is_none() {
            if report.code == ErrorCode::UpgradeRecordedCompile as u16 {
                let _ = write!(errors, "{}", report.detail);
                let _ = errors.flush();
                return Err(70);
            }
            if report.code == ErrorCode::UpgradeTimerInterval as u16 {
                let _ = write!(errors, "{}", report.detail);
                emit_diag(
                    errors,
                    ErrorCode::ToolServiceStart,
                    "mo serve could not start the service: service handler failed",
                );
                return Err(1);
            }
        }
        if let Some(ref rec) = recorded
            && !changed
        {
            let diag_msg = report.message.clone();
            report.refuse(
                ErrorCode::UpgradeRecordedCompile as u16,
                "compile",
                format!(
                    "recorded source from build {} could not compile: {diag_msg}",
                    hex_encode(&rec.build)
                ),
            );
        }
        let _ = write!(errors, "{}", report.to_text());
        return Err(1);
    };

    if changed && let Some(ref prev_prog) = recorded {
        let old_meta = program_metadata(prev_prog);
        let next_meta = program_metadata(&cand_img.program);
        if !compare_programs(
            prev_prog,
            old_meta.as_ref(),
            &cand_img.program,
            next_meta.as_ref(),
            spec.migration,
            &mut report,
        ) {
            let _ = write!(errors, "{}", report.to_text());
            return Err(1);
        }
    }

    pre_activate(&cand_img, children, errors)?;

    if recorded.is_none()
        && let Some((_, head_img, _, _)) = &head_info
        && *head_img != cand_img.program.image
        && !spec.adopt
    {
        report.refuse(
            ErrorCode::UpgradeSourceMismatch as u16,
            "adoption",
            "legacy image differs; explicit --adopt requires verified replay",
        );
        let _ = write!(errors, "{}", report.to_text());
        return Err(1);
    }

    store.pending_owner = actor_identity;

    let mut service_loop = if changed {
        let Some(prev_prog) = recorded else {
            report.refuse(
                ErrorCode::UpgradeInvalidValue as u16,
                "store",
                "missing recorded program for upgrade",
            );
            let _ = write!(errors, "{}", report.to_text());
            return Err(1);
        };
        if fallback_state {
            let Some((head_snap, _, head_seq, _)) = head_info else {
                report.refuse(
                    ErrorCode::UpgradeInvalidValue as u16,
                    "store",
                    "missing snapshot for fallback upgrade",
                );
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            };
            let Some(migrated) = run_migration_state(
                &cand_img.image,
                cand_img.service,
                spec.migration,
                None,
                &head_snap.bytes,
                false,
                schema_synthesized,
                &mut report,
            ) else {
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            };
            let prev_snap = StoreRecord {
                kind: StoreRecordKind::State,
                sequence: head_seq,
                image: prev_prog.image,
                bytes: head_snap.bytes,
            };
            let next_snap = StoreRecord {
                kind: StoreRecordKind::State,
                sequence: head_seq,
                image: cand_img.program.image,
                bytes: migrated.clone(),
            };
            cand_img.program.ordinal = prev_prog.ordinal + 1;
            report.activated = true;
            report.ordinal = cand_img.program.ordinal;
            report.head = head_seq;
            report.message = format!("upgraded to ordinal {}", cand_img.program.ordinal);
            let act = StoreActivation {
                previous: prev_prog,
                candidate: cand_img.program.clone(),
                previous_state: prev_snap,
                candidate_state: next_snap,
                migration: spec.migration.unwrap_or("").to_string(),
                report_json: report.to_json(spec.migration),
            };
            let mut svc = match ServiceLoop::open_from_state(
                cand_img.image,
                cand_img.service,
                store,
                spec.limits,
                spec.build_digest,
                MO_BUILD_LABEL.to_string(),
                head_seq,
                migrated,
                spec.now_monotonic_us,
            ) {
                Ok(svc) => svc,
                Err(st) => {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "restart",
                        service_status_text(st),
                    );
                    let _ = write!(errors, "{}", report.to_text());
                    return Err(1);
                }
            };
            if svc.store_mut().activate(&act) != ActivationStatus::Activated {
                report.refuse(
                    ErrorCode::UpgradeInvalidValue as u16,
                    "store",
                    "activation failed; reopen the folder before retrying",
                );
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            }
            let _ = write!(output, "{}", report.to_text());
            let _ = output.flush();
            svc
        } else {
            let Some(old_img) = old_compiled else {
                report.refuse(
                    ErrorCode::UpgradeRecordedCompile as u16,
                    "compile",
                    "recorded source failed to compile",
                );
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            };
            let (mut old_svc, _, _) = match ServiceLoop::open_with_expected_image(
                old_img.image,
                old_img.service,
                store,
                spec.limits,
                spec.build_digest,
                MO_BUILD_LABEL.to_string(),
                spec.now_monotonic_us,
                false,
                expected_recovery_image,
            ) {
                Ok(v) => v,
                Err(st) => {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "replay",
                        service_status_text(st),
                    );
                    let _ = write!(errors, "{}", report.to_text());
                    return Err(1);
                }
            };
            let old_state_type_name = old_svc
                .file()
                .types
                .get(old_svc.service_def().state_type)
                .name
                .as_deref();
            let Some(migrated) = run_migration_state(
                &cand_img.image,
                cand_img.service,
                spec.migration,
                old_state_type_name,
                old_svc.encoded_state(),
                false,
                false,
                &mut report,
            ) else {
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            };
            let head = old_svc.sequence();
            let prev_snap = StoreRecord {
                kind: StoreRecordKind::State,
                sequence: head,
                image: prev_prog.image,
                bytes: old_svc.encoded_state().to_vec(),
            };
            let next_snap = StoreRecord {
                kind: StoreRecordKind::State,
                sequence: head,
                image: cand_img.program.image,
                bytes: migrated.clone(),
            };
            cand_img.program.ordinal = prev_prog.ordinal + 1;
            report.activated = true;
            report.ordinal = cand_img.program.ordinal;
            report.head = head;
            report.message = format!("upgraded to ordinal {}", cand_img.program.ordinal);
            let act = StoreActivation {
                previous: prev_prog,
                candidate: cand_img.program.clone(),
                previous_state: prev_snap,
                candidate_state: next_snap,
                migration: spec.migration.unwrap_or("").to_string(),
                report_json: report.to_json(spec.migration),
            };
            let prepared = match old_svc.prepare_swap(
                cand_img.image,
                cand_img.service,
                migrated,
                spec.now_monotonic_us,
            ) {
                Ok(p) => p,
                Err(st) => {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "swap",
                        service_status_text(st),
                    );
                    let _ = write!(errors, "{}", report.to_text());
                    return Err(1);
                }
            };
            if old_svc.store_mut().activate(&act) != ActivationStatus::Activated {
                report.refuse(
                    ErrorCode::UpgradeInvalidValue as u16,
                    "store",
                    "activation failed; reopen the folder before retrying",
                );
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            }
            old_svc.finish_swap(prepared);
            let _ = write!(output, "{}", report.to_text());
            let _ = output.flush();
            old_svc
        }
    } else {
        let need_record = recorded.is_none() && head_info.is_none();
        let (mut svc, _was_empty, replayed) = match ServiceLoop::open_with_expected_image(
            cand_img.image,
            cand_img.service,
            store,
            spec.limits,
            spec.build_digest,
            MO_BUILD_LABEL.to_string(),
            spec.now_monotonic_us,
            need_record,
            expected_recovery_image,
        ) {
            Ok(v) => v,
            Err(st) => {
                if recorded.is_none() && head_info.is_none() {
                    emit_diag(
                        errors,
                        ErrorCode::ToolServiceStart,
                        &format!(
                            "mo serve could not start the service: {}",
                            service_status_text(st)
                        ),
                    );
                } else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "replay",
                        service_status_text(st),
                    );
                    let _ = write!(errors, "{}", report.to_text());
                }
                return Err(1);
            }
        };

        let adopted = head_info.as_ref().is_some_and(|(_, head_img, _, _)| {
            recorded.is_none()
                || *head_img != cand_img.program.image
                || recorded
                    .as_ref()
                    .is_some_and(|r| r.build != cand_img.program.build)
        });

        if adopted {
            let Some((head_snap, _, _, _)) = head_info else {
                return Err(1);
            };
            cand_img.program.ordinal = recorded.as_ref().map_or(1, |r| r.ordinal + 1);
            let suffix = if replayed == 0 {
                "; zero records were verified because the tail is empty"
            } else {
                ""
            };
            report.class = "adoption".to_string();
            report.message =
                format!("program adopted after verifying {replayed} log records{suffix}");
            report.activated = true;
            report.ordinal = cand_img.program.ordinal;
            report.head = svc.sequence();

            let previous_program = match recorded.clone() {
                Some(r) => r,
                None => {
                    let Some(old_schema) = export_schema_digest(&head_snap.bytes) else {
                        report.refuse(
                            ErrorCode::UpgradeInvalidValue as u16,
                            "store",
                            "legacy snapshot schema is invalid",
                        );
                        let _ = write!(errors, "{}", report.to_text());
                        return Err(1);
                    };
                    StoredProgram {
                        source: [0u8; 32],
                        build: [0u8; 32],
                        schema: old_schema,
                        context_digest: [0u8; 32],
                        image: head_snap.image,
                        ordinal: 0,
                        bundle: Vec::new(),
                        context: Vec::new(),
                    }
                }
            };
            let current_snap = StoreRecord {
                kind: StoreRecordKind::State,
                sequence: svc.sequence(),
                image: cand_img.program.image,
                bytes: svc.encoded_state().to_vec(),
            };
            let act = StoreActivation {
                previous: previous_program,
                candidate: cand_img.program.clone(),
                previous_state: head_snap,
                candidate_state: current_snap,
                migration: "adopted".to_string(),
                report_json: report.to_json(None),
            };
            if svc.store_mut().adopt(&act, recorded.is_none()) != ActivationStatus::Activated {
                report.refuse(
                    ErrorCode::UpgradeInvalidValue as u16,
                    "store",
                    "verified adoption failed; reopen the folder before retrying",
                );
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            }
            let _ = write!(output, "{}", report.to_text());
            let _ = output.flush();
        } else if need_record {
            let snap = StoreRecord {
                kind: StoreRecordKind::State,
                sequence: svc.sequence(),
                image: svc.image_key(),
                bytes: svc.encoded_state().to_vec(),
            };
            cand_img.program.ordinal = 0;
            if let Err(st) = svc.store_mut().record_program(&cand_img.program, &snap) {
                report.refuse(
                    ErrorCode::UpgradeInvalidValue as u16,
                    "store",
                    format!(
                        "program recording failed: {}",
                        st.text().unwrap_or("reopen the folder before retrying")
                    ),
                );
                let _ = write!(errors, "{}", report.to_text());
                return Err(1);
            }
        } else if let Some(ref rec) = recorded
            && spec.upgrade
        {
            report.already_active = true;
            report.class = "compatible".to_string();
            report.message = "candidate source is already active".to_string();
            report.ordinal = rec.ordinal;
            report.head = svc.sequence();
            let _ = write!(output, "{}", report.to_text());
            let _ = output.flush();
        }
        svc
    };

    if service_loop.image.engine() != spec.engine
        && let Err(error) = service_loop.image.set_engine(spec.engine)
    {
        emit_diag(errors, ErrorCode::ToolServiceStart, &error.to_string());
        return Err(1);
    }
    if let Err(st) = service_loop.store_mut().record_pending_actor_owner() {
        emit_diag(
            errors,
            ErrorCode::ToolServiceStart,
            st.text().unwrap_or("could not record actor owner"),
        );
        return Err(1);
    }

    Ok(OpenedDurableService {
        service_loop,
        program: cand_img.program,
        children,
    })
}

#[cfg(unix)]
pub fn run_serve_service(
    opts: &ServeOptions<'_>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    reset_signal();
    if let Err(e) = install_signal_handlers() {
        emit_diag(
            errors,
            ErrorCode::ToolServiceStart,
            &format!("mo serve could not watch for stop signals: {e}"),
        );
        return 1;
    }

    if let Err(reason) = crate::store_path::refuse_legacy_actor_store(opts.data_dir) {
        emit_diag(errors, ErrorCode::ToolServiceStart, &reason);
        return 1;
    }

    if let Err(reason) = check_data_directory(opts.data_dir) {
        emit_diag(errors, ErrorCode::ToolServiceStart, &reason);
        return 1;
    }

    let mut candidate_bundle: Option<(Vec<u8>, [u8; 32])> = None;
    if let Some(entry_raw) = opts.entry_file {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        match bundle_candidate(
            entry_raw,
            opts.library,
            true,
            opts.migration_file,
            opts.migration,
            &mut diags,
            &mut sources,
        ) {
            Some(pair) => candidate_bundle = Some(pair),
            None => {
                if diags.has_any() {
                    emit_diag_bag(errors, &sources, &mut diags);
                } else {
                    emit_diag(
                        errors,
                        ErrorCode::ToolServiceStart,
                        "mo serve could not bundle the entry source",
                    );
                }
                return 1;
            }
        }
    }

    let db_path = match crate::store_path::resolve_single_serve_store_wait(
        opts.data_dir,
        opts.actor,
        candidate_bundle.as_ref().map(|(b, _)| b.as_slice()),
    ) {
        Ok(p) => p,
        Err((rc, msg)) => {
            let _ = writeln!(errors, "{msg}");
            let _ = errors.flush();
            return rc;
        }
    };
    let mut net_handles: Option<(Listener, Option<AdminConfig>)> = None;
    let opened = match open_or_upgrade_durable_service(
        &DurableBundleInput {
            engine: opts.engine,
            candidate: candidate_bundle,
            initial_context: None,
            actor: opts.actor,
            db_path: &db_path,
            library: opts.library,
            upgrade: opts.upgrade,
            adopt: opts.adopt,
            migration: opts.migration,
            unconfined: opts.unconfined,
            limits: opts.limits,
            executable: &opts.executable,
            build_digest: opts.build_digest,
            now_monotonic_us: 0,
        },
        &mut |cand_img, children, errors| {
            let token_env = cand_img
                .image
                .file()
                .string(cand_img.image.file().services[cand_img.service as usize].token_env)
                .to_string();
            let bearer_env = if token_env == "_MO_ACTOR" || token_env == "_MO_DURABLE_ACTOR" {
                None
            } else {
                Some(token_env.as_str())
            };
            let listener = match Listener::open_tcp(
                &ListenerConfig {
                    address: opts.bind.map(str::to_string),
                    port: opts.port,
                    expose: false,
                },
                bearer_env,
            ) {
                Ok(l) => l,
                Err(ListenerStatus::Credential) => {
                    emit_diag(
                        errors,
                        ErrorCode::ToolServiceStart,
                        &format!(
                            "mo serve could not read the token from environment variable {token_env}: it is missing or invalid"
                        ),
                    );
                    return Err(1);
                }
                Err(st) => {
                    emit_diag(
                        errors,
                        ErrorCode::ToolServiceStart,
                        &format!(
                            "mo serve could not listen on port {}: {}",
                            opts.port,
                            st.text().unwrap_or("listen failed")
                        ),
                    );
                    return Err(1);
                }
            };

            if let Some(ready_path) = opts.ready_file {
                crate::clear_ready_file(ready_path);
            }
            let admin_cfg = match opts.admin_socket {
                Some(sock_path) => match Listener::open_unix(sock_path) {
                    Ok(adm_listener) => Some(AdminConfig {
                        listener: adm_listener,
                        executable: opts.executable.clone(),
                        library: opts.library.map(Path::to_path_buf),
                        children,
                        actor: None,
                        upgrade_sync: None,
                    }),
                    Err(ListenerStatus::Config) => {
                        let _ = writeln!(
                            errors,
                            "error E1409: mo serve could not open admin socket at {}: the socket path is empty or longer than UNIX_PATH_MAX",
                            sock_path.display()
                        );
                        return Err(1);
                    }
                    Err(st) => {
                        let _ = writeln!(
                            errors,
                            "error E1409: mo serve could not open admin socket at {}: {}",
                            sock_path.display(),
                            st.text().unwrap_or("open failed")
                        );
                        return Err(1);
                    }
                },
                None => None,
            };
            net_handles = Some((listener, admin_cfg));
            Ok(())
        },
        output,
        errors,
    ) {
        Ok(o) => o,
        Err(rc) => return rc,
    };

    let Some((listener, admin_cfg)) = net_handles else {
        return 1;
    };
    let service_loop = opened.service_loop;
    let children = opened.children;

    let bound_port = listener.port();
    let numeric = format!("127.0.0.1:{bound_port}");
    let named = format!("localhost:{bound_port}");
    let mut authorities = vec![numeric.clone(), named];
    if let Some(ah) = opts.allow_host {
        authorities.push(ah.to_string());
    }

    let has_admin = admin_cfg.is_some();
    let event_sink = Box::new(|ev: &ServiceEvent| match ev {
        ServiceEvent::FailureCaptured {
            id,
            handler,
            reason,
            defect_text,
        } => {
            eprint!("mo serve: failure: {handler}: {reason}\nbug: {defect_text}");
            if !defect_text.ends_with('\n') {
                eprintln!();
            }
            if *id > 0 {
                eprintln!("  record: {id}");
            }
        }
        ServiceEvent::Restarted { restarts, reason } => {
            eprintln!("mo serve: restart: {restarts} of 3: {reason}");
        }
        ServiceEvent::Stopped { reason } => {
            eprintln!("mo serve: stop: {reason}");
        }
    });

    let mut server =
        match ProtocolServer::new(service_loop, listener, authorities, admin_cfg, event_sink) {
            Ok(s) => s,
            Err(msg) => {
                let _ = writeln!(
                    errors,
                    "error E1409: mo serve could not start the service: {msg}"
                );
                return 1;
            }
        };

    if has_admin && children != UpgradeChildren::Confined {
        let msg = if children == UpgradeChildren::Refused {
            "refused, because this host cannot confine the compile children; --unconfined accepts upgrades unconfined"
        } else {
            "the compile children are not confined (--unconfined)"
        };
        let _ = writeln!(errors, "mo serve: upgrades: {msg}");
        let _ = errors.flush();
    }

    let listen_url = format!("http://{numeric}/mcp");
    if let Some(ready_path) = opts.ready_file
        && let Err(err) =
            crate::write_ready_file(ready_path, &listen_url, bound_port, opts.data_dir)
    {
        let _ = writeln!(
            errors,
            "error E1409: mo serve could not write ready file: {err}"
        );
        return 1;
    }
    let _ready_guard = crate::ReadyFileGuard(opts.ready_file);

    if writeln!(output, "mo serve: listening on {listen_url}").is_err() || output.flush().is_err() {
        let _ = writeln!(
            errors,
            "error E1409: mo serve could not write its listening line"
        );
        return 1;
    }

    loop {
        if is_signalled() || server.service_stopped() || server.store_unsafe() {
            server.stop_accepting();
            if !server.has_connections() {
                break;
            }
        }
        let until_us = server
            .now_monotonic_us()
            .saturating_add(MO_CLI_SERVE_TICK_US);
        if let Err(msg) = server.poll_once(until_us) {
            let _ = writeln!(errors, "mo serve: stop: {msg}");
            return 70;
        }
    }

    if server.store_unsafe() {
        let _ = writeln!(
            errors,
            "mo serve: stop: {}",
            StoreStatus::Io.text().unwrap_or(
                "service store failed; reopen it to see whether the last change was saved"
            )
        );
        let _ = errors.flush();
        return 70;
    }
    if server.service_stopped() {
        return MO_EXIT_SERVICE_STOPPED;
    }
    let _ = writeln!(errors, "mo serve: stop: a signal asked the service to stop");
    let _ = errors.flush();
    0
}

fn build_schema_only_metadata(program: &StoredProgram) -> Option<Vec<u8>> {
    let ctx = read_compile_context(&program.context)?;
    let raw = ctx.metadata.as_deref()?;
    let mut meta = read_compile_metadata(raw)?;
    meta.types.clear();
    write_compile_metadata(&meta)
}

#[expect(
    clippy::too_many_arguments,
    reason = "startup door-check helper forwards compile job inputs"
)]
fn run_startup_check_child(
    executable: &Path,
    library: Option<&Path>,
    bundle: &[u8],
    old_bundle: Option<&[u8]>,
    migration: Option<&str>,
    context: Option<&[u8]>,
    confine: bool,
    build_digest: [u8; 32],
    ordinal: u64,
    actor: Option<&str>,
) -> Result<(), (u16, &'static str, String)> {
    let mut job = CompileJob::start_for_actor(
        executable,
        library,
        bundle.to_vec(),
        old_bundle,
        migration,
        context,
        true,
        confine,
        build_digest,
        ordinal,
        actor,
    )
    .map_err(|msg| (ErrorCode::UpgradeCompileDiagnostic as u16, "compile", msg))?;
    loop {
        match job.poll() {
            CompilePoll::Running => std::thread::sleep(std::time::Duration::from_millis(10)),
            CompilePoll::Finished(res) => match *res {
                Ok(_) => return Ok(()),
                Err(e) => return Err(e),
            },
        }
    }
}

pub(crate) fn check_data_directory(dir: &std::path::Path) -> Result<(), String> {
    let reason = match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => "Not a directory".to_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let path = dir.to_string_lossy().replace('\'', "'\\''");
            format!(
                "{}. Check --data. For a new service, create the folder with mkdir -p -- '{path}'",
                io_err_short(&e)
            )
        }
        Err(e) => io_err_short(&e).to_owned(),
    };
    Err(format!(
        "mo serve can't use the data folder {}: {reason}",
        dir.display()
    ))
}

fn io_err_short(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory",
        std::io::ErrorKind::PermissionDenied => "Permission denied",
        std::io::ErrorKind::NotADirectory => "Not a directory",
        _ => "I/O error",
    }
}

#[cfg(test)]
mod tests {
    use super::{StoredProgram, matches_startup};

    #[test]
    fn startup_requires_an_empty_store_or_the_exact_active_generation() {
        let active = StoredProgram {
            source: [1; 32],
            build: [2; 32],
            schema: [3; 32],
            context_digest: [4; 32],
            image: 5,
            ordinal: 6,
            bundle: vec![7],
            context: vec![8],
        };
        let head = Some(active.image);
        let context = Some(active.context.as_slice());
        let recorded = Some(&active);
        assert!(matches_startup(&active, None, None, None));
        assert!(!matches_startup(&active, None, None, context));
        assert!(!matches_startup(&active, None, head, None));
        assert!(!matches_startup(&active, recorded, None, context));
        assert!(!matches_startup(&active, recorded, Some(9), context));
        assert!(!matches_startup(&active, recorded, head, None));
        assert!(!matches_startup(&active, recorded, head, Some(&[9])));

        let matches = |program: &StoredProgram| matches_startup(program, recorded, head, context);
        assert!(matches(&active));
        let mut other = active.clone();
        other.schema[0] ^= 1;
        assert!(!matches(&other));
        other = active.clone();
        other.context.push(9);
        assert!(!matches(&other));
        other = active.clone();
        other.image += 1;
        assert!(!matches(&other));
        other = active.clone();
        other.build[0] ^= 1;
        assert!(!matches(&other));
    }
}
