use std::fmt::Write as _;

#[derive(Debug, Clone)]
pub(super) struct BenchCounters {
    pub vm_instructions: u64,
    pub heap_allocs: u64,
    pub heap_peak_bytes: usize,
    pub rc_reuse_hits: u64,
    pub rc_reuse_misses: u64,
}

#[derive(Debug, Clone)]
pub(super) struct BenchStats {
    pub name: String,
    pub trials: u32,
    pub min_ns: u64,
    pub median_ns: u64,
    pub max_ns: u64,
    pub counters: BenchCounters,
    pub output_preview: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompareVerdict {
    Faster,
    Slower,
    Inconclusive,
}

impl CompareVerdict {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Faster => "faster",
            Self::Slower => "slower",
            Self::Inconclusive => "inconclusive",
        }
    }

    pub(super) const fn text_label(self) -> &'static str {
        match self {
            Self::Faster => "B is faster than A (non-overlapping ranges)",
            Self::Slower => "B is slower than A (non-overlapping ranges)",
            Self::Inconclusive => "inconclusive (overlapping ranges)",
        }
    }
}

pub(super) fn fmt_duration_ns(ns: u64) -> String {
    if ns >= 1_000_000_000 {
        format!("{:.3}s", (ns as f64) / 1e9)
    } else if ns >= 1_000_000 {
        format!("{:.3}ms", (ns as f64) / 1e6)
    } else if ns >= 1_000 {
        format!("{:.2}us", (ns as f64) / 1e3)
    } else {
        format!("{ns}ns")
    }
}

pub(super) fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_stats_json(out: &mut String, s: &BenchStats) {
    out.push_str("{\"name\":");
    push_json_str(out, &s.name);
    let _ = write!(
        out,
        ",\"trials\":{},\"min_ns\":{},\"median_ns\":{},\"max_ns\":{},\"vm_instructions\":{},\"heap_allocs\":{},\"heap_peak_bytes\":{},\"rc_reuse_hits\":{},\"rc_reuse_misses\":{},\"output\":",
        s.trials,
        s.min_ns,
        s.median_ns,
        s.max_ns,
        s.counters.vm_instructions,
        s.counters.heap_allocs,
        s.counters.heap_peak_bytes,
        s.counters.rc_reuse_hits,
        s.counters.rc_reuse_misses
    );
    push_json_str(out, &s.output_preview);
    out.push('}');
}

pub(super) fn write_bench_error_json(msg: &str) -> String {
    let mut out = String::from("{\"record\":\"error\",\"command\":\"bench\",\"message\":");
    push_json_str(&mut out, msg);
    out.push_str("}\n");
    out
}

pub(super) fn write_single_stats(out: &mut String, s: &BenchStats, json: bool, debug_build: bool) {
    if json {
        out.push_str("{\"record\":\"bench\",\"mode\":\"single\",\"debug_build\":");
        out.push_str(if debug_build { "true" } else { "false" });
        out.push_str(",\"result\":");
        push_stats_json(out, s);
        out.push_str("}\n");
    } else {
        if debug_build {
            out.push_str("[WARNING: debug build]\n");
        }
        let _ = writeln!(
            out,
            "{}: median {} [{} .. {}] ({} trials) | vm_instructions={} heap_allocs={} heap_peak_bytes={} rc_reuse_hits={} rc_reuse_misses={}",
            s.name,
            fmt_duration_ns(s.median_ns),
            fmt_duration_ns(s.min_ns),
            fmt_duration_ns(s.max_ns),
            s.trials,
            s.counters.vm_instructions,
            s.counters.heap_allocs,
            s.counters.heap_peak_bytes,
            s.counters.rc_reuse_hits,
            s.counters.rc_reuse_misses,
        );
    }
}

pub(super) fn write_ab_stats(
    out: &mut String,
    a: &BenchStats,
    b: &BenchStats,
    verdict: CompareVerdict,
    json: bool,
    debug_build: bool,
) {
    if json {
        out.push_str("{\"record\":\"bench\",\"mode\":\"compare\",\"debug_build\":");
        out.push_str(if debug_build { "true" } else { "false" });
        out.push_str(",\"verdict\":");
        push_json_str(out, verdict.as_str());
        out.push_str(",\"a\":");
        push_stats_json(out, a);
        out.push_str(",\"b\":");
        push_stats_json(out, b);
        out.push_str("}\n");
    } else {
        if debug_build {
            out.push_str("[WARNING: debug build]\n");
        }
        let _ = writeln!(
            out,
            "A ({}): median {} [{} .. {}] | vm_instructions={} heap_allocs={} heap_peak_bytes={} rc_reuse_hits={} rc_reuse_misses={}",
            a.name,
            fmt_duration_ns(a.median_ns),
            fmt_duration_ns(a.min_ns),
            fmt_duration_ns(a.max_ns),
            a.counters.vm_instructions,
            a.counters.heap_allocs,
            a.counters.heap_peak_bytes,
            a.counters.rc_reuse_hits,
            a.counters.rc_reuse_misses,
        );
        let _ = writeln!(
            out,
            "B ({}): median {} [{} .. {}] | vm_instructions={} heap_allocs={} heap_peak_bytes={} rc_reuse_hits={} rc_reuse_misses={}",
            b.name,
            fmt_duration_ns(b.median_ns),
            fmt_duration_ns(b.min_ns),
            fmt_duration_ns(b.max_ns),
            b.counters.vm_instructions,
            b.counters.heap_allocs,
            b.counters.heap_peak_bytes,
            b.counters.rc_reuse_hits,
            b.counters.rc_reuse_misses,
        );
        let _ = writeln!(out, "verdict: {}", verdict.text_label());
    }
}
