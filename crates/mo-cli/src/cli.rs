use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::Path;

use mo_def::limits::{
    MO_CLI_ARGUMENT_BYTES, MO_CLI_ARGUMENT_SIZE, MO_CLI_ARGUMENTS, MO_DOOR_PLAN_INPUTS,
    MO_DOOR_PLAN_SEQUENCES, MO_LIMIT_BENCH_MAX_TRIALS, MO_LIMIT_BENCH_MIN_TRIALS,
    MO_LIMIT_CHAOS_RUNS, MO_LIMIT_CHECK_WALL_US, MO_LIMIT_INSTALL_NAME, MO_LIMIT_QUERY_WORK,
    MO_LIMIT_SCHEDULER_WORKERS_MAX, MO_LIMIT_STATECHART_MAX_DEPTH, MO_LIMIT_STATECHART_MAX_STATES,
    MO_LIMIT_TEST_JOBS,
};
use mo_vm::{Engine, Limits};
use thiserror::Error;

use crate::fs_util::{bytes_to_path, os_str_to_bytes, path_to_bytes};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Command {
    Check = 0,
    Run = 1,
    Test = 2,
    Format = 3,
    Fix = 4,
    Guide = 5,
    Emit = 6,
    Serve = 7,
    Fetch = 8,
    Push = 9,
    Replay = 10,
    Query = 11,
    Rehearse = 12,
    History = 13,
    Diff = 14,
    Install = 15,
    Version = 16,
    Help = 17,
    Rewind = 18,
    Mcp = 19,
    Lsp = 20,
    Deps = 21,
    Doc = 22,
    Build = 23,
    Kit = 24,
    Statechart = 25,
    Bench = 26,
}

impl Command {
    const fn bit(self) -> u32 {
        1u32 << (self as u8)
    }

