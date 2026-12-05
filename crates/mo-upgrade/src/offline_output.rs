use std::fmt::Write as _;

use mo_service::binary::failure::{FailureContextStatus, FailureRecord};
use mo_service::binary::{push_json_string, sanitize_terminal_text};
use mo_service::history::FailureSignature;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeStatus {
    Succeeded,
    Defect,
    Work,
    Memory,
    StateSize,
    Refused,
}

impl OutcomeStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Defect => "defect",
            Self::Work => "work",
            Self::Memory => "memory",
            Self::StateSize => "state_size",
            Self::Refused => "refused",
        }
    }

    #[must_use]
    pub const fn is_failure(self) -> bool {
        matches!(
            self,
            Self::Defect | Self::Work | Self::Memory | Self::StateSize
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyKind {
    Ok,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayClass {
    Reproduced,
    Different,
    NotReproduced,
    Refused,
}

impl ReplayClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reproduced => "reproduced",
            Self::Different => "different",
            Self::NotReproduced => "not_reproduced",
            Self::Refused => "refused",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Verified,
    NotFixed,
    Unverified,
    Refused,
}

impl Verdict {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::NotFixed => "not_fixed",
            Self::Unverified => "unverified",
            Self::Refused => "refused",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub status: OutcomeStatus,
    pub signature: Option<FailureSignature>,
    pub reply: ReplyKind,
    pub state_changed: bool,
}

#[derive(Debug, Clone)]
pub struct OfflineRun {
    pub outcome: RunOutcome,
    pub context_status: FailureContextStatus,
    pub context: String,
    pub refusal: Option<String>,
}

#[must_use]
pub fn signature_from_record(rec: &FailureRecord) -> FailureSignature {
    FailureSignature {
        class: rec.class,
        reason: rec.reason.clone(),
        limit: rec.limit.clone(),
        limit_value: rec.limit_value,
        function: rec.function,
        file: rec.file,
        start: rec.start,
        end: rec.end,
    }
}

#[must_use]
pub fn signature_match(a: &FailureSignature, b: &FailureSignature) -> bool {
    if a.class != b.class {
        return false;
    }
    match a.class {
        0 => {
            a.reason == b.reason
                && a.function == b.function
                && a.file == b.file
                && a.start == b.start
                && a.end == b.end
        }
        1 => a.limit_value == b.limit_value,
        2 | 3 => a.limit == b.limit && a.limit_value == b.limit_value,
        _ => false,
    }
}

#[must_use]
pub fn classify_replay(recorded: &FailureSignature, offline: &RunOutcome) -> ReplayClass {
    match offline.status {
        OutcomeStatus::Refused => ReplayClass::Refused,
        OutcomeStatus::Succeeded => ReplayClass::NotReproduced,
        _ => match &offline.signature {
            Some(sig) if signature_match(recorded, sig) => ReplayClass::Reproduced,
            _ => ReplayClass::Different,
        },
    }
}

#[must_use]
pub fn compute_verdict(original: ReplayClass, revised: &RunOutcome) -> Verdict {
    if original == ReplayClass::Refused || revised.status == OutcomeStatus::Refused {
        return Verdict::Refused;
    }
    if original != ReplayClass::Reproduced {
        return Verdict::Unverified;
    }
    if revised.status == OutcomeStatus::Succeeded {
        Verdict::Verified
    } else {
        Verdict::NotFixed
    }
}

#[derive(Debug, Clone)]
pub struct OfflineRefusal {
    pub check: &'static str,
    pub message: String,
    pub recorded: Option<String>,
    pub found: Option<String>,
    pub found_label: &'static str,
}

impl OfflineRefusal {
    #[must_use]
    pub fn new(
        check: &'static str,
        message: impl Into<String>,
        recorded: Option<String>,
        found: Option<String>,
    ) -> Self {
        Self {
            check,
            message: message.into(),
            recorded,
            found,
            found_label: "found",
        }
    }

    #[must_use]
    pub fn to_text_line(&self, command: &str) -> String {
        let mut out = format!("{command}: refused: {}: {}", self.check, self.message);
        if let Some(ref rec) = self.recorded
            && !rec.is_empty()
        {
            let _ = write!(out, "; recorded {rec}");
        }
        if let Some(ref fnd) = self.found
            && !fnd.is_empty()
        {
            let _ = write!(out, "; {} {fnd}", self.found_label);
        }
        out.push('\n');
        out
    }

    pub fn push_json(&self, out: &mut String) {
        out.push_str("{\"check\":\"");
        out.push_str(self.check);
        out.push_str("\",\"message\":");
        push_json_string(out, &self.message);
        out.push_str(",\"recorded\":");
        match self.recorded.as_deref().filter(|s| !s.is_empty()) {
            Some(rec) => push_json_string(out, rec),
            None => out.push_str("null"),
        }
        out.push_str(",\"found\":");
        match self.found.as_deref().filter(|s| !s.is_empty()) {
            Some(fnd) => push_json_string(out, fnd),
            None => out.push_str("null"),
        }
        out.push('}');
    }
}

#[must_use]
pub const fn context_status_str(status: FailureContextStatus) -> &'static str {
    match status {
        FailureContextStatus::Complete => "complete",
        FailureContextStatus::Truncated => "truncated",
        FailureContextStatus::Unavailable => "unavailable",
    }
}

#[must_use]
pub fn describe_handler(
    name: &str,
    timer: bool,
    read_only: bool,
    index: u32,
    arguments: u32,
) -> String {
    let kind = if timer {
        "timer"
    } else if read_only {
        "read-only tool"
    } else {
        "updating tool"
    };
    let noun = if arguments == 1 {
        "argument"
    } else {
        "arguments"
    };
    format!(
        "{} ({kind} {index}, {arguments} {noun})",
        sanitize_terminal_text(name)
    )
}

pub fn push_context_text(out: &mut String, label: &str, status: FailureContextStatus, text: &str) {
    let _ = writeln!(out, "{label} ({}):", context_status_str(status));
    for line in text.split('\n') {
        if line.is_empty() && text.ends_with('\n') {
            continue;
        }
        out.push_str("  ");
        out.push_str(&sanitize_terminal_text(line));
        out.push('\n');
    }
}

pub fn push_run_json(out: &mut String, run: &OfflineRun) {
    let x = &run.outcome;
    let failed = x.status.is_failure();
    let returned = matches!(
        x.status,
        OutcomeStatus::Succeeded | OutcomeStatus::StateSize
    );
    out.push_str("{\"status\":\"");
    out.push_str(x.status.as_str());
    out.push_str("\",\"signature\":");
    if failed && let Some(ref sig) = x.signature {
        sig.push_json(out, 1);
    } else {
        out.push_str("null");
    }
    out.push_str(",\"reply\":");
    if !returned {
        out.push_str("null");
    } else if x.reply == ReplyKind::Error {
        out.push_str("\"error\"");
    } else {
        out.push_str("\"ok\"");
    }
    out.push_str(",\"state_changed\":");
    if !returned {
        out.push_str("null");
    } else if x.state_changed {
        out.push_str("true");
    } else {
        out.push_str("false");
    }
    out.push_str(",\"context_status\":");
    if failed {
        let _ = write!(
            out,
            "\"{}\",\"context\":",
            context_status_str(run.context_status)
        );
        push_json_string(out, &run.context);
    } else {
        out.push_str("null,\"context\":null");
    }
    if x.status == OutcomeStatus::Refused {
        out.push_str(",\"refusal\":");
        push_json_string(out, run.refusal.as_deref().unwrap_or("refused"));
    }
    out.push('}');
}

pub fn push_run_text(out: &mut String, label: &str, run: &OfflineRun) {
    let x = &run.outcome;
    let _ = write!(out, "{label}: ");
    match x.status {
        OutcomeStatus::Succeeded => {
            let reply = if x.reply == ReplyKind::Error {
                "error"
            } else {
                "ok"
            };
            let changed = if x.state_changed {
                "state changed"
            } else {
                "state unchanged"
            };
            let _ = writeln!(out, "succeeded, reply {reply}, {changed}");
        }
        OutcomeStatus::Refused => {
            let _ = writeln!(
                out,
                "refused before it started: {}",
                run.refusal.as_deref().unwrap_or("refused")
            );
        }
        _ => {
            if let Some(ref sig) = x.signature {
                let _ = writeln!(out, "{}", sig.to_text());
            } else {
                let _ = writeln!(out, "{}", x.status.as_str());
            }
            push_context_text(out, "stack", run.context_status, &run.context);
        }
    }
}
