use mo_base::{DiagBag, SourceMap};
use mo_def::limits::MO_LIMIT_SERVICE_WORK;
use mo_heap::saved::encode_value;
use mo_host::HostContext;
use mo_service::store::ServiceStore;
use mo_service::store_path::resolve_offline_actor_store;
use mo_service::upgrade::bundle::{attach_migration_file, bundle_from_loaded_program};
use mo_service::upgrade::compile::compile_image_sync_for;
use mo_service::upgrade::{UpgradeReport, run_migration_state};
use mo_vm::{Limits, Outcome, Process};

use super::{AlarmInputs, DiffAlarm, MigrationRehearsalResult};

fn fail_rehearsal(
    alarms: &mut Vec<DiffAlarm>,
    subject: &str,
    attempted: bool,
    source: &'static str,
    migration: Option<&str>,
    msg: String,
) -> MigrationRehearsalResult {
    alarms.push(DiffAlarm {
        kind: "migration_unverified",
        subject: subject.to_string(),
        detail: msg.clone(),
    });
    MigrationRehearsalResult {
        attempted,
        verified: false,
        source,
        migration: migration.map(str::to_string),
        message: msg,
    }
}

pub(super) fn rehearse_migration(
    inp: &AlarmInputs<'_>,
    alarms: &mut Vec<DiffAlarm>,
) -> MigrationRehearsalResult {
    let actors_desc = inp.changed_durable_actors.join(", ");
    let Some(mig_name) = inp.migration.filter(|m| !m.is_empty()) else {
        let msg = format!(
            "durable actor state schema changed ({actors_desc}); provide --migrate Module.fn to verify migration"
        );
        return fail_rehearsal(alarms, "durable.state", false, "none", None, msg);
    };

    if inp.changed_durable_actors.len() > 1 {
        let msg = format!(
            "multiple durable actors changed state schema ({actors_desc}); verify each actor migration explicitly with `mo rehearse`"
        );
        return fail_rehearsal(alarms, mig_name, false, "none", Some(mig_name), msg);
    }

    let actor_selector = inp.changed_durable_actors.first().map(String::as_str);
    let actor_selector_bytes = actor_selector.map(str::as_bytes);
    let mut bdiags = DiagBag::new();
    let Some((old_bundle, _)) = bundle_from_loaded_program(
        &inp.old_p.modules,
        &inp.old_s.sources,
        false,
        false,
        &mut bdiags,
    ) else {
        return fail_rehearsal(
            alarms,
            mig_name,
            true,
            "none",
            Some(mig_name),
            "could not bundle OLD program for migration rehearsal".to_string(),
        );
    };
    let Some((mut new_bundle, _)) = bundle_from_loaded_program(
        &inp.new_p.modules,
        &inp.new_s.sources,
        inp.migrate_file.is_none(),
        false,
        &mut bdiags,
    ) else {
        return fail_rehearsal(
            alarms,
            mig_name,
            true,
            "none",
            Some(mig_name),
            "could not bundle NEW program for migration rehearsal".to_string(),
        );
    };
    if let Some(mf) = inp.migrate_file {
        let mut msources = SourceMap::new();
        let Some((attached, _)) =
            attach_migration_file(&new_bundle, mf, &mut bdiags, &mut msources)
        else {
            let msg = bdiags
                .items()
                .first()
                .map(|d| d.message.to_string())
                .unwrap_or_else(|| {
                    "could not bundle migration file for migration rehearsal".to_string()
                });
            return fail_rehearsal(alarms, mig_name, true, "none", Some(mig_name), msg);
        };
        new_bundle = attached;
    }

    let mut report = UpgradeReport::default();
    let Some(old_img) = compile_image_sync_for(
        &old_bundle,
        None,
        None,
        actor_selector_bytes,
        inp.library,
        None,
        [0u8; 32],
        0,
        &mut report,
    ) else {
        let msg = if report.message.is_empty() {
            "OLD program failed to compile for migration rehearsal".to_string()
        } else {
            report.message.clone()
        };
        return fail_rehearsal(alarms, mig_name, true, "none", Some(mig_name), msg);
    };

    let (source_kind, old_state_bytes) = if let Some(dir) = inp.data_dir {
        let db_path = match resolve_offline_actor_store(dir, actor_selector) {
            Ok(p) => p,
            Err(e) => {
                return fail_rehearsal(
                    alarms,
                    mig_name,
                    true,
                    "data_dir",
                    Some(mig_name),
                    format!("could not resolve store in --data {}: {e}", dir.display()),
                );
            }
        };
        match ServiceStore::read_head_snapshot_readonly(&db_path) {
            Ok(Some((_, snap))) => ("data_dir", snap.bytes),
            Ok(None) => {
                return fail_rehearsal(
                    alarms,
                    mig_name,
                    true,
                    "data_dir",
                    Some(mig_name),
                    format!("no saved snapshot found in --data {}", dir.display()),
                );
            }
            Err(e) => {
                return fail_rehearsal(
                    alarms,
                    mig_name,
                    true,
                    "data_dir",
                    Some(mig_name),
                    format!("could not read store {}: {e:?}", db_path.display()),
                );
            }
        }
    } else {
        let old_file = old_img.image.file();
        let old_svc = &old_file.services[old_img.service as usize];
        let mut proc = Process::new(
            &old_img.image,
            Limits::default(),
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let (outcome, _) = proc.call_with_budget(old_svc.start, Vec::new(), MO_LIMIT_SERVICE_WORK);
        let init_val = match outcome {
            Outcome::Returned(v) => v,
            Outcome::Failed(d) | Outcome::Stopped(d) => {
                return fail_rehearsal(
                    alarms,
                    mig_name,
                    true,
                    "synthetic_initial",
                    Some(mig_name),
                    format!("OLD actor initial state failed: {}", d.reason),
                );
            }
        };
        let mut buf = Vec::new();
        if encode_value(&old_file.types, old_svc.state_type, &init_val, &mut buf).is_err() {
            return fail_rehearsal(
                alarms,
                mig_name,
                true,
                "synthetic_initial",
                Some(mig_name),
                "could not encode synthetic OLD initial state".to_string(),
            );
        }
        ("synthetic_initial", buf)
    };

    let Some(next_img) = compile_image_sync_for(
        &new_bundle,
        Some(&old_bundle),
        Some(mig_name),
        actor_selector_bytes,
        inp.library,
        None,
        [0u8; 32],
        1,
        &mut report,
    ) else {
        let msg = if report.message.is_empty() {
            format!("migration `{mig_name}` failed to compile or check")
        } else {
            report.message.clone()
        };
        return fail_rehearsal(alarms, mig_name, true, source_kind, Some(mig_name), msg);
    };

    let old_state_type_name = old_img
        .image
        .file()
        .types
        .get(old_img.image.file().services[old_img.service as usize].state_type)
        .name
        .as_deref();

    let (mig_img, mig_svc) = next_img.migration_target();
    let migrated = run_migration_state(
        mig_img,
        mig_svc,
        Some(mig_name),
        old_state_type_name,
        &old_state_bytes,
        true,
        old_img.schema_synthesized || next_img.schema_synthesized,
        &mut report,
    );
    if migrated.is_some() && report.code == 0 {
        MigrationRehearsalResult {
            attempted: true,
            verified: true,
            source: source_kind,
            migration: Some(mig_name.to_string()),
            message: format!(
                "migration `{mig_name}` rehearsed cleanly against {source_kind} state"
            ),
        }
    } else {
        let msg = if report.message.is_empty() {
            format!("migration `{mig_name}` failed during rehearsal")
        } else {
            report.message.clone()
        };
        fail_rehearsal(alarms, mig_name, true, source_kind, Some(mig_name), msg)
    }
}