    #[must_use]
    pub const fn json_name(self) -> Option<&'static str> {
        match self {
            Self::Check => Some("check"),
            Self::Build => Some("build"),
            Self::Fix => Some("fix"),
            Self::Test => Some("test"),
            Self::Replay => Some("replay"),
            Self::Rehearse => Some("rehearse"),
            Self::Rewind => Some("rewind"),
            Self::Query => Some("query"),
            Self::History => Some("history"),
            Self::Diff => Some("diff"),
            Self::Push => Some("push"),
            Self::Kit => Some("kit"),
            Self::Statechart => Some("statechart"),
            Self::Bench => Some("bench"),
            Self::Run
            | Self::Format
            | Self::Doc
            | Self::Guide
            | Self::Emit
            | Self::Serve
            | Self::Fetch
            | Self::Install
            | Self::Mcp
            | Self::Lsp
            | Self::Deps
            | Self::Version
            | Self::Help => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Run => "run",
            Self::Test => "test",
            Self::Format => "format",
            Self::Fix => "fix",
            Self::Guide => "guide",
            Self::Doc => "doc",
            Self::Emit => "emit",
            Self::Build => "build",
            Self::Serve => "serve",
            Self::Fetch => "fetch",
            Self::Push => "push",
            Self::Replay => "replay",
            Self::Query => "query",
            Self::Rehearse => "rehearse",
            Self::History => "history",
            Self::Diff => "diff",
            Self::Install => "install",
            Self::Rewind => "rewind",
            Self::Mcp => "mcp",
            Self::Lsp => "lsp",
            Self::Deps => "deps",
            Self::Kit => "kit",
            Self::Statechart => "statechart",
            Self::Bench => "bench",
            Self::Version => "--version",
            Self::Help => "--help",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmitKind {
    #[default]
    None,
    Core,
    Bytecode,
    Symbols,
}

#[derive(Debug, Clone, Default)]
pub struct ServeOpts {
    pub port: u16,
    pub has_port: bool,
    pub watch: bool,
    pub bind_host: Option<Vec<u8>>,
    pub data: Option<Vec<u8>>,
    pub ready_file: Option<Vec<u8>>,
    pub allow_host: Option<Vec<u8>>,
    pub admin_socket: Option<Vec<u8>>,
    pub push_base: Option<Vec<u8>>,
    pub actor: Option<Vec<u8>>,
    pub schedulers: Option<u32>,
    pub force_purge: bool,
}

#[derive(Debug, Clone)]
pub struct TestOpts {
    pub list: bool,
    pub coverage: bool,
    pub lcov: Option<Vec<u8>>,
    pub calls: u32,
    pub sequences: u32,
    pub seconds: u32,
    pub jobs: u32,
    pub mutants: bool,
    pub module: Option<Vec<u8>>,
    pub only: Vec<Vec<u8>>,
    pub chaos: bool,
    pub seed: Option<u64>,
    pub chaos_runs: Option<u32>,
    pub sim: bool,
    pub sim_runs: Option<u32>,
    pub sim_duplicates: bool,
    pub sim_crashes: bool,
    pub sim_code_swaps: bool,
    pub sim_rate: Option<u8>,
    pub recipe: Option<Vec<u8>>,
    pub black_box: bool,
    pub changed: bool,
}

impl Default for TestOpts {
    fn default() -> Self {
        Self {
            list: false,
            coverage: false,
            lcov: None,
            calls: 200,
            sequences: 200,
            seconds: 2,
            jobs: 0,
            mutants: false,
            module: None,
            only: Vec::new(),
            chaos: false,
            seed: None,
            chaos_runs: None,
            sim: false,
            sim_runs: None,
            sim_duplicates: false,
            sim_crashes: false,
            sim_code_swaps: false,
            sim_rate: None,
            recipe: None,
            black_box: false,
            changed: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpgradeOpts {
    pub failure: u64,
    pub fetch_failure: u64,
    pub artifact: Option<Vec<u8>>,
    pub revised: Option<Vec<u8>>,
    pub recover: bool,
    pub max_work: u64,
    pub source_bundle: bool,
    pub upgrade_from: Option<Vec<u8>>,
    pub old_bundle: Option<Vec<u8>>,
    pub migration: Option<Vec<u8>>,
    pub upgrade: bool,
    pub adopt: bool,
    pub compile_context: Option<Vec<u8>>,
    pub candidate: Option<Vec<u8>>,
    pub door_plan: bool,
    pub allow_alarms: bool,
    pub receipt: bool,
}

impl Default for UpgradeOpts {
    fn default() -> Self {
        Self {
            failure: 0,
            fetch_failure: 0,
            artifact: None,
            revised: None,
            recover: false,
            max_work: MO_LIMIT_QUERY_WORK,
            source_bundle: false,
            upgrade_from: None,
            old_bundle: None,
            migration: None,
            upgrade: false,
            adopt: false,
            compile_context: None,
            candidate: None,
            door_plan: false,
            allow_alarms: false,
            receipt: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SandboxOpts {
    pub unconfined: bool,
    pub confine_child: bool,
    pub rlimit_child: bool,
    pub sandbox_compile_out: Option<Vec<u8>>,
    pub sandbox_exec_bc: bool,
    pub sandbox: bool,
    pub read_only: bool,
    pub allow_hosts: Option<Vec<u8>>,
    pub timeout_seconds: u32,
}

#[derive(Debug, Clone, Default)]
pub struct BenchOpts {
    pub compare: Option<Vec<u8>>,
    pub trials: Option<u32>,
    pub warmup: Option<u32>,
    pub allow_debug: bool,
}

#[derive(Debug, Clone, Default)]
pub struct StatechartOpts {
    pub view: Option<Vec<u8>>,
    pub max_states: Option<u32>,
    pub max_depth: Option<u32>,
    pub to_test_path: Option<Vec<u8>>,
    pub allow_violations: bool,
}

#[derive(Debug, Clone, Default)]
pub struct KitOpts {
    pub dir: Option<Vec<u8>>,
    pub from: Option<Vec<u8>>,
    pub force: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RewindOpts {
    pub record: Option<Vec<u8>>,
    pub to_test: bool,
    pub mcp: bool,
    pub step: Option<u64>,
    pub back: Option<u64>,
    pub watch_var: Option<Vec<u8>>,
    pub inspect_expr: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct Cli {
    pub command: Command,
    pub help: bool,
    pub json: bool,
    pub dry_run: bool,
    pub reuse: bool,
    pub reference: bool,
    pub emit: EmitKind,
    pub limits: Limits,
    pub output: Option<Vec<u8>>,
    pub asset_dir: Option<Vec<u8>>,
    pub(crate) bundled_assets: Option<std::path::PathBuf>,
    pub library: Option<Vec<u8>>,
    pub root: Option<Vec<u8>>,
    pub state_dir: Option<Vec<u8>>,
    pub install_name: Option<Vec<u8>>,
    pub bin_dir: Option<Vec<u8>>,
    pub stdin_mode: bool,
    pub check_mode: bool,
    pub update: bool,
    pub emit_tests: bool,
    pub files: Vec<Vec<u8>>,
    pub function: Option<Vec<u8>>,
    pub arguments: Vec<Vec<u8>>,
    pub engine: Engine,
    pub serve: ServeOpts,
    pub test: TestOpts,
    pub upgrade: UpgradeOpts,
    pub sandbox: SandboxOpts,
    pub bench: BenchOpts,
    pub statechart: StatechartOpts,
    pub kit: KitOpts,
    pub rewind: RewindOpts,
}

impl Default for Cli {
    fn default() -> Self {
        Self {
            command: Command::Check,
            help: false,
            json: false,
            dry_run: false,
            reuse: false,
            reference: false,
            emit: EmitKind::None,
            limits: Limits::default(),
            output: None,
            asset_dir: None,
            bundled_assets: None,
            library: None,
            root: None,
            state_dir: None,
            install_name: None,
            bin_dir: None,
            stdin_mode: false,
            check_mode: false,
            update: false,
            emit_tests: false,
            files: Vec::new(),
            function: None,
            arguments: Vec::new(),
            engine: Engine::default_production(),
            serve: ServeOpts::default(),
            test: TestOpts::default(),
            upgrade: UpgradeOpts::default(),
            sandbox: SandboxOpts::default(),
            bench: BenchOpts::default(),
            statechart: StatechartOpts::default(),
            kit: KitOpts::default(),
            rewind: RewindOpts::default(),
        }
    }
}

impl Cli {
    #[must_use]
    pub fn file(&self, index: usize) -> &[u8] {
        &self.files[index]
    }

    #[must_use]
    pub fn file_path(&self, index: usize) -> Cow<'_, Path> {
        bytes_to_path(&self.files[index])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct CliParseError {
    pub message: String,
}

impl CliParseError {
    fn new(message: String) -> Self {
        Self { message }
    }
}

const ERROR_BUF_LIMIT: usize = 1023;

fn push_bounded(out: &mut String, text: &str) {
    for ch in text.chars() {
        let len = ch.len_utf8();
        if out.len() + len > ERROR_BUF_LIMIT {
            break;
        }
        out.push(ch);
    }
}

fn push_error_argument(out: &mut String, arg: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    push_bounded(out, " \"");
    let prefix_len = arg.len().min(256);
    for &c in &arg[..prefix_len] {
        if !(0x20..0x7f).contains(&c) || c == b'"' || c == b'\\' {
            let esc = [
                b'\\',
                b'x',
                HEX[(c >> 4) as usize],
                HEX[(c & 0x0f) as usize],
            ];
            if let Ok(s) = std::str::from_utf8(&esc) {
                push_bounded(out, s);
            }
        } else {
            let buf = [c];
            if let Ok(s) = std::str::from_utf8(&buf) {
                push_bounded(out, s);
            }
        }
    }
    if arg.len() > 256 {
        push_bounded(out, "...");
    }
    push_bounded(out, "\"");
}

fn refuse(message: &str, argument: Option<&[u8]>, operand: Option<&[u8]>) -> CliParseError {
    let mut out = String::new();
    push_bounded(&mut out, message);
    if let Some(arg) = argument {
        push_bounded(&mut out, ":");
        push_error_argument(&mut out, arg);
    }
    if let Some(op) = operand {
        push_error_argument(&mut out, op);
    }
    CliParseError::new(out)
}

fn refuse_maximum(prefix: &str, maximum: u64, suffix: &str, arg: &[u8]) -> CliParseError {
    let mut out = String::new();
    push_bounded(&mut out, prefix);
    push_bounded(&mut out, &maximum.to_string());
    push_bounded(&mut out, suffix);
    push_bounded(&mut out, ":");
    push_error_argument(&mut out, arg);
    CliParseError::new(out)
}

fn check_option_budget(
    arg: &[u8],
    count: &mut u32,
    total: &mut usize,
) -> Result<(), CliParseError> {
    let length = arg.len();
    if (length as u64) > MO_CLI_ARGUMENT_SIZE {
        return Err(refuse_maximum(
            "command option is too long (maximum ",
            MO_CLI_ARGUMENT_SIZE,
            " bytes)",
            arg,
        ));
    }
    if u64::from(*count) == MO_CLI_ARGUMENTS {
        return Err(refuse_maximum(
            "too many command options (maximum ",
            MO_CLI_ARGUMENTS,
            " words)",
            arg,
        ));
    }
    *count += 1;
    *total = total.saturating_add(length + 1);
    if (*total as u64) > MO_CLI_ARGUMENT_BYTES {
        return Err(refuse_maximum(
            "command options are too large (maximum ",
            MO_CLI_ARGUMENT_BYTES,
            " bytes)",
            arg,
        ));
    }
    Ok(())
}

fn parse_number(text: &[u8], bytes: bool, maximum: u64) -> Option<u64> {
    let mut value = 0u64;
    let mut i = 0usize;
    while i < text.len() && text[i].is_ascii_digit() {
        let digit = u64::from(text[i] - b'0');
        if value > (maximum - digit) / 10 {
            return None;
        }
        value = value * 10 + digit;
        i += 1;
    }
    if i == 0 || value == 0 {
        return None;
    }
    let scale = if i < text.len() {
        if !bytes {
            return None;
        }
        match &text[i..] {
            b"B" => 1u64,
            b"KiB" => 1u64 << 10,
            b"MiB" => 1u64 << 20,
            b"GiB" => 1u64 << 30,
            _ => return None,
        }
    } else {
        1u64
    };
    if value > maximum / scale {
        return None;
    }
    Some(value * scale)
}

fn parse_nonnegative(text: &[u8]) -> Option<u64> {
    if text.is_empty() || !text.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut value = 0u64;
    for &b in text {
        value = value.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(value)
}

fn parse_port(text: &[u8]) -> Option<u16> {
    if text.is_empty() {
        return None;
    }
    let mut value = 0u32;
    for &b in text {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(b - b'0');
        if value > u32::from(u16::MAX) {
            return None;
        }
    }
    Some(value as u16)
}

fn is_valid_ipv4(text: &[u8]) -> bool {
    let mut i = 0usize;
    for part in 0..4 {
        if part > 0 {
            if text.get(i) != Some(&b'.') {
                return false;
            }
            i += 1;
        }
        if !text.get(i).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        let start = i;
        let mut octet = 0u32;
        while i < text.len() && text[i].is_ascii_digit() {
            octet = octet * 10 + u32::from(text[i] - b'0');
            i += 1;
            if octet > 255 {
                return false;
            }
        }
        if i - start > 1 && text[start] == b'0' {
            return false;
        }
    }
    i == text.len()
}

fn parse_failure_id(text: &[u8]) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    let mut id = 0u64;
    let max = i64::MAX as u64;
    for &b in text {
        if !b.is_ascii_digit() {
            return None;
        }
        let digit = u64::from(b - b'0');
        if id > (max - digit) / 10 {
            return None;
        }
        id = id * 10 + digit;
    }
    if id == 0 { None } else { Some(id) }
}

#[must_use]
pub fn valid_install_name(name: &[u8]) -> bool {
    if name.is_empty() || (name.len() as u64) > MO_LIMIT_INSTALL_NAME {
        return false;
    }
    let c0 = name[0];
    let ok0 = c0.is_ascii_alphanumeric() || c0 == b'_';
    if !ok0 {
        return false;
    }
    name[1..]
        .iter()
        .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FlagId {
    Json = 0,
    List,
    Reference,
    Only,
    In,
    MaxStack,
    MaxDepth,
    MaxHeap,
    Calls,
    Seconds,
    Output,
    AssetDir,
    Port,
    Data,
    AllowHost,
    Emit,
    Reuse,
    Coverage,
    Lcov,
    Failure,
    Export,
    Fix,
    Recover,
    MaxWork,
    Bundle,
    UpgradeFrom,
    OldBundle,
    Migrate,
    Upgrade,
    Adopt,
    Unconfined,
    Context,
    Artifact,
    Candidate,
    AdminSocket,
    Base,
    Mutants,
    Lib,
    Root,
    StateDir,
    Name,
    BinDir,
    Stdin,
    Check,
    Update,
    Bind,
    Watch,
    ReadyFile,
    Tests,
    ConfineChild,
    RlimitChild,
    SandboxCompileOut,
    SandboxExecBc,
    Jobs,
    Sandbox,
    ReadOnly,
    AllowHosts,
    Timeout,
    Record,
    ToTest,
    Mcp,
    Step,
    Back,
    WatchVar,
    Inspect,
    Chaos,
    Seed,
    ChaosRuns,
    Sim,
    SimRuns,
    SimDuplicates,
    SimCrashes,
    SimCodeSwaps,
    SimRate,
    ForcePurge,
    Actor,
    DryRun,
    KitDir,
    KitFrom,
    Force,
    Recipe,
    View,
    MaxStates,
    StatechartMaxDepth,
    StatechartToTest,
    AllowViolations,
    AllowAlarms,
    Receipt,
    Compare,
    Trials,
    Warmup,
    AllowDebug,
    BlackBox,
    Changed,
    Schedulers,
    Engine,
}

impl FlagId {
    const fn bit(self) -> u128 {
        1u128 << (self as u8)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlagValue {
    None,
    Text,
    Bytes,
    Count,
    Port,
    Id,
}

struct FlagSpec {
    id: FlagId,
    name: &'static [u8],
    prefix: bool,
    repeated: bool,
    value: FlagValue,
    maximum: u64,
    commands: u32,
    placeholder: &'static str,
    help: &'static str,
}

const fn cmd_mask(cmds: &[Command]) -> u32 {
    let mut mask = 0u32;
    let mut i = 0;
    while i < cmds.len() {
        mask |= cmds[i].bit();
        i += 1;
    }
    mask
}

const FLAGS_TABLE: &[FlagSpec] = &[
    FlagSpec {
        id: FlagId::Json,
        name: b"--json",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[
            Command::Check,
            Command::Build,
            Command::Doc,
            Command::Fix,
            Command::Run,
            Command::Test,
            Command::Replay,
            Command::Query,
            Command::History,
            Command::Rehearse,
            Command::Push,
            Command::Diff,
            Command::Rewind,
            Command::Kit,
            Command::Statechart,
            Command::Bench,
        ]),
        placeholder: "",
        help: "emit newline-delimited JSON output",
    },
    FlagSpec {
        id: FlagId::DryRun,
        name: b"--dry-run",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Fix, Command::Kit]),
        placeholder: "",
        help: "preview changes without writing files",
    },
    FlagSpec {
        id: FlagId::List,
        name: b"--list",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test, Command::Doc]),
        placeholder: "",
        help: "list selected tests, promises, and examples without running them",
    },
    FlagSpec {
        id: FlagId::Reference,
        name: b"--reference",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Guide]),
        placeholder: "",
        help: "print the Mo Language Reference instead of the agent guide",
    },
    FlagSpec {
        id: FlagId::Only,
        name: b"--only",
        prefix: false,
        repeated: true,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "NAME",
        help: "run only checks matching NAME (repeatable)",
    },
    FlagSpec {
        id: FlagId::In,
        name: b"--in",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "MODULE",
        help: "run only checks declared in MODULE",
    },
    FlagSpec {
        id: FlagId::MaxStack,
        name: b"--max-stack",
        prefix: false,
        repeated: false,
        value: FlagValue::Bytes,
        maximum: usize::MAX as u64,
        commands: cmd_mask(&[Command::Run, Command::Test, Command::Query]),
        placeholder: "BYTES",
        help: "VM stack limit (e.g. 8MiB)",
    },
    FlagSpec {
        id: FlagId::MaxDepth,
        name: b"--max-depth",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: u32::MAX as u64,
        commands: cmd_mask(&[Command::Run, Command::Test, Command::Query]),
        placeholder: "N",
        help: "VM call depth limit",
    },
    FlagSpec {
        id: FlagId::MaxHeap,
        name: b"--max-heap",
        prefix: false,
        repeated: false,
        value: FlagValue::Bytes,
        maximum: usize::MAX as u64,
        commands: cmd_mask(&[Command::Run, Command::Test, Command::Query, Command::Serve]),
        placeholder: "BYTES",
        help: "VM heap limit (e.g. 1GiB)",
    },
    FlagSpec {
        id: FlagId::Calls,
        name: b"--calls",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: u32::MAX as u64,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "N",
        help: "maximum inputs/sequences per promise or recovery check",
    },
    FlagSpec {
        id: FlagId::Seconds,
        name: b"--seconds",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: u32::MAX as u64,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "N",
        help: "time budget per promise in seconds",
    },
    FlagSpec {
        id: FlagId::Chaos,
        name: b"--chaos",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "inject deterministic chaos faults into fake capabilities",
    },
    FlagSpec {
        id: FlagId::Seed,
        name: b"--seed",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "N",
        help: "base seed for --sim or --chaos (default 1)",
    },
    FlagSpec {
        id: FlagId::ChaosRuns,
        name: b"--chaos-runs",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: MO_LIMIT_CHAOS_RUNS,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "N",
        help: "chaos runs per check (default 16)",
    },
    FlagSpec {
        id: FlagId::Sim,
        name: b"--sim",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "run tests under the deterministic VOPR process simulator",
    },
    FlagSpec {
        id: FlagId::SimRuns,
        name: b"--sim-runs",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: MO_LIMIT_CHAOS_RUNS,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "N",
        help: "simulated VOPR runs per check (default 16)",
    },
    FlagSpec {
        id: FlagId::SimDuplicates,
        name: b"--sim-duplicates",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "inject duplicate message deliveries under --sim (implies --sim)",
    },
    FlagSpec {
        id: FlagId::SimCrashes,
        name: b"--sim-crashes",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "inject supervised worker crashes under --sim (implies --sim)",
    },
    FlagSpec {
        id: FlagId::SimCodeSwaps,
        name: b"--sim-code-swaps",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "inject CodeSwap signals into simulated processes under --sim (implies --sim)",
    },
    FlagSpec {
        id: FlagId::SimRate,
        name: b"--sim-rate",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: 100,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "PCT",
        help: "fault injection percentage (1..100) for --sim / --chaos",
    },
    FlagSpec {
        id: FlagId::ForcePurge,
        name: b"--force-purge",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Push]),
        placeholder: "",
        help: "terminate stubborn old-generation processes with CodePurged after the drain timeout",
    },
    FlagSpec {
        id: FlagId::AssetDir,
        name: b"--asset-dir",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Build]),
        placeholder: "DIR",
        help: "embed assets for ReadFiles",
    },
    FlagSpec {
        id: FlagId::Output,
        name: b"-o",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Emit, Command::Build, Command::Replay]),
        placeholder: "FILE",
        help: "output file path",
    },
    FlagSpec {
        id: FlagId::Record,
        name: b"--record",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Run, Command::Test]),
        placeholder: "PATH",
        help: "record a .motrace flight trace (file for run, directory for test)",
    },
    FlagSpec {
        id: FlagId::ToTest,
        name: b"--to-test",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Replay]),
        placeholder: "",
        help: "emit a zero-I/O regression test for the trace",
    },
    FlagSpec {
        id: FlagId::Mcp,
        name: b"--mcp",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Rewind]),
        placeholder: "",
        help: "speak JSON-RPC 2.0 MCP over stdin/stdout",
    },
    FlagSpec {
        id: FlagId::Step,
        name: b"--step",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Rewind]),
        placeholder: "N",
        help: "move to exact VM instruction step N",
    },
    FlagSpec {
        id: FlagId::Back,
        name: b"--back",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Rewind]),
        placeholder: "N",
        help: "move back N VM instruction steps",
    },
    FlagSpec {
        id: FlagId::WatchVar,
        name: b"--watch-var",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Rewind]),
        placeholder: "VAR",
        help: "find the exact step where local VAR last changed",
    },
    FlagSpec {
        id: FlagId::Inspect,
        name: b"--inspect",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Rewind]),
        placeholder: "PATH",
        help: "inspect a local or nested path (var.field.0)",
    },
    FlagSpec {
        id: FlagId::Port,
        name: b"--port",
        prefix: false,
        repeated: false,
        value: FlagValue::Port,
        maximum: 0,
        commands: cmd_mask(&[Command::Serve]),
        placeholder: "N",
        help: "TCP port to listen on (0..65535)",
    },
    FlagSpec {
        id: FlagId::Data,
        name: b"--data",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[
            Command::Serve,
            Command::Replay,
            Command::Query,
            Command::Diff,
        ]),
        placeholder: "DIR",
        help: "data/root directory for server files, state, and SQLite",
    },
    FlagSpec {
        id: FlagId::AllowHost,
        name: b"--allow-host",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Serve]),
        placeholder: "HOST",
        help: "additional allowed HTTP Host header for service requests",
    },
    FlagSpec {
        id: FlagId::Coverage,
        name: b"--coverage",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "report line, branch, and promise coverage",
    },
    FlagSpec {
        id: FlagId::Lcov,
        name: b"--lcov",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "FILE",
        help: "write coverage in LCOV format",
    },
    FlagSpec {
        id: FlagId::Reuse,
        name: b"--reuse",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Check]),
        placeholder: "",
        help: "report constructor reuse and parameter ownership",
    },
    FlagSpec {
        id: FlagId::Emit,
        name: b"--emit=",
        prefix: true,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Check]),
        placeholder: "core|bytecode|symbols",
        help: "print lowered Mo Core, disassembled bytecode, or symbol index JSON",
    },
    FlagSpec {
        id: FlagId::Failure,
        name: b"--failure",
        prefix: false,
        repeated: false,
        value: FlagValue::Id,
        maximum: 0,
        commands: cmd_mask(&[Command::Replay, Command::Query]),
        placeholder: "ID",
        help: "recorded failure record ID",
    },
    FlagSpec {
        id: FlagId::Export,
        name: b"--export",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Replay, Command::Query]),
        placeholder: "FILE",
        help: "MOEX state/failure export artifact path",
    },
    FlagSpec {
        id: FlagId::Fix,
        name: b"--fix",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Replay, Command::Rewind]),
        placeholder: "FILE",
        help: "revised source file to replay against",
    },
    FlagSpec {
        id: FlagId::Recover,
        name: b"--recover",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Replay, Command::Query, Command::History]),
        placeholder: "",
        help: "reconstruct state from recovery log instead of snapshot",
    },
    FlagSpec {
        id: FlagId::MaxWork,
        name: b"--max-work",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: u64::MAX,
        commands: cmd_mask(&[Command::Run, Command::Query]),
        placeholder: "N",
        help: "maximum query VM work steps",
    },
    FlagSpec {
        id: FlagId::Bundle,
        name: b"--bundle",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Emit, Command::Test]),
        placeholder: "",
        help: "treat FILE as a service source bundle",
    },
    FlagSpec {
        id: FlagId::ConfineChild,
        name: b"--confine-child",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Run, Command::Emit, Command::Test]),
        placeholder: "",
        help: "confine internal compile child process",
    },
    FlagSpec {
        id: FlagId::RlimitChild,
        name: b"--rlimit-child",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Run, Command::Emit, Command::Test]),
        placeholder: "",
        help: "apply resource limits to internal compile child process",
    },
    FlagSpec {
        id: FlagId::SandboxCompileOut,
        name: b"--sandbox-compile-out",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Run]),
        placeholder: "PATH",
        help: "write compiled sandbox bytecode for internal compile child",
    },
    FlagSpec {
        id: FlagId::SandboxExecBc,
        name: b"--sandbox-exec-bc",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Run]),
        placeholder: "",
        help: "execute verified sandbox bytecode in internal run child",
    },
    FlagSpec {
        id: FlagId::UpgradeFrom,
        name: b"--upgrade-from",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Check, Command::Test]),
        placeholder: "FILE",
        help: "check or test upgrade compatibility from an existing source file or data folder",
    },
    FlagSpec {
        id: FlagId::OldBundle,
        name: b"--old-bundle",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Emit, Command::Test, Command::Rehearse]),
        placeholder: "FILE",
        help: "previous service source bundle",
    },
    FlagSpec {
        id: FlagId::Migrate,
        name: b"--migrate",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[
            Command::Check,
            Command::Test,
            Command::Serve,
            Command::Emit,
            Command::Rehearse,
            Command::Push,
            Command::Diff,
        ]),
        placeholder: "MOD.FN",
        help: "migration function for state upgrade",
    },
    FlagSpec {
        id: FlagId::Upgrade,
        name: b"--upgrade",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Serve]),
        placeholder: "",
        help: "upgrade saved service state on startup",
    },
    FlagSpec {
        id: FlagId::Adopt,
        name: b"--adopt",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Serve]),
        placeholder: "",
        help: "adopt existing service data directory",
    },
    FlagSpec {
        id: FlagId::Unconfined,
        name: b"--unconfined",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Run, Command::Serve]),
        placeholder: "",
        help: "disable child confinement where unavailable",
    },
    FlagSpec {
        id: FlagId::Context,
        name: b"--context",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Emit, Command::Test, Command::Rehearse]),
        placeholder: "FILE",
        help: "recorded compile context file",
    },
    FlagSpec {
        id: FlagId::Artifact,
        name: b"--artifact",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Rehearse]),
        placeholder: "FILE",
        help: "MOEX state export artifact file",
    },
    FlagSpec {
        id: FlagId::Candidate,
        name: b"--candidate",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Rehearse]),
        placeholder: "FILE",
        help: "candidate source file to rehearse",
    },
    FlagSpec {
        id: FlagId::AdminSocket,
        name: b"--admin-socket",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Serve, Command::Push, Command::Query]),
        placeholder: "PATH",
        help: "Unix domain socket path for operator/admin tools",
    },
    FlagSpec {
        id: FlagId::Base,
        name: b"--base",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Push, Command::Test]),
        placeholder: "DIGEST",
        help: "expected active program source digest",
    },
    FlagSpec {
        id: FlagId::Mutants,
        name: b"--mutants",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "run mutation checks after all tests pass",
    },
    FlagSpec {
        id: FlagId::Jobs,
        name: b"--jobs",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: MO_LIMIT_TEST_JOBS,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "N",
        help: "worker thread count for checks and --mutants (default: available cores)",
    },
    FlagSpec {
        id: FlagId::Engine,
        name: b"--engine",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Run, Command::Serve, Command::Build, Command::Bench]),
        placeholder: "vm|jit",
        help: "bytecode execution engine",
    },
    FlagSpec {
        id: FlagId::Schedulers,
        name: b"--schedulers",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: MO_LIMIT_SCHEDULER_WORKERS_MAX,
        commands: cmd_mask(&[Command::Run, Command::Serve]),
        placeholder: "N",
        help: "number of OS scheduler worker threads (default: available cores)",
    },
    FlagSpec {
        id: FlagId::Lib,
        name: b"--lib",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[
            Command::Check,
            Command::Run,
            Command::Test,
            Command::Fix,
            Command::Emit,
            Command::Serve,
            Command::Replay,
            Command::Query,
            Command::Push,
            Command::Diff,
            Command::Install,
            Command::Rewind,
            Command::Mcp,
            Command::Lsp,
            Command::Statechart,
            Command::Bench,
        ]),
        placeholder: "DIR",
        help: "override embedded standard library with DIR",
    },
    FlagSpec {
        id: FlagId::Root,
        name: b"--root",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Run, Command::Build, Command::Install]),
        placeholder: "DIR",
        help: "starting folder for Files, ReadFiles, and Command",
    },
    FlagSpec {
        id: FlagId::StateDir,
        name: b"--state-dir",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Run, Command::Build, Command::Install]),
        placeholder: "DIR",
        help: "separate folder for Sqlite databases",
    },
    FlagSpec {
        id: FlagId::Name,
        name: b"--name",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Install]),
        placeholder: "NAME",
        help: "installed launcher executable name",
    },
    FlagSpec {
        id: FlagId::BinDir,
        name: b"--bin-dir",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Install]),
        placeholder: "DIR",
        help: "destination directory for installed launcher",
    },
    FlagSpec {
        id: FlagId::Stdin,
        name: b"--stdin",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Format]),
        placeholder: "",
        help: "read Mo source from stdin and write formatted source to stdout",
    },
    FlagSpec {
        id: FlagId::Check,
        name: b"--check",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Format]),
        placeholder: "",
        help: "check formatting without writing files (exit 1 if any file would change)",
    },
    FlagSpec {
        id: FlagId::Update,
        name: b"--update",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Deps]),
        placeholder: "",
        help: "fetch every git dependency again and write mo.lock anew",
    },
    FlagSpec {
        id: FlagId::Bind,
        name: b"--bind",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Serve]),
        placeholder: "HOST",
        help: "IPv4 bind address (default 127.0.0.1)",
    },
    FlagSpec {
        id: FlagId::Watch,
        name: b"--watch",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Run]),
        placeholder: "",
        help: "restart automatically when modified .mo files change",
    },
    FlagSpec {
        id: FlagId::ReadyFile,
        name: b"--ready-file",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Serve]),
        placeholder: "PATH",
        help: "write server readiness JSON atomically once listening",
    },
    FlagSpec {
        id: FlagId::Tests,
        name: b"--tests",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Emit]),
        placeholder: "",
        help: "emit bytecode including test functions",
    },
    FlagSpec {
        id: FlagId::Sandbox,
        name: b"--sandbox",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Run]),
        placeholder: "",
        help: "run under fail-closed capability and OS sandbox bounds",
    },
    FlagSpec {
        id: FlagId::ReadOnly,
        name: b"--read-only",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Run]),
        placeholder: "",
        help: "deny writable Files, Sqlite, and Command capabilities in run --sandbox",
    },
    FlagSpec {
        id: FlagId::AllowHosts,
        name: b"--allow-hosts",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Run]),
        placeholder: "HOSTS",
        help: "comma-separated host[:port] allowlist enabling Network in run --sandbox",
    },
    FlagSpec {
        id: FlagId::Timeout,
        name: b"--timeout",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: 3600,
        commands: cmd_mask(&[Command::Run]),
        placeholder: "SECONDS",
        help: "wall-clock timeout in seconds for run --sandbox (1..3600)",
    },
    FlagSpec {
        id: FlagId::KitDir,
        name: b"--dir",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Kit]),
        placeholder: "DIR",
        help: "destination folder for copied kit files (default '.')",
    },
    FlagSpec {
        id: FlagId::KitFrom,
        name: b"--from",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Kit]),
        placeholder: "DIR",
        help: "local folder containing kit.toml and .mo files",
    },
    FlagSpec {
        id: FlagId::Force,
        name: b"--force",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Kit]),
        placeholder: "",
        help: "overwrite existing destination files when adding a kit",
    },
    FlagSpec {
        id: FlagId::Recipe,
        name: b"--recipe",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Check]),
        placeholder: "PATH",
        help: "verify an implementation against a Spec Recipe directory or recipe.toml",
    },
    FlagSpec {
        id: FlagId::Actor,
        name: b"--actor",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[
            Command::Check,
            Command::Emit,
            Command::Test,
            Command::Serve,
            Command::Push,
            Command::Replay,
            Command::Query,
            Command::Rehearse,
            Command::History,
            Command::Statechart,
        ]),
        placeholder: "NAME",
        help: "select a durable actor by name when multiple exist",
    },
    FlagSpec {
        id: FlagId::View,
        name: b"--view",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Statechart]),
        placeholder: "MOD.FN",
        help: "pure fn(State) : Text function for custom statechart node labels",
    },
    FlagSpec {
        id: FlagId::MaxStates,
        name: b"--max-states",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: MO_LIMIT_STATECHART_MAX_STATES,
        commands: cmd_mask(&[Command::Statechart]),
        placeholder: "N",
        help: "maximum concrete states to explore (default 512)",
    },
    FlagSpec {
        id: FlagId::StatechartMaxDepth,
        name: b"--max-depth",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: MO_LIMIT_STATECHART_MAX_DEPTH,
        commands: cmd_mask(&[Command::Statechart]),
        placeholder: "N",
        help: "maximum BFS exploration depth (default 8, max 32)",
    },
    FlagSpec {
        id: FlagId::StatechartToTest,
        name: b"--to-test",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Statechart]),
        placeholder: "PATH",
        help: "write a runnable Mo test replaying the shortest counterexample",
    },
    FlagSpec {
        id: FlagId::AllowViolations,
        name: b"--allow-violations",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Statechart]),
        placeholder: "",
        help: "exit 0 even when statechart exploration finds a promise violation",
    },
    FlagSpec {
        id: FlagId::AllowAlarms,
        name: b"--allow-alarms",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Diff]),
        placeholder: "",
        help: "exit 0 even when Trust Receipt alarms fire on mo diff",
    },
    FlagSpec {
        id: FlagId::Receipt,
        name: b"--receipt",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "emit a deterministic machine-generated verification receipt",
    },
    FlagSpec {
        id: FlagId::Compare,
        name: b"--compare",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Bench]),
        placeholder: "FN_A:FN_B",
        help: "compare two benchmark functions in alternating A/B trials",
    },
    FlagSpec {
        id: FlagId::Trials,
        name: b"--trials",
        prefix: false,
        repeated: false,
        value: FlagValue::Count,
        maximum: MO_LIMIT_BENCH_MAX_TRIALS,
        commands: cmd_mask(&[Command::Bench]),
        placeholder: "N",
        help: "measured trials per benchmark (5..200, default 11)",
    },
    FlagSpec {
        id: FlagId::Warmup,
        name: b"--warmup",
        prefix: false,
        repeated: false,
        value: FlagValue::Text,
        maximum: 0,
        commands: cmd_mask(&[Command::Bench]),
        placeholder: "N",
        help: "unmeasured warmup rounds before timing (default 2)",
    },
    FlagSpec {
        id: FlagId::AllowDebug,
        name: b"--allow-debug",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Bench]),
        placeholder: "",
        help: "allow running mo bench on a debug build (for self-tests only)",
    },
    FlagSpec {
        id: FlagId::BlackBox,
        name: b"--black-box",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "run only external *_test.mo black-box boundary tests",
    },
    FlagSpec {
        id: FlagId::Changed,
        name: b"--changed",
        prefix: false,
        repeated: false,
        value: FlagValue::None,
        maximum: 0,
        commands: cmd_mask(&[Command::Test]),
        placeholder: "",
        help: "scope --mutants to functions modified in git diff (default HEAD)",
    },
];

