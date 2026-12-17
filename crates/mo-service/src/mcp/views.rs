use mo_def::limits::MO_LIMIT_SAVED_DEPTH;
use mo_host::websocket::encode_base64;

use crate::json::{JsonValue, find_json_field};

use super::mosv_view::render_state_view;

pub const VIEW_NAMES: &[&str] = &[
    "mo-overview",
    "mo-state",
    "mo-mailbox",
    "mo-timers",
    "mo-memory",
    "mo-supervisor",
    "mo-log",
    "mo-export",
    "mo-failures",
    "mo-upgrade-open",
    "mo-upgrade-page",
    "mo-upgrade-commit",
];

const UPGRADE_PAGE_TEXT_LIMIT: usize = 10_924;

#[derive(Debug, Clone)]
pub struct Stats {
    pub sequence: u64,
    pub snapshot: u64,
    pub encoded_sequence: u64,
    pub elapsed: String,
    pub heap_used: usize,
    pub heap_peak: usize,
    pub heap_limit: usize,
    pub stack: usize,
    pub encoded_bytes: usize,
    pub scratch_peak: usize,
    pub failures: usize,
    pub restarts: usize,
    pub running: bool,
    pub persistent: bool,
    pub failure_window: u64,
    pub restart_window: u64,
    pub timer_count: usize,
    pub stack_limit: usize,
    pub pinned_export_bytes: usize,
    pub retained_failures: i64,
    pub evicted_kinds: String,
}

#[derive(Debug, Clone)]
pub struct ViewMessage {
    pub handler: String,
    pub timer: bool,
    pub arrival: i64,
    pub number: String,
    pub argument_bytes: usize,
    pub size_available: bool,
}

#[derive(Debug, Clone)]
pub struct ViewTimer {
    pub name: String,
    pub interval: String,
    pub next: String,
    pub waiting: bool,
}

#[derive(Debug, Clone)]
pub struct ViewEvent {
    pub number: String,
    pub kind: String,
    pub reason: String,
    pub handler: String,
    pub arrival: i64,
    pub elapsed: String,
    pub record: String,
    pub unavailable: String,
}

#[derive(Debug, Clone)]
pub struct Observation {
    pub service_name: String,
    pub program: String,
    pub build: String,
    pub build_label: String,
    pub stats: Stats,
    pub mailbox: Vec<ViewMessage>,
    pub timers: Vec<ViewTimer>,
    pub events: Vec<ViewEvent>,
    pub log: Vec<ViewMessage>,
    pub uptime: String,
    pub program_source: String,
}

#[derive(Debug, Clone)]
pub struct FailureCatalogRow {
    pub id: i64,
    pub kind: String,
    pub handler: String,
    pub arrival: String,
    pub state_bytes: String,
    pub message_bytes: String,
    pub signature_version: i64,
    pub class: String,
    pub reason: String,
    pub limit: String,
    pub limit_value: String,
    pub function: String,
    pub file: String,
    pub start: String,
    pub end: String,
}

#[derive(Debug, Clone, Default)]
pub struct UpgradeToolArgs {
    pub base: String,
    pub candidate: String,
    pub total: String,
    pub migration: String,
    pub slot: String,
    pub index: String,
    pub offset: String,
    pub bytes: String,
    pub force_purge: bool,
}

#[must_use]
pub fn upgrade_kind(index: usize) -> u32 {
    match VIEW_NAMES.get(index).copied() {
        Some("mo-upgrade-open") => 1,
        Some("mo-upgrade-page") => 2,
        Some("mo-upgrade-commit") => 3,
        _ => 0,
    }
}

fn arguments_of(index: usize) -> &'static [&'static str] {
    match VIEW_NAMES.get(index).copied() {
        Some("mo-state") => &["path"],
        Some("mo-mailbox" | "mo-timers") => &["offset"],
        Some("mo-supervisor") => &["after", "before"],
        Some("mo-log" | "mo-failures") => &["after"],
        Some("mo-export") => &["kind", "failure", "export", "offset"],
        Some("mo-upgrade-open") => &["base", "candidate", "total", "migration"],
        Some("mo-upgrade-page") => &["slot", "index", "offset", "total", "bytes"],
        Some("mo-upgrade-commit") => &["slot", "base", "force_purge"],
        _ => &[],
    }
}

