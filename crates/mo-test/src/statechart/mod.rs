mod explore;
mod inputs;
mod project;
mod render;

use mo_def::limits::{MO_LIMIT_STATECHART_DEPTH, MO_LIMIT_STATECHART_STATES};
use mo_vm::Limits;

pub use self::explore::explore_statechart;
pub use self::render::{
    render_statechart_error_json, render_statechart_json, render_statechart_test,
    render_statechart_text,
};

#[derive(Debug, Clone)]
pub struct StatechartOptions<'a> {
    pub actor: Option<&'a str>,
    pub view: Option<&'a str>,
    pub max_states: u32,
    pub max_depth: u32,
    pub limits: Limits,
}

impl Default for StatechartOptions<'_> {
    fn default() -> Self {
        Self {
            actor: None,
            view: None,
            max_states: MO_LIMIT_STATECHART_STATES as u32,
            max_depth: MO_LIMIT_STATECHART_DEPTH as u32,
            limits: Limits::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartStep {
    pub is_timer: bool,
    pub name: String,
    pub args_display: Vec<String>,
    pub args_mo: Vec<String>,
    pub param_names: Vec<String>,
    pub duration_us: i64,
    pub now_us: i64,
    pub reply_display: Option<String>,
    pub handler_failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartViolation {
    pub kind: String,
    pub promise_name: Option<String>,
    pub condition_line: u32,
    pub condition_text: Option<String>,
    pub detail: String,
    pub violated_node: String,
    pub trace: Vec<StatechartStep>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartNode {
    pub id: String,
    pub label: String,
    pub concrete_count: usize,
    pub violated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartEdge {
    pub from: String,
    pub to: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartReport {
    pub actor_name: String,
    pub module_name: String,
    pub module_file: Option<u32>,
    pub is_durable: bool,
    pub concrete_states: usize,
    pub projected_states: usize,
    pub transitions: usize,
    pub max_depth_reached: u32,
    pub truncated: bool,
    pub nodes: Vec<StatechartNode>,
    pub edges: Vec<StatechartEdge>,
    pub violation: Option<StatechartViolation>,
    pub representative_trace: Vec<StatechartStep>,
    pub mermaid: String,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::inputs::{HarvestedScalars, format_mo_duration, small_values_for_type};
    use super::project::sanitize_label;
    use super::render::module_name_for_path;

    #[test]
    fn sanitize_label_blocks_mermaid_injection_and_respects_utf8_boundaries() {
        let s = sanitize_label("rate 50%% \"quoted\" : a\\b; <script>{x}#1\nline2");
        assert!(!s.contains("%%"), "{s}");
        assert!(!s.contains('"'), "{s}");
        assert!(!s.contains('\\'), "{s}");
        assert!(!s.contains(':'), "{s}");
        assert!(!s.contains(';'), "{s}");
        assert!(!s.contains('{'), "{s}");
        assert!(!s.contains('}'), "{s}");
        assert!(!s.contains('#'), "{s}");
        assert!(!s.contains('\n'), "{s}");

        let long_utf8 = "é".repeat(60);
        let clipped = sanitize_label(&long_utf8);
        assert!(clipped.len() <= 96);
    }

    #[test]
    fn format_mo_duration_handles_i64_min_and_units() {
        assert_eq!(format_mo_duration(60_000_000), "1.minute");
        assert_eq!(format_mo_duration(120_000_000), "2.minutes");
        assert_eq!(format_mo_duration(1_000_000), "1.second");
        assert_eq!(format_mo_duration(5_000), "5.milliseconds");
        assert_eq!(
            format_mo_duration(i64::MIN),
            "((-9223372036854775807 - 1).microseconds)"
        );
    }

    #[test]
    fn module_name_for_path_sanitizes_digits_and_dots() {
        assert_eq!(
            module_name_for_path(Path::new("repro.1.mo")).as_deref(),
            Some("Repro1")
        );
        assert_eq!(
            module_name_for_path(Path::new("123-check.mo")).as_deref(),
            Some("Repro123Check")
        );
    }

    #[test]
    fn small_values_for_text_oom_returns_none_not_empty() {
        let types = mo_bytecode::types::TypeTable::finish(
            vec![mo_bytecode::TypeDef {
                kind: mo_bytecode::TypeKind::Text,
                parameters: vec![],
                result: mo_bytecode::NO_INDEX,
                function: mo_bytecode::NO_INDEX,
                capability: None,
                name_idx: None,
                name: None,
                fields: vec![],
                cases: vec![],
                is_reference: true,
                has_fields: false,
            }],
            vec![],
        )
        .unwrap();
        let heap = mo_heap::Heap::new(0);
        let scalars = HarvestedScalars {
            ints: vec![],
            texts: vec![],
            future_times: vec![],
        };
        assert!(small_values_for_type(&types, &heap, 0, &scalars, 0).is_none());
    }
}