fn set_flag(
    out: &mut Cli,
    id: FlagId,
    arg: &[u8],
    operand: Option<&[u8]>,
    n: u64,
) -> Result<(), CliParseError> {
    let op_bytes = || operand.map(<[u8]>::to_vec);
    let op_slice = operand.unwrap_or(&[]);
    match id {
        FlagId::Artifact => out.upgrade.artifact = op_bytes(),
        FlagId::Candidate => out.upgrade.candidate = op_bytes(),
        FlagId::AdminSocket => out.serve.admin_socket = op_bytes(),
        FlagId::Base => out.serve.push_base = op_bytes(),
        FlagId::Mutants => out.test.mutants = true,
        FlagId::Lib => out.library = op_bytes(),
        FlagId::Root => out.root = op_bytes(),
        FlagId::StateDir => out.state_dir = op_bytes(),
        FlagId::Name => {
            if !valid_install_name(op_slice) {
                return Err(refuse(
                    "invalid tool name (expected ASCII letters, digits, '.', '_' or '-', \
                     starting with a letter, digit or '_')",
                    Some(arg),
                    operand,
                ));
            }
            out.install_name = op_bytes();
        }
        FlagId::BinDir => out.bin_dir = op_bytes(),
        FlagId::Stdin => out.stdin_mode = true,
        FlagId::Check => out.check_mode = true,
        FlagId::Update => out.update = true,
        FlagId::Bind => {
            if !is_valid_ipv4(op_slice) {
                return Err(refuse(
                    "invalid bind address (expected an IPv4 address such as 127.0.0.1 or 0.0.0.0)",
                    Some(arg),
                    operand,
                ));
            }
            out.serve.bind_host = op_bytes();
        }
        FlagId::Watch => out.serve.watch = true,
        FlagId::ReadyFile => out.serve.ready_file = op_bytes(),
        FlagId::Tests => out.emit_tests = true,
        FlagId::Context => out.upgrade.compile_context = op_bytes(),
        FlagId::Bundle => out.upgrade.source_bundle = true,
        FlagId::UpgradeFrom => out.upgrade.upgrade_from = op_bytes(),
        FlagId::OldBundle => out.upgrade.old_bundle = op_bytes(),
        FlagId::Migrate => out.upgrade.migration = op_bytes(),
        FlagId::Upgrade => out.upgrade.upgrade = true,
        FlagId::Adopt => out.upgrade.adopt = true,
        FlagId::Unconfined => out.sandbox.unconfined = true,
        FlagId::ConfineChild => out.sandbox.confine_child = true,
        FlagId::RlimitChild => out.sandbox.rlimit_child = true,
        FlagId::SandboxCompileOut => out.sandbox.sandbox_compile_out = op_bytes(),
        FlagId::SandboxExecBc => out.sandbox.sandbox_exec_bc = true,
        FlagId::Json => out.json = true,
        FlagId::List => out.test.list = true,
        FlagId::DryRun => out.dry_run = true,
        FlagId::Reference => out.reference = true,
        FlagId::Reuse => out.reuse = true,
        FlagId::Coverage => out.test.coverage = true,
        FlagId::Lcov => out.test.lcov = op_bytes(),
        FlagId::Only => {
            if let Some(op) = op_bytes() {
                out.test.only.push(op);
            }
        }
        FlagId::In => out.test.module = op_bytes(),
        FlagId::MaxStack => out.limits.stack_size = n as usize,
        FlagId::MaxDepth => out.limits.call_depth = n as u32,
        FlagId::MaxHeap => out.limits.heap_size = n as usize,
        FlagId::Calls => out.test.calls = n as u32,
        FlagId::Seconds => out.test.seconds = n as u32,
        FlagId::Chaos => out.test.chaos = true,
        FlagId::Seed => {
            let Some(seed) = parse_nonnegative(op_slice) else {
                return Err(refuse(
                    "seed must be a non-negative decimal integer",
                    Some(arg),
                    operand,
                ));
            };
            out.test.seed = Some(seed);
        }
        FlagId::ChaosRuns => out.test.chaos_runs = Some(n as u32),
        FlagId::Sim => out.test.sim = true,
        FlagId::SimRuns => out.test.sim_runs = Some(n as u32),
        FlagId::SimDuplicates => out.test.sim_duplicates = true,
        FlagId::SimCrashes => out.test.sim_crashes = true,
        FlagId::SimCodeSwaps => out.test.sim_code_swaps = true,
        FlagId::SimRate => out.test.sim_rate = Some(n as u8),
        FlagId::ForcePurge => out.serve.force_purge = true,
        FlagId::Jobs => out.test.jobs = n as u32,
        FlagId::Engine => {
            let raw = std::str::from_utf8(op_slice).unwrap_or_default();
            out.engine = raw.parse().map_err(|error: mo_vm::EngineError| {
                refuse(&error.to_string(), Some(arg), operand)
            })?;
        }
        FlagId::Schedulers => out.serve.schedulers = Some(n as u32),
        FlagId::Record => out.rewind.record = op_bytes(),
        FlagId::ToTest => out.rewind.to_test = true,
        FlagId::Mcp => out.rewind.mcp = true,
        FlagId::Step => {
            let Some(step) = parse_nonnegative(op_slice) else {
                return Err(refuse(
                    "step must be a non-negative decimal integer",
                    Some(arg),
                    operand,
                ));
            };
            out.rewind.step = Some(step);
        }
        FlagId::Back => {
            let Some(back) = parse_nonnegative(op_slice) else {
                return Err(refuse(
                    "back must be a non-negative decimal integer",
                    Some(arg),
                    operand,
                ));
            };
            out.rewind.back = Some(back);
        }
        FlagId::WatchVar => out.rewind.watch_var = op_bytes(),
        FlagId::Inspect => out.rewind.inspect_expr = op_bytes(),
        FlagId::Output => out.output = op_bytes(),
        FlagId::AssetDir => out.asset_dir = op_bytes(),
        FlagId::Port => {
            let Some(port) = parse_port(op_slice) else {
                return Err(refuse(
                    "invalid port (expected a decimal integer from 0 to 65535)",
                    Some(arg),
                    operand,
                ));
            };
            out.serve.port = port;
            out.serve.has_port = true;
        }
        FlagId::Data => out.serve.data = op_bytes(),
        FlagId::AllowHost => out.serve.allow_host = op_bytes(),
        FlagId::Emit => match &arg[7..] {
            b"core" => out.emit = EmitKind::Core,
            b"bytecode" => out.emit = EmitKind::Bytecode,
            b"symbols" => out.emit = EmitKind::Symbols,
            _ => {
                return Err(refuse(
                    "--emit must be core, bytecode or symbols",
                    Some(arg),
                    None,
                ));
            }
        },
        FlagId::Failure => {
            let Some(fid) = parse_failure_id(op_slice) else {
                return Err(refuse("failure id must be positive", Some(arg), operand));
            };
            out.upgrade.failure = fid;
        }
        FlagId::Export => out.upgrade.artifact = op_bytes(),
        FlagId::Fix => out.upgrade.revised = op_bytes(),
        FlagId::Recover => out.upgrade.recover = true,
        FlagId::MaxWork => out.upgrade.max_work = n,
        FlagId::Sandbox => out.sandbox.sandbox = true,
        FlagId::ReadOnly => out.sandbox.read_only = true,
        FlagId::AllowHosts => out.sandbox.allow_hosts = op_bytes(),
        FlagId::Timeout => out.sandbox.timeout_seconds = n as u32,
        FlagId::Actor => out.serve.actor = op_bytes(),
        FlagId::KitDir => out.kit.dir = op_bytes(),
        FlagId::KitFrom => out.kit.from = op_bytes(),
        FlagId::Force => out.kit.force = true,
        FlagId::Recipe => out.test.recipe = op_bytes(),
        FlagId::View => out.statechart.view = op_bytes(),
        FlagId::MaxStates => out.statechart.max_states = Some(n as u32),
        FlagId::StatechartMaxDepth => out.statechart.max_depth = Some(n as u32),
        FlagId::StatechartToTest => out.statechart.to_test_path = op_bytes(),
        FlagId::AllowViolations => out.statechart.allow_violations = true,
        FlagId::AllowAlarms => out.upgrade.allow_alarms = true,
        FlagId::Receipt => out.upgrade.receipt = true,
        FlagId::Compare => out.bench.compare = op_bytes(),
        FlagId::Trials => {
            if n < MO_LIMIT_BENCH_MIN_TRIALS {
                return Err(refuse("--trials must be at least 5", Some(arg), operand));
            }
            out.bench.trials = Some(n as u32);
        }
        FlagId::Warmup => {
            let Some(w) = parse_nonnegative(op_slice) else {
                return Err(refuse(
                    "--warmup must be a non-negative decimal integer",
                    Some(arg),
                    operand,
                ));
            };
            if w > MO_LIMIT_BENCH_MAX_TRIALS {
                return Err(refuse_maximum(
                    "--warmup exceeds maximum ",
                    MO_LIMIT_BENCH_MAX_TRIALS,
                    "",
                    op_slice,
                ));
            }
            out.bench.warmup = Some(w as u32);
        }
        FlagId::AllowDebug => out.bench.allow_debug = true,
        FlagId::BlackBox => out.test.black_box = true,
        FlagId::Changed => out.test.changed = true,
    }
    Ok(())
}

