use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use mo_base::render::{DisplayMetrics, RenderWriter, TerminalEncoding};
use mo_base::{DiagBag, SourceMap, Span};
use mo_bytecode::{BytecodeFile, FunctionKind, NO_INDEX, OPCODE_MASK, OPCODE_VARIABLE_SHIFT};
use mo_check::CheckedProgram;
use mo_def::Opcode;
use mo_def::limits::MO_LIMIT_BYTECODE_TEXT_SIZE;
use mo_vm::FunctionCoverage;

#[derive(Default)]
struct FileCoverage {
    lines: BTreeMap<u32, bool>,
    branches: Vec<Branch>,
    functions: BTreeSet<u32>,
    promised: BTreeSet<u32>,
}

struct Branch {
    line: u32,
    taken: Vec<bool>,
}

#[derive(Default)]
struct Totals {
    lines: usize,
    hit_lines: usize,
    branches: usize,
    hit_branches: usize,
    functions: usize,
    promised: usize,
}

impl Totals {
    fn add(&mut self, file: &FileCoverage) {
        self.lines += file.lines.len();
        self.hit_lines += file.lines.values().filter(|&&hit| hit).count();
        self.branches += file
            .branches
            .iter()
            .map(|branch| branch.taken.len())
            .sum::<usize>();
        self.hit_branches += file
            .branches
            .iter()
            .flat_map(|branch| &branch.taken)
            .filter(|&&taken| taken)
            .count();
        self.functions += file.functions.len();
        self.promised += file.promised.len();
    }

    fn render(&self, out: &mut RenderWriter, json: bool) {
        for (name, hit, total) in [
            ("lines", self.hit_lines, self.lines),
            ("branches", self.hit_branches, self.branches),
            ("promise_functions", self.promised, self.functions),
        ] {
            let percent = if total == 0 {
                0.0
            } else {
                100.0 * hit as f64 / total as f64
            };
            if json {
                out.text(&format!(
                    ",\"{name}\":{{\"covered\":{hit},\"total\":{total},\"percent\":{percent:.2}}}"
                ));
            } else {
                out.text(&format!(" {name} {hit}/{total} ({percent:.2}%)"));
            }
        }
    }
}

fn collect(
    file: &BytecodeFile,
    sources: &SourceMap,
    program: &CheckedProgram,
    covered: &[FunctionCoverage],
) -> BTreeMap<Vec<u8>, FileCoverage> {
    let mut reports: BTreeMap<Vec<u8>, FileCoverage> = BTreeMap::new();
    let user_sources: BTreeMap<_, _> = program
        .modules
        .modules
        .iter()
        .filter(|module| !module.library && !module.is_dependency())
        .filter_map(|module| {
            sources
                .get(module.file)
                .map(|source| (source.path_bytes(), module.file))
        })
        .collect();
    let mut subjects = BTreeSet::new();
    for (id, function) in file.functions.iter().enumerate() {
        let id = id as u32;
        let trace = &covered[id as usize];
        let debug = &file.debug[id as usize];
        if function.kind == FunctionKind::Promise && trace.executed(0) && debug.subject != NO_INDEX
        {
            subjects.insert(debug.subject);
        }
        let mut pc = 0;
        while pc < function.code.len() {
            let head = function.code[pc];
            let Some(info) = Opcode::find(head & OPCODE_MASK) else {
                unreachable!("coverage runs on verified bytecode")
            };
            let var_count = (head >> OPCODE_VARIABLE_SHIFT) as usize;
            if let Some((source, start, _)) = file.find_span(id, pc as u32)
                && let Some(path) = file.files.get(source as usize)
                && let Some(&file_id) = user_sources.get(path.as_slice())
                && let Some(position) = sources.position(file_id, start)
            {
                let report = reports.entry(path.clone()).or_default();
                let ran = trace.executed(pc as u32);
                *report.lines.entry(position.line).or_default() |= ran;
                if function.kind == FunctionKind::Function {
                    report.functions.insert(id);
                }
                let arms = match info.opcode {
                    Opcode::Branch => 2,
                    Opcode::Switch => var_count,
                    _ => 0,
                };
                if arms != 0 {
                    report.branches.push(Branch {
                        line: position.line,
                        taken: (0..arms).map(|arm| trace.taken(pc as u32, arm)).collect(),
                    });
                }
            }
            pc += 1 + usize::from(info.fixed_count) + var_count;
        }
    }
    for report in reports.values_mut() {
        report.promised = report.functions.intersection(&subjects).copied().collect();
    }
    reports
}

pub(crate) fn write_report(
    file: &BytecodeFile,
    sources: &SourceMap,
    covered: &[FunctionCoverage],
    program: &CheckedProgram,
    config: &crate::TestConfig,
    output: &mut dyn Write,
    diags: &mut DiagBag,
) {
    let reports = collect(file, sources, program, covered);
    let json = config.json;
    let mut render = RenderWriter::new(
        MO_LIMIT_BYTECODE_TEXT_SIZE as usize,
        TerminalEncoding::Utf8,
        DisplayMetrics::BASIC,
    );
    let mut totals = Totals::default();
    for (name, report) in &reports {
        totals.add(report);
        let mut counts = Totals::default();
        counts.add(report);
        if json {
            render.text("{\"record\":\"coverage-file\",\"file\":");
            render.json_bytes(name);
        } else {
            render.safe_bytes(name);
        }
        counts.render(&mut render, json);
        if json {
            render.text("}");
        }
        render.text("\n");
    }
    render.text(if json {
        "{\"record\":\"coverage-total\""
    } else {
        "Coverage total"
    });
    totals.render(&mut render, json);
    if json {
        render.text("}");
    }
    render.text("\n");
    let result = render
        .finish()
        .map_err(|e| e.to_string())
        .and_then(|data| output.write_all(&data).map_err(|e| e.to_string()))
        .and_then(|()| {
            config
                .lcov
                .as_deref()
                .map_or(Ok(()), |path| write_lcov(path, &reports))
        });
    if let Err(detail) = result {
        crate::test_report_error(
            diags,
            "could not write coverage report",
            Span::NONE,
            Some(&detail),
        );
    }
}

fn write_lcov(path: &Path, files: &BTreeMap<Vec<u8>, FileCoverage>) -> Result<(), String> {
    let mut text = String::new();
    for (name, report) in files {
        let name = String::from_utf8_lossy(name);
        if name.contains(['\r', '\n']) {
            return Err("source filename contains a line break".into());
        }
        let _ = writeln!(text, "SF:{name}");
        for (&line, &hit) in &report.lines {
            let _ = writeln!(text, "DA:{line},{}", u8::from(hit));
        }
        for (site, branch) in report.branches.iter().enumerate() {
            for (arm, &taken) in branch.taken.iter().enumerate() {
                let _ = writeln!(
                    text,
                    "BRDA:{},{site},{arm},{}",
                    branch.line,
                    u8::from(taken)
                );
            }
        }
        text.push_str("end_of_record\n");
        if text.len() > MO_LIMIT_BYTECODE_TEXT_SIZE as usize {
            return Err("coverage report exceeds its output budget".into());
        }
    }
    std::fs::write(path, text).map_err(|e| e.to_string())
}