fn required_of(index: usize) -> &'static [&'static str] {
    match VIEW_NAMES.get(index).copied() {
        Some("mo-export") => &["kind"],
        Some("mo-upgrade-open") => &["base", "candidate", "total"],
        Some("mo-upgrade-page") => &["slot", "index", "offset", "total", "bytes"],
        Some("mo-upgrade-commit") => &["slot", "base"],
        _ => &[],
    }
}

fn is_lower_hex(text: &str, size: usize) -> bool {
    text.len() == size
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[must_use]
pub fn admin_tool_names() -> Vec<String> {
    VIEW_NAMES.iter().map(|&n| n.to_string()).collect()
}

#[must_use]
pub fn admin_catalog() -> Vec<JsonValue> {
    let descriptions = [
        "Runtime identities, recovery position and live counters. Independent observations are not an atomic snapshot. Retained failure records are available from mo-failures. State export uses mo-export.",
        "Current saved state, including private fields. Optional path contains field names or nonnegative indexes. Large views explicitly truncate; use mo-export for complete saved bytes.",
        "Queued handler names, arrival times and encoded argument sizes where available, never argument values. A truncated page names the next offset. Does not execute handlers.",
        "Timer names, intervals, next due elapsed times and waiting ticks. A truncated page names the next offset. Does not execute handlers.",
        "Live heap use, peak and limit, stack capacity and encoded state bytes. Includes native export pin bytes. Retained diagnostics use separate bounded native storage.",
        "Retained in-memory supervisor events, newest first, optionally after or before an event number. A truncated page names the next arguments. Events are lost on process exit; capture refusals include an explicit reason.",
        "Committed message metadata since the last snapshot, oldest first, optionally after a sequence. Older successful messages are not retained. Does not execute handlers.",
        "Export saved state as immutable MOEX v1 pages. Start with kind state; continue with returned export id and offset. Pages expire after 60 seconds idle or replacement. Final page releases the pin. Use mo fetch --admin-socket PATH on the service host to obtain a verified private state artifact. Failure export selects a retained record id.",
        "Retained failure records, oldest first; after selects a later page. Capture refusals remain in mo-supervisor.",
        "Reserve the single upload slot for a canonical MOSB bundle (at most 1048576 bytes), naming base and candidate SHA-256 digests and total bytes. Optional migration names a pure function. Returns slot; expires after 60 seconds without progress. Does not activate.",
        "Write the next page to slot: zero-based consecutive index and byte offset, unchanged total, padded base64 bytes. Each decoded page is 8192 bytes except the shorter final page. Final page verifies the candidate digest and starts compilation, without activation.",
        "Commit slot against base SHA-256: waits for compilation and the candidate's promises, examples and tests, then replaces the program and migrates state at a message boundary in one transaction. Returns the activation report with committed ordinal. Failed checks refuse with E1433, unfinished ones with E1432; refusal preserves the old program and state.",
    ];
    let integer = JsonValue::Object(vec![
        ("type".to_string(), JsonValue::string("integer")),
        ("minimum".to_string(), JsonValue::int(0)),
    ]);
    let mut tools = Vec::with_capacity(VIEW_NAMES.len());
    for (i, &name) in VIEW_NAMES.iter().enumerate() {
        let mut properties = Vec::new();
        for &key in arguments_of(i) {
            let prop = match key {
                "path" => JsonValue::Object(vec![
                    ("type".to_string(), JsonValue::string("array")),
                    (
                        "maxItems".to_string(),
                        JsonValue::uint(MO_LIMIT_SAVED_DEPTH),
                    ),
                    (
                        "items".to_string(),
                        JsonValue::Object(vec![(
                            "anyOf".to_string(),
                            JsonValue::Array(vec![
                                JsonValue::Object(vec![(
                                    "type".to_string(),
                                    JsonValue::string("string"),
                                )]),
                                integer.clone(),
                            ]),
                        )]),
                    ),
                ]),
                "kind" => JsonValue::Object(vec![
                    ("type".to_string(), JsonValue::string("string")),
                    (
                        "enum".to_string(),
                        JsonValue::Array(vec![
                            JsonValue::string("state"),
                            JsonValue::string("failure"),
                        ]),
                    ),
                ]),
                "export" | "slot" => JsonValue::Object(vec![
                    ("type".to_string(), JsonValue::string("string")),
                    ("pattern".to_string(), JsonValue::string("^[0-9a-f]{32}$")),
                ]),
                "base" | "candidate" => JsonValue::Object(vec![
                    ("type".to_string(), JsonValue::string("string")),
                    ("pattern".to_string(), JsonValue::string("^[0-9a-f]{64}$")),
                ]),
                "migration" => JsonValue::Object(vec![
                    ("type".to_string(), JsonValue::string("string")),
                    ("minLength".to_string(), JsonValue::int(1)),
                    ("maxLength".to_string(), JsonValue::int(255)),
                ]),
                "bytes" => JsonValue::Object(vec![
                    ("type".to_string(), JsonValue::string("string")),
                    (
                        "maxLength".to_string(),
                        JsonValue::uint(UPGRADE_PAGE_TEXT_LIMIT as u64),
                    ),
                ]),
                "force_purge" => {
                    JsonValue::Object(vec![("type".to_string(), JsonValue::string("boolean"))])
                }
                _ => integer.clone(),
            };
            properties.push((key.to_string(), prop));
        }
        let kind = upgrade_kind(i);
        let annotations = if kind != 0 {
            vec![
                ("readOnlyHint".to_string(), JsonValue::Bool(false)),
                ("destructiveHint".to_string(), JsonValue::Bool(kind == 3)),
                ("idempotentHint".to_string(), JsonValue::Bool(false)),
                ("openWorldHint".to_string(), JsonValue::Bool(false)),
            ]
        } else if name == "mo-export" {
            vec![
                ("readOnlyHint".to_string(), JsonValue::Bool(true)),
                ("idempotentHint".to_string(), JsonValue::Bool(true)),
                ("openWorldHint".to_string(), JsonValue::Bool(false)),
            ]
        } else {
            vec![
                ("readOnlyHint".to_string(), JsonValue::Bool(true)),
                ("idempotentHint".to_string(), JsonValue::Bool(true)),
            ]
        };
        tools.push(JsonValue::Object(vec![
            ("name".to_string(), JsonValue::string(name)),
            (
                "description".to_string(),
                JsonValue::string(descriptions[i]),
            ),
            (
                "inputSchema".to_string(),
                JsonValue::Object(vec![
                    ("type".to_string(), JsonValue::string("object")),
                    ("properties".to_string(), JsonValue::Object(properties)),
                    (
                        "required".to_string(),
                        JsonValue::Array(
                            required_of(i)
                                .iter()
                                .map(|&k| JsonValue::string(k))
                                .collect(),
                        ),
                    ),
                    ("additionalProperties".to_string(), JsonValue::Bool(false)),
                ]),
            ),
            ("annotations".to_string(), JsonValue::Object(annotations)),
        ]));
    }
    tools
}

#[must_use]
pub fn valid_view_args(index: usize, arguments: &JsonValue) -> bool {
    let Some(fields) = arguments.as_object() else {
        return false;
    };
    let allowed = arguments_of(index);
    for (key, value) in fields {
        if !allowed.contains(&key.as_str()) {
            return false;
        }
        match key.as_str() {
            "path" => {
                let Some(items) = value.as_array() else {
                    return false;
                };
                if items.len() > MO_LIMIT_SAVED_DEPTH as usize {
                    return false;
                }
                for part in items {
                    match part {
                        JsonValue::String(_) => {}
                        JsonValue::Number(_) => {
                            if part.as_whole_u64().is_none() {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
            }
            "base" | "candidate" | "slot" => {
                let Some(text) = value.as_str() else {
                    return false;
                };
                let expected = if key == "slot" { 32 } else { 64 };
                if !is_lower_hex(text, expected) {
                    return false;
                }
            }
            "migration" | "bytes" => {
                let Some(text) = value.as_str() else {
                    return false;
                };
                let max_len = if key == "bytes" {
                    UPGRADE_PAGE_TEXT_LIMIT
                } else {
                    255
                };
                if text.len() > max_len || (key == "migration" && text.is_empty()) {
                    return false;
                }
            }
            "force_purge" => {
                if value.as_bool().is_none() {
                    return false;
                }
            }
            "kind" if index == 7 => {
                if !matches!(value.as_str(), Some("state" | "failure")) {
                    return false;
                }
            }
            "export" if index == 7 => {
                let Some(id) = value.as_str() else {
                    return false;
                };
                if !is_lower_hex(id, 32) {
                    return false;
                }
            }
            _ => {
                if value.as_whole_u64().is_none() {
                    return false;
                }
            }
        }
    }
    for &req in required_of(index) {
        if find_json_field(fields, req).is_none() {
            return false;
        }
    }
    if index == 7 {
        let kind = find_json_field(fields, "kind").and_then(JsonValue::as_str);
        match kind {
            Some("failure") => {
                let fid = find_json_field(fields, "failure")
                    .and_then(JsonValue::as_whole_u64)
                    .unwrap_or(0);
                if fid == 0 {
                    return false;
                }
            }
            Some("state") => {
                if find_json_field(fields, "failure").is_some() {
                    return false;
                }
            }
            _ => return false,
        }
        let offset = find_json_field(fields, "offset")
            .and_then(JsonValue::as_whole_u64)
            .unwrap_or(0);
        if !offset.is_multiple_of(8192) || offset >= 17_825_792 {
            return false;
        }
        if find_json_field(fields, "export").is_none() && offset != 0 {
            return false;
        }
    }
    true
}

#[must_use]
pub fn view_offset(arguments: &JsonValue) -> u64 {
    arguments
        .get("offset")
        .and_then(JsonValue::as_whole_u64)
        .unwrap_or(0)
}

#[must_use]
pub fn extract_export_id(arguments: &JsonValue) -> String {
    arguments
        .get("export")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_string()
}

#[must_use]
pub fn extract_failure_id(arguments: &JsonValue) -> u64 {
    arguments
        .get("failure")
        .and_then(JsonValue::as_whole_u64)
        .unwrap_or(0)
}

#[must_use]
pub fn extract_failure_after(arguments: &JsonValue) -> u64 {
    arguments
        .get("after")
        .and_then(JsonValue::as_whole_u64)
        .unwrap_or(0)
}

#[must_use]
pub fn extract_upgrade_args(arguments: &JsonValue) -> UpgradeToolArgs {
    let field_text = |key: &str| -> String {
        match arguments.get(key) {
            Some(JsonValue::String(s)) => s.clone(),
            Some(JsonValue::Number(n)) => n.clone(),
            Some(JsonValue::Bool(b)) => {
                if *b {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            _ => String::new(),
        }
    };
    UpgradeToolArgs {
        base: field_text("base"),
        candidate: field_text("candidate"),
        total: field_text("total"),
        migration: field_text("migration"),
        slot: field_text("slot"),
        index: field_text("index"),
        offset: field_text("offset"),
        bytes: field_text("bytes"),
        force_purge: arguments
            .get("force_purge")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
    }
}

fn handler_short_name(name: &str) -> &str {
    let plain = name.split('@').next().unwrap_or("");
    plain.rsplit('.').next().unwrap_or("")
}

fn decimal_above(number: &str, bound: u64) -> bool {
    let threshold = bound.to_string();
    number.len() > threshold.len()
        || (number.len() == threshold.len() && number > threshold.as_str())
}

fn decimal_below(number: &str, bound: u64) -> bool {
    let threshold = bound.to_string();
    number.len() < threshold.len()
        || (number.len() == threshold.len() && number < threshold.as_str())
}

fn within_bounds(number: &str, after: Option<u64>, before: Option<u64>) -> bool {
    let low = after.is_none_or(|b| decimal_above(number, b));
    let high = before.is_none_or(|b| decimal_below(number, b));
    low && high
}

fn message_json(item: &ViewMessage) -> JsonValue {
    JsonValue::Object(vec![
        (
            "handler".to_string(),
            JsonValue::string(handler_short_name(&item.handler)),
        ),
        ("timer".to_string(), JsonValue::Bool(item.timer)),
        (
            "arrival_us".to_string(),
            JsonValue::String(item.arrival.to_string()),
        ),
        (
            "sequence".to_string(),
            JsonValue::String(item.number.clone()),
        ),
        (
            "argument_bytes".to_string(),
            if item.size_available {
                JsonValue::String(item.argument_bytes.to_string())
            } else {
                JsonValue::Null
            },
        ),
        (
            "size_unavailable_reason".to_string(),
            if item.size_available {
                JsonValue::Null
            } else {
                JsonValue::string("arguments were not encoded at admission")
            },
        ),
    ])
}

#[must_use]
pub fn render_observation_view(
    index: usize,
    arguments: &JsonValue,
    obs: &Observation,
    saved: &[u8],
    budget: usize,
) -> JsonValue {
    let stats = &obs.stats;
    let start = view_offset(arguments) as usize;
    let after = arguments.get("after").and_then(JsonValue::as_whole_u64);
    let before = arguments.get("before").and_then(JsonValue::as_whole_u64);

    if index == 0 {
        return JsonValue::Object(vec![
            (
                "service".to_string(),
                JsonValue::String(obs.service_name.clone()),
            ),
            (
                "program_identity".to_string(),
                JsonValue::String(obs.program.clone()),
            ),
            (
                "program_source".to_string(),
                if obs.program_source.is_empty() {
                    JsonValue::Null
                } else {
                    JsonValue::String(obs.program_source.clone())
                },
            ),
            (
                "runtime_identity".to_string(),
                if obs.build.is_empty() {
                    JsonValue::Null
                } else {
                    JsonValue::String(obs.build.clone())
                },
            ),
            (
                "runtime_build".to_string(),
                JsonValue::String(obs.build_label.clone()),
            ),
            (
                "observed_elapsed_us".to_string(),
                JsonValue::String(stats.elapsed.clone()),
            ),
            (
                "uptime_us".to_string(),
                JsonValue::String(obs.uptime.clone()),
            ),
            ("running".to_string(), JsonValue::Bool(stats.running)),
            (
                "mailbox_count".to_string(),
                JsonValue::uint(obs.mailbox.len() as u64),
            ),
            (
                "timer_count".to_string(),
                JsonValue::uint(stats.timer_count as u64),
            ),
            (
                "heap_used".to_string(),
                JsonValue::String(stats.heap_used.to_string()),
            ),
            (
                "heap_peak".to_string(),
                JsonValue::String(stats.heap_peak.to_string()),
            ),
            (
                "failures".to_string(),
                JsonValue::uint(stats.failures as u64),
            ),
            (
                "failure_window_us".to_string(),
                JsonValue::String(stats.failure_window.to_string()),
            ),
            (
                "restart_window_us".to_string(),
                JsonValue::String(stats.restart_window.to_string()),
            ),
            (
                "restarts".to_string(),
                JsonValue::uint(stats.restarts as u64),
            ),
            (
                "recovery_sequence".to_string(),
                JsonValue::String(stats.sequence.to_string()),
            ),
            (
                "snapshot_sequence".to_string(),
                JsonValue::String(stats.snapshot.to_string()),
            ),
            (
                "encoded_sequence".to_string(),
                JsonValue::String(stats.encoded_sequence.to_string()),
            ),
            (
                "retained_failures".to_string(),
                if stats.retained_failures < 0 {
                    JsonValue::Null
                } else {
                    JsonValue::int(stats.retained_failures)
                },
            ),
            (
                "evicted_kinds_since_open".to_string(),
                if stats.retained_failures < 0 {
                    JsonValue::Null
                } else {
                    JsonValue::String(stats.evicted_kinds.clone())
                },
            ),
            (
                "failure_capture_available".to_string(),
                JsonValue::Bool(stats.persistent && stats.retained_failures >= 0),
            ),
            ("export_available".to_string(), JsonValue::Bool(true)),
            (
                "observation".to_string(),
                JsonValue::string("independent calls are not an atomic snapshot"),
            ),
        ]);
    }
    if index == 1 {
        let path = arguments
            .get("path")
            .and_then(JsonValue::as_array)
            .unwrap_or(&[]);
        return render_state_view(saved, path, budget, stats.encoded_sequence);
    }
    if index == 4 {
        return JsonValue::Object(vec![
            (
                "heap_used".to_string(),
                JsonValue::String(stats.heap_used.to_string()),
            ),
            (
                "heap_peak".to_string(),
                JsonValue::String(stats.heap_peak.to_string()),
            ),
            (
                "heap_limit".to_string(),
                JsonValue::String(stats.heap_limit.to_string()),
            ),
            (
                "stack_capacity".to_string(),
                JsonValue::String(stats.stack.to_string()),
            ),
            (
                "stack_limit".to_string(),
                JsonValue::String(stats.stack_limit.to_string()),
            ),
            (
                "encoded_state_bytes".to_string(),
                JsonValue::String(stats.encoded_bytes.to_string()),
            ),
            (
                "pinned_export_bytes".to_string(),
                JsonValue::uint(stats.pinned_export_bytes as u64),
            ),
            (
                "diagnostic_scratch_peak".to_string(),
                JsonValue::String(stats.scratch_peak.to_string()),
            ),
            ("export_available".to_string(), JsonValue::Bool(true)),
        ]);
    }

    let mut numbers: Vec<String> = Vec::new();
    let items: Vec<JsonValue> = if index == 2 {
        obs.mailbox.iter().skip(start).map(message_json).collect()
    } else if index == 3 {
        obs.timers
            .iter()
            .map(|t| {
                JsonValue::Object(vec![
                    (
                        "name".to_string(),
                        JsonValue::string(handler_short_name(&t.name)),
                    ),
                    (
                        "interval_us".to_string(),
                        JsonValue::String(t.interval.clone()),
                    ),
                    (
                        "next_due_elapsed_us".to_string(),
                        JsonValue::String(t.next.clone()),
                    ),
                    ("waiting".to_string(), JsonValue::Bool(t.waiting)),
                ])
            })
            .collect()
    } else if index == 5 {
        let filtered: Vec<&ViewEvent> = obs
            .events
            .iter()
            .rev()
            .filter(|ev| within_bounds(&ev.number, after, before))
            .collect();
        numbers = filtered.iter().map(|ev| ev.number.clone()).collect();
        filtered
            .into_iter()
            .map(|ev| {
                JsonValue::Object(vec![
                    ("number".to_string(), JsonValue::String(ev.number.clone())),
                    ("kind".to_string(), JsonValue::String(ev.kind.clone())),
                    ("reason".to_string(), JsonValue::String(ev.reason.clone())),
                    (
                        "handler".to_string(),
                        JsonValue::string(handler_short_name(&ev.handler)),
                    ),
                    (
                        "arrival_us".to_string(),
                        JsonValue::String(ev.arrival.to_string()),
                    ),
                    (
                        "elapsed_us".to_string(),
                        JsonValue::String(ev.elapsed.clone()),
                    ),
                    (
                        "record".to_string(),
                        if ev.record == "0" {
                            JsonValue::Null
                        } else {
                            JsonValue::String(ev.record.clone())
                        },
                    ),
                    (
                        "record_unavailable".to_string(),
                        if ev.unavailable.is_empty() {
                            JsonValue::Null
                        } else {
                            JsonValue::String(ev.unavailable.clone())
                        },
                    ),
                ])
            })
            .collect()
    } else {
        let filtered: Vec<&ViewMessage> = obs
            .log
            .iter()
            .filter(|m| within_bounds(&m.number, after, None))
            .collect();
        numbers = filtered.iter().map(|m| m.number.clone()).collect();
        filtered.into_iter().map(message_json).collect()
    };

    let mut included = Vec::new();
    let mut used = 256usize;
    for item in &items {
        let size = item.compact_byte_len() + 1;
        if used + size > budget {
            break;
        }
        included.push(item.clone());
        used += size;
    }
    let remaining = if index == 3 {
        stats.timer_count.saturating_sub(start)
    } else {
        items.len()
    };
    let omitted = remaining.saturating_sub(included.len());
    let mut entries = vec![
        ("items".to_string(), JsonValue::Array(included.clone())),
        ("complete".to_string(), JsonValue::Bool(omitted == 0)),
        (
            "snapshot_sequence".to_string(),
            JsonValue::String(stats.snapshot.to_string()),
        ),
        (
            "retention".to_string(),
            JsonValue::string(if index == 6 {
                "committed messages since the last snapshot only"
            } else {
                "current in-memory observation; independent calls are not atomic"
            }),
        ),
    ];
    if omitted > 0 {
        entries.push(("truncated".to_string(), JsonValue::uint(omitted as u64)));
        let mut next = Vec::new();
        if index == 2 || index == 3 {
            next.push((
                "offset".to_string(),
                JsonValue::uint((start + included.len()) as u64),
            ));
        } else if let Some(last_str) = included.len().checked_sub(1).and_then(|i| numbers.get(i))
            && let Ok(last) = last_str.parse::<u64>()
        {
            let key = if index == 5 { "before" } else { "after" };
            next.push((key.to_string(), JsonValue::uint(last)));
            if index == 5
                && let Some(bound) = after
            {
                next.push(("after".to_string(), JsonValue::uint(bound)));
            }
        }
        if !next.is_empty() {
            entries.push(("next".to_string(), JsonValue::Object(next)));
        }
    }
    JsonValue::Object(entries)
}

pub struct ExportReplyPage<'a> {
    pub id: &'a str,
    pub sequence: u64,
    pub encoded_sequence: u64,
    pub offset: usize,
    pub total: usize,
    pub pages: usize,
    pub checksum: &'a str,
    pub digest: &'a str,
    pub kind: &'a str,
    pub failure_id: u64,
    pub page_bytes: &'a [u8],
}

#[must_use]
pub fn render_export_error(error: &str) -> JsonValue {
    JsonValue::Object(vec![
        ("error".to_string(), JsonValue::string(error)),
        ("state_effect".to_string(), JsonValue::string("none")),
    ])
}

#[must_use]
pub fn render_export_reply(page: &ExportReplyPage<'_>) -> JsonValue {
    let b64 = encode_base64(page.page_bytes);
    let next = if !page.digest.is_empty() {
        JsonValue::Null
    } else {
        let mut n = vec![
            ("kind".to_string(), JsonValue::string(page.kind)),
            ("export".to_string(), JsonValue::string(page.id)),
            (
                "offset".to_string(),
                JsonValue::uint((page.offset + page.page_bytes.len()) as u64),
            ),
        ];
        if page.kind == "failure" {
            n.push(("failure".to_string(), JsonValue::uint(page.failure_id)));
        }
        JsonValue::Object(n)
    };
    JsonValue::Object(vec![
        ("export".to_string(), JsonValue::string(page.id)),
        ("kind".to_string(), JsonValue::string(page.kind)),
        (
            "failure".to_string(),
            if page.kind == "failure" {
                JsonValue::uint(page.failure_id)
            } else {
                JsonValue::Null
            },
        ),
        ("version".to_string(), JsonValue::int(1)),
        (
            "sequence".to_string(),
            JsonValue::String(page.sequence.to_string()),
        ),
        (
            "encoded_sequence".to_string(),
            JsonValue::String(page.encoded_sequence.to_string()),
        ),
        ("offset".to_string(), JsonValue::uint(page.offset as u64)),
        (
            "length".to_string(),
            JsonValue::uint(page.page_bytes.len() as u64),
        ),
        ("total".to_string(), JsonValue::uint(page.total as u64)),
        ("pages".to_string(), JsonValue::uint(page.pages as u64)),
        ("checksum".to_string(), JsonValue::string(page.checksum)),
        (
            "digest".to_string(),
            if page.digest.is_empty() {
                JsonValue::Null
            } else {
                JsonValue::string(page.digest)
            },
        ),
        ("base64".to_string(), JsonValue::String(b64)),
        ("next".to_string(), next),
    ])
}

#[must_use]
pub fn render_failures_reply(
    after: u64,
    entries: &[FailureCatalogRow],
    extra_omitted: u64,
) -> JsonValue {
    let mut rows = Vec::new();
    let mut unavailable = Vec::new();
    let mut unavailable_count = 0usize;
    let mut last = after;
    let mut omitted = extra_omitted;
    let mut used = 1024usize;
    for entry in entries {
        if entry.id == 0 {
            unavailable_count += 1;
            if after == 0 && unavailable.len() < 8 {
                unavailable.push(JsonValue::Object(vec![
                    ("reason".to_string(), JsonValue::String(entry.kind.clone())),
                    (
                        "arrival".to_string(),
                        JsonValue::String(entry.arrival.clone()),
                    ),
                ]));
            }
            continue;
        }
        if entry.id > 0 && (entry.id as u64) > after {
            let row = JsonValue::Object(vec![
                ("id".to_string(), JsonValue::String(entry.id.to_string())),
                ("kind".to_string(), JsonValue::String(entry.kind.clone())),
                (
                    "handler".to_string(),
                    JsonValue::String(entry.handler.clone()),
                ),
                (
                    "arrival".to_string(),
                    JsonValue::String(entry.arrival.clone()),
                ),
                (
                    "state_bytes".to_string(),
                    JsonValue::String(entry.state_bytes.clone()),
                ),
                (
                    "message_bytes".to_string(),
                    JsonValue::String(entry.message_bytes.clone()),
                ),
                (
                    "signature".to_string(),
                    JsonValue::Object(vec![
                        (
                            "version".to_string(),
                            JsonValue::int(entry.signature_version),
                        ),
                        ("class".to_string(), JsonValue::String(entry.class.clone())),
                        (
                            "reason".to_string(),
                            JsonValue::String(entry.reason.clone()),
                        ),
                        ("limit".to_string(), JsonValue::String(entry.limit.clone())),
                        (
                            "value".to_string(),
                            JsonValue::String(entry.limit_value.clone()),
                        ),
                        (
                            "function".to_string(),
                            JsonValue::String(entry.function.clone()),
                        ),
                        ("file".to_string(), JsonValue::String(entry.file.clone())),
                        ("start".to_string(), JsonValue::String(entry.start.clone())),
                        ("end".to_string(), JsonValue::String(entry.end.clone())),
                    ]),
                ),
            ]);
            let size = row.compact_byte_len() + 1;
            if omitted == 0 && used + size <= 6144 {
                rows.push(row);
                last = entry.id as u64;
                used += size;
            } else {
                omitted += 1;
            }
        }
    }
    JsonValue::Object(vec![
        ("records".to_string(), JsonValue::Array(rows)),
        (
            "unavailable".to_string(),
            JsonValue::Array(unavailable.clone()),
        ),
        (
            "unavailable_omitted".to_string(),
            JsonValue::uint((unavailable_count - unavailable.len()) as u64),
        ),
        ("truncated".to_string(), JsonValue::uint(omitted)),
        (
            "next".to_string(),
            if omitted > 0 {
                JsonValue::Object(vec![("after".to_string(), JsonValue::uint(last))])
            } else {
                JsonValue::Null
            },
        ),
    ])
}