pub fn parse_cli_os<I, S>(args: I) -> Result<Cli, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let raw: Vec<Vec<u8>> = args
        .into_iter()
        .map(|s| os_str_to_bytes(s.as_ref()))
        .collect();
    parse_cli(&raw)
}

pub fn parse_cli(argv: &[Vec<u8>]) -> Result<Cli, CliParseError> {
    let mut out = Cli::default();
    if argv.len() < 2 {
        return Err(refuse(
            "expected a command: check, run, test, format, fix, guide, doc, emit, build, serve, \
             fetch, push, replay, rewind, query, rehearse, history, diff, install, mcp, lsp, deps, kit, statechart or bench",
            None,
            None,
        ));
    }
    let command = argv[1].as_slice();
    let mut count = 0u32;
    let mut total = 0usize;
    check_option_budget(command, &mut count, &mut total)?;
    count = 0;
    total = 0;

    if command == b"--version" || command == b"-V" {
        out.command = Command::Version;
        if argv.len() != 2 {
            return Err(refuse(
                "--version takes no other arguments",
                Some(&argv[2]),
                None,
            ));
        }
        return Ok(out);
    }

    if command == b"--help" || command == b"-h" {
        out.command = Command::Help;
        out.help = true;
        return Ok(out);
    }

    if command == b"fetch" {
        out.command = Command::Fetch;
        let mut seen_socket = false;
        let mut seen_export = false;
        let mut seen_out = false;
        let mut seen_actor = false;
        let fetch_usage =
            "usage: mo fetch --admin-socket PATH --export state|failure ID --out FILE";
        let mut i = 2usize;
        while i < argv.len() {
            let arg = argv[i].as_slice();
            check_option_budget(arg, &mut count, &mut total)?;
            if arg == b"--help" || arg == b"-h" {
                out.help = true;
                return Ok(out);
            }
            if arg == b"--admin-socket" && !seen_socket && i + 1 < argv.len() {
                seen_socket = true;
                i += 1;
                let val = argv[i].as_slice();
                check_option_budget(val, &mut count, &mut total)?;
                if val.is_empty() || val[0] == b'-' {
                    return Err(refuse(fetch_usage, None, None));
                }
                out.serve.admin_socket = Some(val.to_vec());
            } else if arg == b"--actor" && !seen_actor && i + 1 < argv.len() {
                seen_actor = true;
                i += 1;
                let val = argv[i].as_slice();
                check_option_budget(val, &mut count, &mut total)?;
                if val.is_empty() || val[0] == b'-' {
                    return Err(refuse(fetch_usage, None, None));
                }
                out.serve.actor = Some(val.to_vec());
            } else if arg == b"--out" && !seen_out && i + 1 < argv.len() {
                seen_out = true;
                i += 1;
                let val = argv[i].as_slice();
                check_option_budget(val, &mut count, &mut total)?;
                if val.is_empty() || val[0] == b'-' {
                    return Err(refuse(fetch_usage, None, None));
                }
                out.output = Some(val.to_vec());
            } else if arg == b"--export" && !seen_export && i + 1 < argv.len() {
                seen_export = true;
                i += 1;
                let kind = argv[i].as_slice();
                check_option_budget(kind, &mut count, &mut total)?;
                if kind == b"state" {
                    out.upgrade.fetch_failure = 0;
                } else if kind == b"failure" && i + 1 < argv.len() {
                    i += 1;
                    let id = argv[i].as_slice();
                    check_option_budget(id, &mut count, &mut total)?;
                    let Some(fid) = parse_failure_id(id) else {
                        return Err(refuse("failure id must be positive", None, None));
                    };
                    out.upgrade.fetch_failure = fid;
                } else {
                    return Err(refuse(fetch_usage, None, None));
                }
            } else {
                return Err(refuse(fetch_usage, None, None));
            }
            i += 1;
        }
        if !seen_socket || !seen_export || !seen_out {
            return Err(refuse(fetch_usage, None, None));
        }
        return Ok(out);
    }

    const COMMAND_NAMES: &[(&[u8], Command)] = &[
        (b"check", Command::Check),
        (b"run", Command::Run),
        (b"test", Command::Test),
        (b"format", Command::Format),
        (b"fix", Command::Fix),
        (b"guide", Command::Guide),
        (b"doc", Command::Doc),
        (b"emit", Command::Emit),
        (b"build", Command::Build),
        (b"serve", Command::Serve),
        (b"replay", Command::Replay),
        (b"rewind", Command::Rewind),
        (b"query", Command::Query),
        (b"rehearse", Command::Rehearse),
        (b"history", Command::History),
        (b"push", Command::Push),
        (b"diff", Command::Diff),
        (b"install", Command::Install),
        (b"mcp", Command::Mcp),
        (b"lsp", Command::Lsp),
        (b"deps", Command::Deps),
        (b"kit", Command::Kit),
        (b"statechart", Command::Statechart),
        (b"bench", Command::Bench),
    ];

    let Some((_, cmd)) = COMMAND_NAMES.iter().find(|(name, _)| *name == command) else {
        return Err(refuse(
            "unknown command (expected check, run, test, format, fix, guide, doc, emit, build, serve, \
             fetch, push, replay, rewind, query, rehearse, history, diff, install, mcp, lsp, deps, kit, statechart or bench)",
            Some(command),
            None,
        ));
    };
    out.command = *cmd;

    let mut flags = true;
    let mut seen = 0u128;
    let mut i = 2usize;
    while i < argv.len() {
        let arg = argv[i].as_slice();
        if flags && arg == b"--" {
            flags = false;
            i += 1;
            continue;
        }
        if flags && arg.first() == Some(&b'-') {
            check_option_budget(arg, &mut count, &mut total)?;
            if arg == b"--help" || arg == b"-h" {
                out.help = true;
                return Ok(out);
            }
            let matches_name = |spec: &&FlagSpec| {
                if spec.prefix {
                    arg.starts_with(spec.name)
                } else {
                    arg == spec.name
                }
            };
            let Some(spec) = FLAGS_TABLE
                .iter()
                .find(|spec| matches_name(spec) && (spec.commands & out.command.bit()) != 0)
                .or_else(|| FLAGS_TABLE.iter().find(matches_name))
            else {
                return Err(refuse("unknown flag", Some(arg), None));
            };
            if (spec.commands & out.command.bit()) == 0 {
                let mut err = refuse("flag is not accepted by this command", Some(arg), None);
                if out.command == Command::Serve
                    && matches!(spec.id, FlagId::Root | FlagId::StateDir)
                {
                    push_bounded(&mut err.message, " (hint: mo serve uses --data DIR)");
                }
                return Err(err);
            }
            let bit = spec.id.bit();
            if !spec.repeated && (seen & bit) != 0 {
                return Err(refuse(
                    "flag may be given only once (except --only)",
                    Some(arg),
                    None,
                ));
            }
            seen |= bit;
            let operand = if spec.value != FlagValue::None {
                if i + 1 == argv.len() {
                    return Err(refuse("flag needs a nonempty value", Some(arg), None));
                }
                i += 1;
                let op = argv[i].as_slice();
                check_option_budget(op, &mut count, &mut total)?;
                let numeric = spec.value != FlagValue::Text;
                if op.is_empty() || (op[0] == b'-' && (!numeric || op.get(1) == Some(&b'-'))) {
                    return Err(refuse("flag needs a nonempty value", Some(arg), Some(op)));
                }
                Some(op)
            } else {
                None
            };
            let n = if matches!(spec.value, FlagValue::Bytes | FlagValue::Count) {
                let op = operand.unwrap_or(&[]);
                let Some(val) = parse_number(op, spec.value == FlagValue::Bytes, spec.maximum)
                else {
                    return Err(refuse(
                        "invalid limit (expected a positive decimal integer; bytes \
                         may use B, KiB, MiB or GiB)",
                        Some(arg),
                        operand,
                    ));
                };
                val
            } else {
                0
            };
            set_flag(&mut out, spec.id, arg, operand, n)?;
            i += 1;
            continue;
        }

        if arg.is_empty() {
            return Err(refuse("file name must not be empty", Some(arg), None));
        }
        if matches!(out.command, Command::Mcp | Command::Lsp | Command::Deps) {
            return Err(refuse("this command takes no files", Some(arg), None));
        }
        if matches!(out.command, Command::Guide | Command::Doc) && !out.files.is_empty() {
            return Err(refuse(
                "give at most one documentation query",
                Some(arg),
                None,
            ));
        }
        if !out.files.is_empty()
            && matches!(
                out.command,
                Command::Check
                    | Command::Test
                    | Command::Emit
                    | Command::Serve
                    | Command::Replay
                    | Command::Push
                    | Command::Install
                    | Command::Statechart
            )
        {
            return Err(refuse("command takes exactly one file", Some(arg), None));
        }
        if out.files.len() == 2 && out.command == Command::Diff {
            return Err(refuse("diff takes one or two files", Some(arg), None));
        }
        if out.files.len() == 2 && out.command == Command::Bench {
            return Err(refuse("bench takes one or two files", Some(arg), None));
        }
        if out.files.len() == 2
            && out.command == Command::Kit
            && out.files.first().map(Vec::as_slice) != Some(b"add")
        {
            return Err(refuse(
                "kit takes a subcommand and at most one kit name",
                Some(arg),
                None,
            ));
        }
        if !out.files.is_empty() && out.command == Command::History {
            return Err(refuse(
                "history takes exactly one data folder",
                Some(arg),
                None,
            ));
        }
        if out.files.len() == 2 && out.command == Command::Query {
            return Err(refuse(
                "query takes exactly one file and one function",
                Some(arg),
                None,
            ));
        }
        out.files.push(arg.to_vec());
        if out.command == Command::Run {
            out.arguments = argv[i + 1..].to_vec();
            break;
        }
        i += 1;
    }

    if out.command == Command::Format && out.stdin_mode && !out.files.is_empty() {
        return Err(refuse(
            "format --stdin takes no files",
            Some(b"--stdin"),
            None,
        ));
    }
    if out.command == Command::History && out.files.is_empty() {
        return Err(refuse("history needs a data folder", Some(command), None));
    }
    if out.files.is_empty()
        && !out.upgrade.source_bundle
        && matches!(
            out.command,
            Command::Check
                | Command::Run
                | Command::Test
                | Command::Emit
                | Command::Build
                | Command::Install
                | Command::Statechart
                | Command::Bench
                | Command::Push
        )
        && let Ok(cwd) = std::env::current_dir()
    {
        match mo_check::packages::find_manifest_entry_from(&cwd) {
            Ok(Some(entry_path)) => out.files.push(path_to_bytes(&entry_path)),
            Ok(None) => {}
            Err(msg) => return Err(refuse(&msg, Some(command), None)),
        }
    }
    if !matches!(
        out.command,
        Command::Guide
            | Command::Doc
            | Command::Serve
            | Command::Rehearse
            | Command::Mcp
            | Command::Lsp
            | Command::Deps
            | Command::Kit
    ) && out.files.is_empty()
        && !(out.command == Command::Format && out.stdin_mode)
        && !(out.command == Command::Replay && out.serve.data.is_some())
    {
        return Err(refuse("command needs a file", Some(command), None));
    }
    if out.command == Command::Rewind && out.files.len() != 1 {
        return Err(refuse(
            "rewind takes exactly one .motrace file",
            Some(command),
            None,
        ));
    }
    if out.command == Command::Query && out.files.len() != 2 {
        return Err(refuse(
            "query needs a file and a function",
            Some(command),
            None,
        ));
    }
    if out.command == Command::Query {
        out.function = Some(out.files[1].clone());
    }
    let replay = out.command == Command::Replay;
    let query = out.command == Command::Query;
    let replay_trace = replay
        && out.files.len() == 1
        && mo_host::trace::is_trace_file(bytes_to_path(&out.files[0]).as_ref());
    if replay && !replay_trace && out.upgrade.failure == 0 {
        return Err(refuse("replay needs --failure ID", Some(command), None));
    }
    if replay && !replay_trace && (out.serve.data.is_none() == out.upgrade.artifact.is_none()) {
        return Err(refuse(
            "give exactly one of --data DIR and --export ARTIFACT",
            Some(command),
            None,
        ));
    }
    if replay_trace
        && (out.serve.data.is_some() || out.upgrade.artifact.is_some() || out.upgrade.failure != 0)
    {
        return Err(refuse(
            "a .motrace replay takes no --data, --export or --failure",
            Some(command),
            None,
        ));
    }
    let query_sources = u32::from(out.serve.data.is_some())
        + u32::from(out.upgrade.artifact.is_some())
        + u32::from(out.serve.admin_socket.is_some());
    if query && query_sources != 1 {
        return Err(refuse(
            "give exactly one of --data DIR, --export ARTIFACT and --admin-socket PATH",
            Some(command),
            None,
        ));
    }
    if query && out.serve.data.is_some() && out.upgrade.failure == 0 {
        return Err(refuse(
            "a query over a data folder needs --failure ID",
            Some(command),
            None,
        ));
    }
    if out.upgrade.recover && (out.upgrade.artifact.is_some() || out.serve.admin_socket.is_some()) {
        return Err(refuse(
            "--recover reads a data folder, not --export or --admin-socket",
            Some(b"--recover"),
            None,
        ));
    }
    if out.command == Command::Build && (out.files.len() != 1 || out.output.is_none()) {
        return Err(refuse(
            "build needs one source file and -o FILE",
            Some(command),
            None,
        ));
    }
    if out.command == Command::Emit && out.output.is_none() {
        return Err(refuse("emit needs -o FILE", Some(command), None));
    }
    if out.emit_tests && out.upgrade.source_bundle {
        return Err(refuse(
            "--tests and --bundle cannot be combined",
            Some(b"--tests"),
            Some(b"--bundle"),
        ));
    }

    let planned = FlagId::List.bit() | FlagId::Only.bit() | FlagId::In.bit() | FlagId::Calls.bit();
    let limited = FlagId::Only.bit()
        | FlagId::In.bit()
        | FlagId::Calls.bit()
        | FlagId::Seconds.bit()
        | FlagId::MaxStack.bit()
        | FlagId::MaxDepth.bit()
        | FlagId::MaxHeap.bit();

    if out.test.changed && !out.test.mutants {
        return Err(refuse(
            "--changed requires --mutants",
            Some(b"--changed"),
            None,
        ));
    }
    if out.command == Command::Test && out.serve.push_base.is_some() {
        if !out.test.changed {
            return Err(refuse(
                "--base on test requires --changed",
                Some(b"--base"),
                None,
            ));
        }
        if let Some(raw) = out.serve.push_base.as_deref()
            && std::str::from_utf8(raw).is_err()
        {
            return Err(refuse(
                "--base must be valid UTF-8",
                Some(b"--base"),
                Some(raw),
            ));
        }
    }
    if out.test.mutants && (out.upgrade.source_bundle || (seen & limited) != 0) {
        return Err(refuse(
            "--mutants runs every check and tries every mutant; it takes no \
             --only, --in, --calls, --seconds, --max-stack, --max-depth, --max-heap \
             or --bundle",
            Some(b"--mutants"),
            None,
        ));
    }
    let sim_active = out.test.sim
        || out.test.sim_runs.is_some()
        || out.test.sim_duplicates
        || out.test.sim_crashes
        || out.test.sim_code_swaps
        || (out.test.sim_rate.is_some() && !out.test.chaos);
    if out.test.chaos_runs.is_some() && !out.test.chaos {
        return Err(refuse(
            "--chaos-runs requires --chaos",
            Some(b"--chaos-runs"),
            None,
        ));
    }
    if out.test.chaos_runs.is_some() && sim_active {
        return Err(refuse(
            "--chaos-runs cannot be combined with --sim; use --sim-runs",
            Some(b"--chaos-runs"),
            None,
        ));
    }
    if out.test.seed.is_some() && !sim_active && !out.test.chaos {
        return Err(refuse(
            "--seed requires --sim or --chaos",
            Some(b"--seed"),
            None,
        ));
    }
    if (sim_active || out.test.chaos)
        && (out.test.list || out.test.mutants || out.upgrade.source_bundle)
    {
        return Err(refuse(
            "--sim and --chaos cannot be combined with --list, --mutants or --bundle",
            Some(if sim_active { b"--sim" } else { b"--chaos" }),
            None,
        ));
    }
    let checks = out.command == Command::Test && out.upgrade.source_bundle;
    if checks && (out.json || (seen & (planned | FlagId::Seconds.bit())) != 0) {
        return Err(refuse(
            "test --bundle runs upgrade checks over the whole bundle; \
             it takes no --list, --json, --only, --in, --calls or --seconds",
            Some(b"--bundle"),
            None,
        ));
    }
    if checks {
        out.test.seconds = (MO_LIMIT_CHECK_WALL_US / 1_000_000) as u32;
    }
    if out.command == Command::Serve && out.files.is_empty() && (seen & FlagId::Data.bit()) == 0 {
        return Err(refuse("serve needs --data DIR", Some(command), None));
    }
    if out.command == Command::Serve
        && out.files.is_empty()
        && (out.upgrade.upgrade || out.upgrade.adopt || out.upgrade.migration.is_some())
    {
        return Err(refuse(
            "upgrade or adoption needs a source file",
            Some(command),
            None,
        ));
    }
    if out.command == Command::Push && out.serve.admin_socket.is_none() {
        return Err(refuse(
            "usage: mo push FILE --admin-socket PATH [--base DIGEST] \
             [--migrate Module.function] [--json]",
            Some(command),
            None,
        ));
    }
    if out.upgrade.migration.is_some()
        && !matches!(out.command, Command::Push | Command::Diff)
        && !(out.upgrade.upgrade
            || out.upgrade.upgrade_from.is_some()
            || out.upgrade.old_bundle.is_some()
            || out.upgrade.compile_context.is_some())
    {
        return Err(refuse(
            "--migrate needs --upgrade or an old program",
            Some(b"--migrate"),
            None,
        ));
    }
    if out.command == Command::Rehearse
        && (!out.files.is_empty()
            || out.upgrade.artifact.is_none()
            || out.upgrade.old_bundle.is_none()
            || out.upgrade.candidate.is_none())
    {
        return Err(refuse(
            "rehearse needs --artifact, --old-bundle and --candidate, and no files",
            Some(command),
            None,
        ));
    }
    if out.upgrade.upgrade_from.is_some() && out.upgrade.source_bundle {
        return Err(refuse(
            "--upgrade-from cannot be combined with --bundle",
            Some(b"--upgrade-from"),
            None,
        ));
    }
    if out.upgrade.old_bundle.is_some()
        && !out.upgrade.source_bundle
        && out.command != Command::Rehearse
    {
        return Err(refuse(
            "--old-bundle needs --bundle",
            Some(b"--old-bundle"),
            None,
        ));
    }
    if out.command == Command::Run && !out.sandbox.sandbox {
        if out.json {
            return Err(refuse(
                "--json on run requires --sandbox",
                Some(b"--json"),
                None,
            ));
        }
        if out.sandbox.read_only {
            return Err(refuse(
                "--read-only requires --sandbox",
                Some(b"--read-only"),
                None,
            ));
        }
        if out.sandbox.allow_hosts.is_some() {
            return Err(refuse(
                "--allow-hosts requires --sandbox",
                Some(b"--allow-hosts"),
                None,
            ));
        }
        if out.sandbox.timeout_seconds > 0 {
            return Err(refuse(
                "--timeout requires --sandbox",
                Some(b"--timeout"),
                None,
            ));
        }
        if (seen & FlagId::MaxWork.bit()) != 0 {
            return Err(refuse(
                "--max-work on run requires --sandbox",
                Some(b"--max-work"),
                None,
            ));
        }
        if out.sandbox.unconfined {
            return Err(refuse(
                "--unconfined requires --sandbox",
                Some(b"--unconfined"),
                None,
            ));
        }
        if out.sandbox.confine_child {
            return Err(refuse(
                "--confine-child requires --sandbox",
                Some(b"--confine-child"),
                None,
            ));
        }
        if out.sandbox.rlimit_child {
            return Err(refuse(
                "--rlimit-child requires --sandbox",
                Some(b"--rlimit-child"),
                None,
            ));
        }
        if out.sandbox.sandbox_compile_out.is_some() {
            return Err(refuse(
                "--sandbox-compile-out requires --sandbox",
                Some(b"--sandbox-compile-out"),
                None,
            ));
        }
        if out.sandbox.sandbox_exec_bc {
            return Err(refuse(
                "--sandbox-exec-bc requires --sandbox",
                Some(b"--sandbox-exec-bc"),
                None,
            ));
        }
    }
    if out.sandbox.sandbox && out.sandbox.sandbox_compile_out.is_some() && !out.sandbox.rlimit_child
    {
        return Err(refuse(
            "--sandbox-compile-out requires --rlimit-child",
            Some(b"--sandbox-compile-out"),
            None,
        ));
    }
    if out.sandbox.sandbox && out.sandbox.sandbox_exec_bc && !out.sandbox.rlimit_child {
        return Err(refuse(
            "--sandbox-exec-bc requires --rlimit-child",
            Some(b"--sandbox-exec-bc"),
            None,
        ));
    }
    if out.sandbox.sandbox_compile_out.is_some() && out.sandbox.sandbox_exec_bc {
        return Err(refuse(
            "--sandbox-compile-out and --sandbox-exec-bc cannot be combined",
            Some(b"--sandbox-compile-out"),
            Some(b"--sandbox-exec-bc"),
        ));
    }
    if out.sandbox.sandbox && out.rewind.record.is_some() {
        return Err(refuse(
            "--record and --sandbox cannot be combined",
            Some(b"--record"),
            Some(b"--sandbox"),
        ));
    }
    if out.sandbox.sandbox && out.state_dir.is_some() {
        return Err(refuse(
            "--state-dir and --sandbox cannot be combined",
            Some(b"--state-dir"),
            Some(b"--sandbox"),
        ));
    }
    if out.sandbox.sandbox && out.serve.watch {
        return Err(refuse(
            "--watch and --sandbox cannot be combined",
            Some(b"--watch"),
            Some(b"--sandbox"),
        ));
    }
    if out.sandbox.sandbox && !out.sandbox.sandbox_exec_bc && out.file(0).ends_with(b".bc") {
        return Err(refuse(
            "mo run --sandbox requires a source file, not .bc bytecode",
            Some(out.file(0)),
            None,
        ));
    }
    if out.test.lcov.is_some() && !out.test.coverage {
        return Err(refuse("--lcov requires --coverage", Some(b"--lcov"), None));
    }
    if out.upgrade.receipt && (out.test.list || out.upgrade.source_bundle) {
        return Err(refuse(
            "--receipt cannot be combined with --list or --bundle",
            Some(b"--receipt"),
            None,
        ));
    }
    if out.test.coverage && (out.test.list || out.test.mutants || out.upgrade.source_bundle) {
        return Err(refuse(
            "--coverage requires running ordinary test observations",
            Some(b"--coverage"),
            None,
        ));
    }
    if out.test.recipe.is_some() {
        if out.upgrade.upgrade_from.is_some() {
            return Err(refuse(
                "--recipe and --upgrade-from cannot be combined",
                Some(b"--recipe"),
                Some(b"--upgrade-from"),
            ));
        }
        if out.upgrade.migration.is_some() {
            return Err(refuse(
                "--recipe and --migrate cannot be combined",
                Some(b"--recipe"),
                Some(b"--migrate"),
            ));
        }
        if out.reuse {
            return Err(refuse(
                "--recipe and --reuse cannot be combined",
                Some(b"--recipe"),
                Some(b"--reuse"),
            ));
        }
        if out.emit != EmitKind::None {
            return Err(refuse(
                "--recipe and --emit cannot be combined",
                Some(b"--recipe"),
                Some(b"--emit"),
            ));
        }
        if out.serve.actor.is_some() {
            return Err(refuse(
                "--recipe and --actor cannot be combined",
                Some(b"--recipe"),
                Some(b"--actor"),
            ));
        }
    }
    if out.reuse && out.emit != EmitKind::None {
        return Err(refuse(
            "--reuse and --emit cannot be combined",
            Some(b"--reuse"),
            Some(b"--emit"),
        ));
    }
    if out.emit == EmitKind::Symbols && out.upgrade.upgrade_from.is_some() {
        return Err(refuse(
            "--upgrade-from and --emit=symbols cannot be combined",
            Some(b"--upgrade-from"),
            Some(b"--emit=symbols"),
        ));
    }
    if out.json && matches!(out.emit, EmitKind::Core | EmitKind::Bytecode) {
        return Err(refuse(
            "--json and --emit cannot be combined",
            Some(b"--json"),
            Some(b"--emit"),
        ));
    }
    out.upgrade.door_plan = checks;
    if out.upgrade.door_plan {
        out.test.calls = MO_DOOR_PLAN_INPUTS as u32;
    }
    out.test.sequences = if out.upgrade.door_plan {
        MO_DOOR_PLAN_SEQUENCES as u32
    } else {
        out.test.calls
    };
    Ok(out)
}

