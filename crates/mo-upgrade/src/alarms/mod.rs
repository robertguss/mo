mod api;
mod capability;
mod migration;
mod spec;
mod wire;

use std::path::Path;

use mo_check::{CheckedProgram, LibraryMode};

use crate::diff::{AttenuationCall, CapabilityWidening, ContractItem, PubItem, Side};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffAlarm {
    pub kind: &'static str,
    pub subject: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationRehearsalResult {
    pub attempted: bool,
    pub verified: bool,
    pub source: &'static str,
    pub migration: Option<String>,
    pub message: String,
}

pub(crate) struct AlarmInputs<'a> {
    pub old_s: &'a Side,
    pub old_p: &'a CheckedProgram,
    pub new_s: &'a Side,
    pub new_p: &'a CheckedProgram,
    pub old_caps: &'a [String],
    pub added_caps: &'a [String],
    pub old_att: &'a [AttenuationCall],
    pub new_att: &'a [AttenuationCall],
    pub added_att: &'a [AttenuationCall],
    pub removed_att: &'a [AttenuationCall],
    pub dep_widened: &'a [CapabilityWidening],
    pub old_pub: &'a [PubItem],
    pub new_pub: &'a [PubItem],
    pub old_matched: &'a [bool],
    pub changed_pub: &'a [(usize, usize)],
    pub contracts: &'a [ContractItem],
    pub changed_durable_actors: &'a [String],
    pub data_dir: Option<&'a Path>,
    pub migration: Option<&'a str>,
    pub library: Option<&'a Path>,
    pub library_mode: &'a LibraryMode,
}

pub(crate) fn evaluate_trust_receipt_alarms(
    inp: &AlarmInputs<'_>,
) -> (Vec<DiffAlarm>, Option<MigrationRehearsalResult>) {
    let mut alarms = Vec::new();
    spec::check_spec_alarms(
        inp.old_s,
        inp.old_p,
        inp.new_s,
        inp.new_p,
        inp.library_mode,
        &mut alarms,
    );
    wire::check_wire_schema_alarms(inp.old_p, inp.new_p, &mut alarms);
    capability::check_capability_alarms(
        inp.old_caps,
        inp.added_caps,
        inp.old_att,
        inp.new_att,
        inp.added_att,
        inp.removed_att,
        inp.dep_widened,
        &mut alarms,
    );
    api::check_public_api_alarms(
        inp.old_pub,
        inp.new_pub,
        inp.old_matched,
        inp.changed_pub,
        inp.contracts,
        &mut alarms,
    );
    let rehearsal = if !inp.changed_durable_actors.is_empty() {
        Some(migration::rehearse_migration(inp, &mut alarms))
    } else {
        None
    };
    (alarms, rehearsal)
}