fn command_help_summary(command: Command) -> (&'static str, &'static str) {
    match command {
        Command::Check => (
            "usage: mo check [FLAGS] FILE",
            "Check a Mo program for syntax, type, and rule errors.",
        ),
        Command::Run => (
            "usage: mo run [FLAGS] FILE [ARGS...]",
            "Compile and run a Mo program or emitted bytecode file.",
        ),
        Command::Test => (
            "usage: mo test [FLAGS] FILE",
            "Run examples, promises, tests, and service/actor recovery checks.",
        ),
        Command::Format => (
            "usage: mo format [--stdin | FILE...]",
            "Format Mo source files in place (or stdin to stdout).",
        ),
        Command::Fix => (
            "usage: mo fix [FLAGS] FILE...",
            "Apply unambiguous compiler fixes to Mo source files.",
        ),
        Command::Guide => (
            "usage: mo guide [--reference | QUERY]",
            "Print the embedded Mo agent guide or Language Reference.",
        ),
        Command::Doc => (
            "usage: mo doc [--list] [--json] [QUERY]",
            "Look up embedded library signatures and CLI topics.",
        ),
        Command::Build => (
            "usage: mo build [FLAGS] FILE -o FILE",
            "Package a Mo program as a standalone executable.",
        ),
        Command::Emit => (
            "usage: mo emit [FLAGS] FILE -o FILE",
            "Compile a Mo program to verified bytecode.",
        ),
        Command::Serve => (
            "usage: mo serve [FLAGS] [FILE]",
            "Serve a durable actor program (use --data DIR for persisted state).",
        ),
        Command::Fetch => (
            "usage: mo fetch --admin-socket PATH --export state|failure ID --out FILE",
            "Fetch a verified state or failure export from a running service.",
        ),
        Command::Push => (
            "usage: mo push FILE --admin-socket PATH [FLAGS]",
            "Push a live upgrade to a running service.",
        ),
        Command::Replay => (
            "usage: mo replay [FILE] --failure ID (--data DIR | --export FILE) [FLAGS]",
            "Replay a recorded service failure offline.",
        ),
        Command::Rewind => (
            "usage: mo rewind [FLAGS] FILE.motrace",
            "Time-travel debug a recorded flight trace step by step.",
        ),
        Command::Query => (
            "usage: mo query FILE FUNCTION (--data DIR --failure ID | --export FILE | --admin-socket PATH) [FLAGS]",
            "Run a pure query function against service state or a failure record.",
        ),
        Command::Rehearse => (
            "usage: mo rehearse --artifact FILE --old-bundle FILE --candidate FILE [FLAGS]",
            "Rehearse a service upgrade offline against an exported state artifact.",
        ),
        Command::History => (
            "usage: mo history [FLAGS] DIR",
            "Inspect saved service history in a stopped data directory.",
        ),
        Command::Diff => (
            "usage: mo diff [FLAGS] [OLD] NEW",
            "Check authority, wire, state, and contract changes between revisions.",
        ),
        Command::Install => (
            "usage: mo install [FLAGS] FILE",
            "Compile a Mo program to bytecode and install an executable or desktop app.",
        ),
        Command::Mcp => (
            "usage: mo mcp [FLAGS]",
            "Serve compiler tools to coding agents as an MCP server on stdin/stdout.",
        ),
        Command::Lsp => (
            "usage: mo lsp [FLAGS]",
            "Serve editors as a Language Server Protocol server on stdin/stdout.",
        ),
        Command::Deps => (
            "usage: mo deps [--update]",
            "Fetch the git dependencies in mo.toml into .mo/deps and record them in mo.lock.",
        ),
        Command::Kit => (
            "usage: mo kit <list | show <name> | add <name>> [FLAGS]",
            "Inspect or copy audited pure-Mo kits into your codebase as owned source files.",
        ),
        Command::Statechart => (
            "usage: mo statechart FILE [FLAGS]",
            "Explore an actor's reachable states, verify promises, and emit a Mermaid statechart.",
        ),
        Command::Bench => (
            "usage: mo bench FILE [FILE_B] [FLAGS]",
            "Run anti-lying release-only benchmarks with VM, heap, and RC reuse counters.",
        ),
        Command::Version | Command::Help => (
            "usage: mo <command> [FLAGS] [ARGS...]",
            "Pure-Rust Mo compiler, tester, and runtime.",
        ),
    }
}

#[must_use]
pub fn format_help(command: Option<Command>) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    match command {
        None => {
            out.push_str("usage: mo <command> [FLAGS] [ARGS...]\n");
            out.push_str("       mo --version | -V\n");
            out.push_str("       mo --help | -h\n\n");
            out.push_str("Commands:\n");
            const ALL_COMMANDS: &[Command] = &[
                Command::Check,
                Command::Run,
                Command::Test,
                Command::Format,
                Command::Fix,
                Command::Guide,
                Command::Doc,
                Command::Emit,
                Command::Build,
                Command::Serve,
                Command::Fetch,
                Command::Push,
                Command::Replay,
                Command::Rewind,
                Command::Query,
                Command::Rehearse,
                Command::History,
                Command::Diff,
                Command::Install,
                Command::Mcp,
                Command::Lsp,
                Command::Deps,
                Command::Kit,
                Command::Statechart,
                Command::Bench,
            ];
            for &cmd in ALL_COMMANDS {
                let (_, desc) = command_help_summary(cmd);
                let _ = writeln!(out, "  {:<10} {desc}", cmd.as_str());
            }
            out.push_str("\nRun `mo <command> --help` for accepted flags.\n");
        }
        Some(Command::Fetch) => {
            let (usage, desc) = command_help_summary(Command::Fetch);
            let _ = writeln!(out, "{usage}\n\n{desc}\n\nFlags:");
            out.push_str(
                "  --admin-socket PATH       Unix domain socket path for operator/admin tools\n",
            );
            out.push_str(
                "  --actor NAME              select a durable actor by name when multiple exist\n",
            );
            out.push_str("  --export state|failure ID export kind (state or failure ID)\n");
            out.push_str("  --out FILE                destination artifact path\n");
            out.push_str("  -h, --help                print this help message\n");
        }
        Some(cmd) => {
            let (usage, desc) = command_help_summary(cmd);
            let _ = writeln!(out, "{usage}\n\n{desc}\n\nFlags:");
            let bit = cmd.bit();
            for spec in FLAGS_TABLE {
                if (spec.commands & bit) == 0
                    || matches!(spec.id, FlagId::SandboxCompileOut | FlagId::SandboxExecBc)
                {
                    continue;
                }
                let name = std::str::from_utf8(spec.name).unwrap_or("");
                let (placeholder, flag_desc) = match (cmd, spec.id) {
                    (Command::Doc, FlagId::List) => ("", "list all available modules and symbols"),
                    (Command::Doc, FlagId::Json) => ("", "emit JSON documentation object"),
                    _ => (spec.placeholder, spec.help),
                };
                let label = if spec.prefix {
                    format!("{name}{placeholder}")
                } else if placeholder.is_empty() {
                    name.to_string()
                } else {
                    format!("{name} {placeholder}")
                };
                let _ = writeln!(out, "  {label:<25} {flag_desc}");
            }
            out.push_str("  -h, --help                print this help message\n");
        }
    }
    out
}
