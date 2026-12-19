use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use rustix::time::{ClockId, Timespec, clock_gettime};

pub const INTERNAL_COMMAND_TRAMPOLINE_ARG: &str = "--mo-internal-confine-command";
#[cfg(unix)]
pub(crate) const EXEC_STATUS_PATH: &str = "MO_EXEC_STATUS_PATH";
#[cfg(unix)]
pub(crate) const EXEC_STATUS_BYTES: usize = 256;

#[cfg(unix)]
#[derive(Clone, Copy)]
pub(crate) struct ExecDeadline(Timespec);

#[cfg(unix)]
impl ExecDeadline {
    pub(crate) fn after(timeout: Duration) -> Option<Self> {
        clock_gettime(ClockId::Monotonic)
            .checked_add(Timespec::try_from(timeout).ok()?)
            .map(Self)
    }

    pub(crate) fn remaining(self) -> Option<Timespec> {
        let now = clock_gettime(ClockId::Monotonic);
        (now < self.0).then(|| self.0 - now)
    }

    pub(crate) fn argument(self) -> String {
        format!("{}:{}", self.0.tv_sec, self.0.tv_nsec)
    }

    fn parse(arg: &OsString) -> Option<Self> {
        let (seconds, nanoseconds) = arg.to_str()?.split_once(':')?;
        let tv_sec = seconds.parse().ok()?;
        let tv_nsec = nanoseconds.parse().ok()?;
        (tv_sec >= 0 && (0..1_000_000_000).contains(&tv_nsec))
            .then_some(Self(Timespec { tv_sec, tv_nsec }))
    }
}

static TRAMPOLINE_EXE: OnceLock<PathBuf> = OnceLock::new();

pub fn register_self_as_trampoline() {
    if let Ok(exe) = std::env::current_exe() {
        let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
        let _ = TRAMPOLINE_EXE.set(resolved);
    }
}

pub fn register_trampoline_exe(path: PathBuf) {
    let _ = TRAMPOLINE_EXE.set(path);
}

#[must_use]
pub fn trampoline_exe() -> Option<&'static Path> {
    TRAMPOLINE_EXE.get().map(PathBuf::as_path)
}

pub fn enter_own_process_group() {
    #[cfg(unix)]
    {
        let _ = rustix::process::setpgid(None, None);
    }
}

pub fn set_child_process_group(pid: u32) {
    #[cfg(unix)]
    {
        if let Ok(raw) = i32::try_from(pid)
            && let Some(p) = rustix::process::Pid::from_raw(raw)
        {
            let _ = rustix::process::setpgid(Some(p), Some(p));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

pub fn kill_child_tree(pid: u32) {
    #[cfg(unix)]
    {
        if let Ok(raw) = i32::try_from(pid)
            && let Some(p) = rustix::process::Pid::from_raw(raw)
        {
            let _ = rustix::process::kill_process_group(p, rustix::process::Signal::KILL);
            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

#[cfg(any(target_os = "macos", all(test, unix)))]
mod seatbelt;

#[cfg(target_os = "macos")]
pub(crate) fn seatbelt_command(
    trampoline: &Path,
    executable: &Path,
    dirs: [&Path; 2],
    status: &Path,
    loopback: &crate::network::LoopbackAccess,
    paths: &[CommandPath],
) -> Result<std::process::Command, String> {
    use crate::network::LoopbackAccess;

    let read = [trampoline, executable]
        .into_iter()
        .chain(paths.iter().map(|grant| grant.path.as_path()));
    let write = dirs.into_iter().chain(
        paths
            .iter()
            .filter(|grant| grant.writable)
            .map(|grant| grant.path.as_path()),
    );
    let ports;
    let network = match loopback {
        LoopbackAccess::Denied => seatbelt::Network::Denied,
        access => {
            ports = seatbelt::loopback_ports(match access {
                LoopbackAccess::Ports(ports) => Some(ports),
                _ => None,
            })?;
            seatbelt::Network::Loopback(&ports)
        }
    };
    let mut profile = seatbelt::profile(read, write, network)?;
    seatbelt::permit_status_socket(&mut profile, status)?;
    seatbelt::wrap(trampoline, &profile)
}

pub fn apply_child_rlimits(memory_bytes: u64, cpu_seconds: u64) -> Result<(), &'static str> {
    apply_limits(
        (!cfg!(target_os = "macos")).then_some(memory_bytes),
        cpu_seconds,
    )
}

pub fn apply_unconfined_sandbox_rlimits(
    memory_bytes: u64,
    cpu_seconds: u64,
) -> Result<(), &'static str> {
    apply_child_rlimits(memory_bytes, cpu_seconds)
}

fn apply_limits(memory_bytes: Option<u64>, cpu_seconds: u64) -> Result<(), &'static str> {
    #[cfg(unix)]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

        fn set_bound(
            resource: Resource,
            wanted: u64,
            label: &'static str,
        ) -> Result<(), &'static str> {
            let existing = getrlimit(resource);
            let effective = match existing.maximum {
                Some(max) => wanted.min(max),
                None => wanted,
            };
            let new_lim = Rlimit {
                current: Some(effective),
                maximum: Some(effective),
            };
            setrlimit(resource, new_lim).map_err(|_| label)
        }

        set_bound(Resource::Core, 0, "setrlimit(RLIMIT_CORE)")?;
        set_bound(Resource::Cpu, cpu_seconds, "setrlimit(RLIMIT_CPU)")?;
        set_bound(
            Resource::Nofile,
            mo_def::limits::MO_LIMIT_CHILD_NOFILE,
            "setrlimit(RLIMIT_NOFILE)",
        )?;
        set_bound(
            Resource::Fsize,
            mo_def::limits::MO_LIMIT_CHILD_FSIZE_BYTES,
            "setrlimit(RLIMIT_FSIZE)",
        )?;
        if let Some(bytes) = memory_bytes {
            set_bound(Resource::As, bytes, "setrlimit(RLIMIT_AS)")?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (memory_bytes, cpu_seconds);
        Ok(())
    }
}

#[must_use]
pub fn can_confine() -> bool {
    #[cfg(all(
        target_os = "linux",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        linux::can_confine_linux()
    }
    #[cfg(target_os = "macos")]
    {
        seatbelt::available()
    }
    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            target_endian = "little",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )))]
    {
        false
    }
}

pub fn confine_compile_child(
    executable: &Path,
    work_dir: &Path,
    library: Option<&Path>,
    read_files: &[&Path],
) -> Result<(), String> {
    #[cfg(all(
        target_os = "linux",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        linux::confine_compile_child_linux(executable, work_dir, library, read_files)
    }
    #[cfg(target_os = "macos")]
    {
        let read = [executable]
            .into_iter()
            .chain(library)
            .chain(read_files.iter().copied());
        let profile = seatbelt::profile(read, [work_dir], seatbelt::Network::Denied)?;
        seatbelt::reexec(executable, &profile)
    }
    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            target_endian = "little",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )))]
    {
        let _ = (executable, work_dir, library, read_files);
        Err("confinement is unsupported on this host".to_string())
    }
}

pub fn confine_sandbox_child(
    executable: &Path,
    root_dir: Option<&Path>,
    read_only: bool,
    allow_network: bool,
    library: Option<&Path>,
    read_files: &[&Path],
) -> Result<(), String> {
    #[cfg(all(
        target_os = "linux",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        linux::confine_sandbox_child_linux(
            executable,
            root_dir,
            read_only,
            allow_network,
            library,
            read_files,
        )
    }
    #[cfg(target_os = "macos")]
    {
        let network = if allow_network {
            seatbelt::Network::Outbound
        } else {
            seatbelt::Network::Denied
        };
        let read = [executable]
            .into_iter()
            .chain(root_dir)
            .chain(library)
            .chain(read_files.iter().copied());
        let write = root_dir.filter(|_| !read_only);
        let profile = seatbelt::profile(read, write, network)?;
        seatbelt::reexec(executable, &profile)
    }
    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            target_endian = "little",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )))]
    {
        let _ = (
            executable,
            root_dir,
            read_only,
            allow_network,
            library,
            read_files,
        );
        Err("confinement is unsupported on this host".to_string())
    }
}

#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct CommandPath {
    pub(crate) path: PathBuf,
    pub(crate) device: i128,
    pub(crate) inode: i128,
    pub(crate) writable: bool,
}

#[cfg(not(target_os = "macos"))]
fn confine_command_child(
    executable: &Path,
    work_dir: &Path,
    tmp_dir: &Path,
    parent_pid: u32,
    allow_loopback: bool,
    loopback_ports_filter: Option<&[u16]>,
    paths: &[CommandPath],
) -> Result<(), String> {
    #[cfg(all(
        target_os = "linux",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        linux::confine_command_child_linux(
            executable,
            work_dir,
            tmp_dir,
            parent_pid,
            allow_loopback,
            loopback_ports_filter,
            paths,
        )
    }
    #[cfg(not(all(
        target_os = "linux",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (
            executable,
            work_dir,
            tmp_dir,
            parent_pid,
            allow_loopback,
            loopback_ports_filter,
            paths,
        );
        Err("confinement is unsupported on this host".to_string())
    }
}

#[cfg(unix)]
pub fn maybe_run_command_trampoline(args: impl IntoIterator<Item = OsString>) -> Option<ExitCode> {
    let mut iter = args.into_iter();
    let _argv0 = iter.next()?;
    let first = iter.next()?;
    if first != INTERNAL_COMMAND_TRAMPOLINE_ARG {
        return None;
    }

    let code = run_trampoline_inner(iter.collect());
    Some(ExitCode::from(code))
}

#[cfg(unix)]
fn fail_trampoline(status: Option<&std::os::unix::net::UnixStream>, step: &str) -> u8 {
    use std::io::Write;
    if let Some(status) = status {
        write_exec_failure(status, step);
    }
    let _ = writeln!(std::io::stderr(), "mo: cannot confine the child: {step}");
    let _ = std::io::stderr().flush();
    1
}

#[cfg(unix)]
fn write_exec_failure(status: impl std::os::fd::AsFd, step: &str) {
    let bytes = &step.as_bytes()[..step.len().min(EXEC_STATUS_BYTES)];
    while let Err(rustix::io::Errno::INTR) = rustix::io::write(&status, bytes) {}
}

#[cfg(unix)]
fn run_trampoline_inner(args: Vec<OsString>) -> u8 {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let status = if let Some(path) = std::env::var_os(EXEC_STATUS_PATH) {
        match UnixStream::connect(path) {
            Ok(mut status) => {
                let mut acknowledged = [0];
                if status.read_exact(&mut acknowledged).is_err() || acknowledged != [1] {
                    return fail_trampoline(None, "could not acknowledge exec status socket");
                }
                Some(status)
            }
            Err(_) => return fail_trampoline(None, "could not connect to exec status socket"),
        }
    } else {
        None
    };
    let fail = |step| fail_trampoline(status.as_ref(), step);
    let mut expected_dev: Option<String> = None;
    let mut expected_ino: Option<String> = None;
    let mut workdir: Option<PathBuf> = None;
    let mut tmpdir: Option<PathBuf> = None;
    let mut cpu_seconds: Option<u64> = None;
    let mut mem_bytes: Option<u64> = None;
    let mut parent_pid: Option<u32> = None;
    let mut deadline = None;
    let mut confine = false;
    let mut allow_loopback = false;
    let mut loopback_ports_filter: Option<Vec<u16>> = None;
    let mut exe_path: Option<PathBuf> = None;
    let mut cmd_args: Vec<OsString> = Vec::new();
    let mut paths = Vec::new();

    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            cmd_args.extend(args[i + 1..].iter().cloned());
            break;
        }
        let s = a.to_string_lossy();
        match s.as_ref() {
            "--dev" => {
                i += 1;
                expected_dev = args.get(i).map(|v| v.to_string_lossy().into_owned());
            }
            "--ino" => {
                i += 1;
                expected_ino = args.get(i).map(|v| v.to_string_lossy().into_owned());
            }
            "--workdir" => {
                i += 1;
                workdir = args.get(i).map(PathBuf::from);
            }
            "--tmpdir" => {
                i += 1;
                tmpdir = args.get(i).map(PathBuf::from);
            }
            "--cpu" => {
                i += 1;
                cpu_seconds = args.get(i).and_then(|v| v.to_string_lossy().parse().ok());
            }
            "--mem" => {
                i += 1;
                mem_bytes = args.get(i).and_then(|v| v.to_string_lossy().parse().ok());
            }
            "--ppid" => {
                i += 1;
                parent_pid = args.get(i).and_then(|v| v.to_string_lossy().parse().ok());
            }
            "--exec-deadline" => {
                i += 1;
                let Some(value) = args.get(i).and_then(ExecDeadline::parse) else {
                    return fail("invalid exec deadline");
                };
                deadline = Some(value);
            }
            "--confine" => confine = true,
            "--no-confine" => confine = false,
            "--allow-loopback" => allow_loopback = true,
            "--loopback-ports" => {
                i += 1;
                let Some(raw) = args.get(i).and_then(|v| v.to_str()) else {
                    return fail("invalid --loopback-ports argument");
                };
                if raw.is_empty() {
                    return fail("empty --loopback-ports argument");
                }
                let mut parsed = Vec::new();
                for tok in raw.split(',') {
                    let Ok(p) = tok.parse::<u16>() else {
                        return fail("invalid port in --loopback-ports");
                    };
                    if p == 0 {
                        return fail("zero port in --loopback-ports");
                    }
                    parsed.push(p);
                }
                loopback_ports_filter = Some(parsed);
            }
            "--workspace-path" | "--read-path" => {
                let (Some(path), Some(device), Some(inode)) = (
                    args.get(i + 1).map(PathBuf::from),
                    args.get(i + 2)
                        .and_then(|v| v.to_str())
                        .and_then(|v| v.parse().ok()),
                    args.get(i + 3)
                        .and_then(|v| v.to_str())
                        .and_then(|v| v.parse().ok()),
                ) else {
                    return fail("invalid path grant");
                };
                if paths.len() as u64 >= mo_def::limits::MO_LIMIT_COMMAND_EXTRA_PATHS {
                    return fail("too many path grants");
                }
                paths.push(CommandPath {
                    path,
                    device,
                    inode,
                    writable: a == "--workspace-path",
                });
                i += 3;
            }
            "--exe" => {
                i += 1;
                exe_path = args.get(i).map(PathBuf::from);
            }
            _ => return fail("invalid trampoline argument"),
        }
        i += 1;
    }

    let (Some(dev), Some(ino), Some(wd), Some(td), Some(cpu), Some(mem), Some(ppid), Some(exe)) = (
        expected_dev,
        expected_ino,
        workdir,
        tmpdir,
        cpu_seconds,
        mem_bytes,
        parent_pid,
        exe_path,
    ) else {
        return fail("incomplete trampoline arguments");
    };

    enter_own_process_group();

    match rustix::fs::statat(rustix::fs::CWD, ".", rustix::fs::AtFlags::empty()) {
        Ok(st) if st.st_dev.to_string() == dev && st.st_ino.to_string() == ino => {}
        _ => return fail("working directory changed"),
    }

    if let Err(step) = apply_child_rlimits(mem, cpu) {
        return fail(step);
    }

    #[cfg(not(target_os = "macos"))]
    if confine
        && let Err(step) = confine_command_child(
            &exe,
            &wd,
            &td,
            ppid,
            allow_loopback,
            loopback_ports_filter.as_deref(),
            &paths,
        )
    {
        return fail(&step);
    }

    #[cfg(target_os = "macos")]
    if confine {
        let _ = (wd, td, ppid, allow_loopback, loopback_ports_filter);
        use std::os::unix::fs::MetadataExt;
        for grant in &paths {
            let valid = std::fs::metadata(&grant.path).is_ok_and(|meta| {
                i128::from(meta.dev()) == grant.device && i128::from(meta.ino()) == grant.inode
            });
            if !valid {
                return fail("Seatbelt path grant changed");
            }
        }
    }

    let mut target = Command::new(&exe);
    target.args(&cmd_args).env_remove(EXEC_STATUS_PATH);
    if deadline.is_some_and(|deadline| deadline.remaining().is_none()) {
        return fail("exec deadline expired");
    }
    let err = target.exec();
    fail(&format!("exec failed: {err}"))
}

#[cfg(all(
    target_os = "linux",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
    use std::collections::BTreeMap;
    use std::io::ErrorKind;
    use std::path::Path;

    use landlock::{
        ABI, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, NetPort, PathBeneath,
        PathFd, PathFdError, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr,
        RulesetStatus, Scope,
    };
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch,
    };

    const SYSTEM_READ: BitFlags<AccessFs> = landlock::make_bitflags!(AccessFs::{
        Execute | ReadFile | ReadDir
    });
    const COMPILE_OWN: BitFlags<AccessFs> = landlock::make_bitflags!(AccessFs::{
        ReadFile | ReadDir | WriteFile | MakeReg | RemoveFile | Truncate
    });
    const COMMAND_OWN: BitFlags<AccessFs> = landlock::make_bitflags!(AccessFs::{
        ReadFile | ReadDir | WriteFile | MakeReg | RemoveFile | Truncate
            | RemoveDir | MakeDir | MakeSym | Refer
    });
    const FILE_ONLY_MASK: BitFlags<AccessFs> = landlock::make_bitflags!(AccessFs::{
        Execute | WriteFile | ReadFile | Truncate | IoctlDev
    });

    const F_SETOWN_EX: u64 = 15;
    const FIOSETOWN: u64 = 0x8901;
    const SIOCSPGRP: u64 = 0x8902;

    const NAMESPACE_FLAGS: [u64; 7] = [
        libc::CLONE_NEWNS as u64,
        libc::CLONE_NEWCGROUP as u64,
        libc::CLONE_NEWUTS as u64,
        libc::CLONE_NEWIPC as u64,
        libc::CLONE_NEWUSER as u64,
        libc::CLONE_NEWPID as u64,
        libc::CLONE_NEWNET as u64,
    ];

    const REFUSED_SYSCALLS: &[i64] = &[
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_accept,
        libc::SYS_accept4,
        libc::SYS_sendto,
        libc::SYS_sendmsg,
        libc::SYS_sendmmsg,
        libc::SYS_tkill,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
        libc::SYS_pidfd_open,
        libc::SYS_pidfd_send_signal,
        libc::SYS_pidfd_getfd,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_process_madvise,
        libc::SYS_kcmp,
        libc::SYS_perf_event_open,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_setpriority,
        libc::SYS_ioprio_set,
        libc::SYS_sched_setaffinity,
        libc::SYS_sched_setscheduler,
        libc::SYS_sched_setparam,
        libc::SYS_sched_setattr,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_keyctl,
        libc::SYS_shmget,
        libc::SYS_shmat,
        libc::SYS_shmctl,
        libc::SYS_msgget,
        libc::SYS_msgsnd,
        libc::SYS_msgrcv,
        libc::SYS_msgctl,
        libc::SYS_semget,
        libc::SYS_semop,
        libc::SYS_semtimedop,
        libc::SYS_semctl,
        libc::SYS_mq_open,
        libc::SYS_mq_unlink,
        libc::SYS_mq_timedsend,
        libc::SYS_mq_timedreceive,
        libc::SYS_mq_notify,
        libc::SYS_mq_getsetattr,
        libc::SYS_ptrace,
        libc::SYS_setsid,
        libc::SYS_setpgid,
    ];

    pub(super) fn can_confine_linux() -> bool {
        let landlock_ok = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V3))
            .and_then(Ruleset::create)
            .is_ok();
        if !landlock_ok {
            return false;
        }
        std::fs::read_to_string("/proc/sys/kernel/seccomp/actions_avail")
            .is_ok_and(|s| s.split_whitespace().any(|tok| tok == "kill_process"))
    }

    fn create_ruleset_v3_to_v6(require_net_v4: bool) -> Result<RulesetCreated, String> {
        Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V3))
            .and_then(Ruleset::create)
            .map_err(|e| format!("landlock_create_ruleset(v3 probe): {e}"))?;

        let net_access = AccessNet::from_all(ABI::V4);
        if require_net_v4 {
            Ruleset::default()
                .set_compatibility(CompatLevel::HardRequirement)
                .handle_access(net_access)
                .and_then(Ruleset::create)
                .map_err(|e| format!("landlock_create_ruleset(v4 net probe): {e}"))?;
        }

        Ruleset::default()
            .handle_access(AccessFs::from_all(ABI::V6))
            .map_err(|e| format!("landlock handle_access(fs): {e}"))?
            .handle_access(net_access)
            .map_err(|e| format!("landlock handle_access(net): {e}"))?
            .scope(Scope::from_all(ABI::V6))
            .map_err(|e| format!("landlock scope(v6): {e}"))?
            .create()
            .map_err(|e| format!("landlock_create_ruleset: {e}"))
    }

    fn collect_loopback_listen_ports() -> Vec<u16> {
        let mut ports = Vec::new();
        if let Ok(tcp4) = std::fs::read_to_string("/proc/net/tcp") {
            for line in tcp4.lines().skip(1) {
                let mut cols = line.split_whitespace();
                let _slot = cols.next();
                let Some(local) = cols.next() else { continue };
                let _rem = cols.next();
                let Some(state) = cols.next() else { continue };
                if !state.eq_ignore_ascii_case("0A") {
                    continue;
                }
                let Some((ip_hex, port_hex)) = local.split_once(':') else {
                    continue;
                };
                if ip_hex.len() == 8
                    && ip_hex[6..8].eq_ignore_ascii_case("7F")
                    && let Ok(port) = u16::from_str_radix(port_hex, 16)
                    && port > 0
                {
                    ports.push(port);
                }
            }
        }
        if let Ok(tcp6) = std::fs::read_to_string("/proc/net/tcp6") {
            for line in tcp6.lines().skip(1) {
                let mut cols = line.split_whitespace();
                let _slot = cols.next();
                let Some(local) = cols.next() else { continue };
                let _rem = cols.next();
                let Some(state) = cols.next() else { continue };
                if !state.eq_ignore_ascii_case("0A") {
                    continue;
                }
                let Some((ip6_hex, port_hex)) = local.split_once(':') else {
                    continue;
                };
                let is_loopback6 = ip6_hex.len() == 32
                    && (ip6_hex.eq_ignore_ascii_case("00000000000000000000000001000000")
                        || (ip6_hex[..24].eq_ignore_ascii_case("0000000000000000FFFF0000")
                            && ip6_hex[30..32].eq_ignore_ascii_case("7F")));
                if is_loopback6
                    && let Ok(port) = u16::from_str_radix(port_hex, 16)
                    && port > 0
                {
                    ports.push(port);
                }
            }
        }
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    fn allow_path(
        mut ruleset: RulesetCreated,
        path: &Path,
        rights: BitFlags<AccessFs>,
    ) -> Result<RulesetCreated, String> {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ruleset),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let effective = if meta.is_dir() {
            rights
        } else {
            rights & FILE_ONLY_MASK
        };
        if effective.is_empty() {
            return Ok(ruleset);
        }
        let fd = match PathFd::new(path) {
            Ok(fd) => fd,
            Err(PathFdError::OpenCall { ref source, .. })
                if source.kind() == ErrorKind::NotFound =>
            {
                return Ok(ruleset);
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, effective))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(ruleset)
    }

    fn finish_landlock(ruleset: RulesetCreated) -> Result<(), String> {
        let status = ruleset
            .restrict_self()
            .map_err(|e| format!("landlock_restrict_self: {e}"))?;
        if status.ruleset == RulesetStatus::NotEnforced {
            return Err("landlock_restrict_self: ruleset not enforced".to_string());
        }
        if !status.no_new_privs {
            return Err("no_new_privs not enforced".to_string());
        }
        Ok(())
    }

    fn target_arch() -> Result<TargetArch, String> {
        TargetArch::try_from(std::env::consts::ARCH)
            .map_err(|e| format!("unsupported seccomp arch: {e}"))
    }

    fn rule(conds: Vec<SeccompCondition>) -> Result<SeccompRule, String> {
        SeccompRule::new(conds).map_err(|e| format!("seccomp rule: {e}"))
    }

    fn cond(
        idx: u8,
        len: SeccompCmpArgLen,
        op: SeccompCmpOp,
        val: u64,
    ) -> Result<SeccompCondition, String> {
        SeccompCondition::new(idx, len, op, val).map_err(|e| format!("seccomp condition: {e}"))
    }

    #[cfg(target_arch = "x86_64")]
    fn build_x32_kill_bpf() -> BpfProgram {
        use seccompiler::sock_filter;

        const BPF_LD: u16 = 0x00;
        const BPF_W: u16 = 0x00;
        const BPF_ABS: u16 = 0x20;
        const BPF_JMP: u16 = 0x05;
        const BPF_JGE: u16 = 0x30;
        const BPF_K: u16 = 0x00;
        const BPF_RET: u16 = 0x06;
        const X32_SYSCALL_BIT: u32 = 0x4000_0000;

        vec![
            sock_filter {
                code: BPF_LD | BPF_W | BPF_ABS,
                jt: 0,
                jf: 0,
                k: 0,
            },
            sock_filter {
                code: BPF_JMP | BPF_JGE | BPF_K,
                jt: 0,
                jf: 1,
                k: X32_SYSCALL_BIT,
            },
            sock_filter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: libc::SECCOMP_RET_KILL_PROCESS,
            },
            sock_filter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: libc::SECCOMP_RET_ALLOW,
            },
        ]
    }

    #[cfg(target_arch = "x86_64")]
    fn apply_x32_kill_filter() -> Result<(), String> {
        let prog = build_x32_kill_bpf();
        seccompiler::apply_filter(&prog).map_err(|e| format!("seccomp(x32): {e}"))
    }

    fn build_clone3_enosys_bpf(arch: TargetArch) -> Result<BpfProgram, String> {
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
        rules.insert(libc::SYS_clone3, Vec::new());
        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::ENOSYS as u32),
            arch,
        )
        .map_err(|e| format!("seccomp(clone3): {e}"))?;
        filter
            .try_into()
            .map_err(|e| format!("seccomp(clone3 bpf): {e}"))
    }

    fn apply_clone3_enosys_filter(arch: TargetArch) -> Result<(), String> {
        let prog = build_clone3_enosys_bpf(arch)?;
        seccompiler::apply_filter(&prog).map_err(|e| format!("seccomp(clone3 apply): {e}"))
    }

    fn add_common_conditional_rules(
        rules: &mut BTreeMap<i64, Vec<SeccompRule>>,
    ) -> Result<(), String> {
        let mut clone_rules = Vec::with_capacity(NAMESPACE_FLAGS.len());
        for flag in NAMESPACE_FLAGS {
            clone_rules.push(rule(vec![cond(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::MaskedEq(flag),
                flag,
            )?])?);
        }
        rules.insert(libc::SYS_clone, clone_rules);

        rules.insert(
            libc::SYS_fcntl,
            vec![
                rule(vec![cond(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    libc::F_SETOWN as u64,
                )?])?,
                rule(vec![cond(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    F_SETOWN_EX,
                )?])?,
            ],
        );
        rules.insert(
            libc::SYS_ioctl,
            vec![
                rule(vec![cond(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    FIOSETOWN,
                )?])?,
                rule(vec![cond(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    SIOCSPGRP,
                )?])?,
            ],
        );
        Ok(())
    }

    fn build_compile_seccomp_bpf(arch: TargetArch, self_pid: u64) -> Result<BpfProgram, String> {
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
        for &nr in REFUSED_SYSCALLS {
            rules.insert(nr, Vec::new());
        }
        add_common_conditional_rules(&mut rules)?;

        let non_self = vec![rule(vec![cond(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Ne,
            self_pid,
        )?])?];
        rules.insert(libc::SYS_kill, non_self.clone());
        rules.insert(libc::SYS_tgkill, non_self);

        rules.insert(
            libc::SYS_prlimit64,
            vec![rule(vec![
                cond(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, 0)?,
                cond(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, self_pid)?,
            ])?],
        );

        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EPERM as u32),
            arch,
        )
        .map_err(|e| format!("seccomp(compile): {e}"))?;
        filter
            .try_into()
            .map_err(|e| format!("seccomp(compile bpf): {e}"))
    }

    fn apply_compile_seccomp() -> Result<(), String> {
        let arch = target_arch()?;
        let self_pid = u64::from(std::process::id());
        let prog = build_compile_seccomp_bpf(arch, self_pid)?;

        #[cfg(target_arch = "x86_64")]
        apply_x32_kill_filter()?;
        apply_clone3_enosys_filter(arch)?;
        seccompiler::apply_filter(&prog).map_err(|e| format!("seccomp(compile apply): {e}"))
    }

    fn build_command_seccomp_bpf(
        arch: TargetArch,
        parent_pid: u32,
        allow_loopback: bool,
        allow_bind: bool,
    ) -> Result<BpfProgram, String> {
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
        for &nr in REFUSED_SYSCALLS {
            if nr == libc::SYS_socketpair || nr == libc::SYS_sendto {
                continue;
            }
            if allow_loopback
                && (nr == libc::SYS_socket
                    || nr == libc::SYS_connect
                    || nr == libc::SYS_bind
                    || nr == libc::SYS_sendmsg)
            {
                continue;
            }
            if allow_bind
                && (nr == libc::SYS_listen || nr == libc::SYS_accept || nr == libc::SYS_accept4)
            {
                continue;
            }
            rules.insert(nr, Vec::new());
        }

        if allow_loopback {
            let mut socket_deny = vec![rule(vec![
                cond(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Ne,
                    libc::AF_INET as u64,
                )?,
                cond(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Ne,
                    libc::AF_INET6 as u64,
                )?,
            ])?];
            for (mask, bad_val) in [(1u64, 0u64), (2, 2), (4, 4), (8, 8)] {
                socket_deny.push(rule(vec![cond(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::MaskedEq(mask),
                    bad_val,
                )?])?);
            }
            socket_deny.push(rule(vec![
                cond(2, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, 0)?,
                cond(
                    2,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Ne,
                    libc::IPPROTO_TCP as u64,
                )?,
            ])?);
            rules.insert(libc::SYS_socket, socket_deny);
        }

        let mut socketpair_deny = vec![rule(vec![cond(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Ne,
            libc::AF_UNIX as u64,
        )?])?];
        for (mask, bad_val) in [(0xf, 0u64), (0xe, 2u64), (0xc, 4u64), (0x8, 8u64)] {
            socketpair_deny.push(rule(vec![cond(
                1,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::MaskedEq(mask),
                bad_val,
            )?])?);
        }
        rules.insert(libc::SYS_socketpair, socketpair_deny);
        rules.insert(
            libc::SYS_sendto,
            vec![rule(vec![cond(
                4,
                SeccompCmpArgLen::Qword,
                SeccompCmpOp::Ne,
                0,
            )?])?],
        );

        add_common_conditional_rules(&mut rules)?;

        let bad_signal_targets = vec![
            rule(vec![cond(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, 1)?])?,
            rule(vec![cond(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Eq,
                u64::from(parent_pid),
            )?])?,
            rule(vec![cond(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Ge,
                0x8000_0000,
            )?])?,
        ];
        rules.insert(libc::SYS_kill, bad_signal_targets.clone());
        rules.insert(libc::SYS_tgkill, bad_signal_targets);

        rules.insert(
            libc::SYS_prlimit64,
            vec![rule(vec![cond(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Ne,
                0,
            )?])?],
        );

        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EPERM as u32),
            arch,
        )
        .map_err(|e| format!("seccomp(command): {e}"))?;
        filter
            .try_into()
            .map_err(|e| format!("seccomp(command bpf): {e}"))
    }

    fn apply_command_seccomp(
        parent_pid: u32,
        allow_loopback: bool,
        allow_bind: bool,
    ) -> Result<(), String> {
        let arch = target_arch()?;
        let prog = build_command_seccomp_bpf(arch, parent_pid, allow_loopback, allow_bind)?;

        #[cfg(target_arch = "x86_64")]
        apply_x32_kill_filter()?;
        apply_clone3_enosys_filter(arch)?;
        seccompiler::apply_filter(&prog).map_err(|e| format!("seccomp(command apply): {e}"))
    }

    fn build_compile_landlock_ruleset(
        executable: &Path,
        work_dir: &Path,
        library: Option<&Path>,
        read_files: &[&Path],
    ) -> Result<RulesetCreated, String> {
        let mut ruleset = create_ruleset_v3_to_v6(false)?;
        for sys in ["/usr", "/lib", "/lib64", "/etc/ld.so.cache"] {
            ruleset = allow_path(ruleset, Path::new(sys), SYSTEM_READ)?;
        }
        ruleset = allow_path(ruleset, executable, AccessFs::Execute | AccessFs::ReadFile)?;
        if let Some(lib_dir) = library {
            ruleset = allow_path(ruleset, lib_dir, AccessFs::ReadFile | AccessFs::ReadDir)?;
        }
        for &rf in read_files {
            ruleset = allow_path(ruleset, rf, AccessFs::ReadFile | AccessFs::ReadDir)?;
        }
        ruleset = allow_path(ruleset, work_dir, COMPILE_OWN)?;
        allow_path(
            ruleset,
            Path::new("/dev/null"),
            AccessFs::ReadFile | AccessFs::WriteFile,
        )
    }

    pub(super) fn confine_compile_child_linux(
        executable: &Path,
        work_dir: &Path,
        library: Option<&Path>,
        read_files: &[&Path],
    ) -> Result<(), String> {
        rustix::thread::set_no_new_privs(true).map_err(|e| format!("no_new_privs: {e}"))?;

        let ruleset = build_compile_landlock_ruleset(executable, work_dir, library, read_files)?;
        finish_landlock(ruleset)?;
        apply_compile_seccomp()
    }

    fn build_sandbox_net_seccomp_bpf(
        arch: TargetArch,
        self_pid: u64,
    ) -> Result<BpfProgram, String> {
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
        for &nr in REFUSED_SYSCALLS {
            if matches!(
                nr,
                libc::SYS_socket
                    | libc::SYS_socketpair
                    | libc::SYS_connect
                    | libc::SYS_bind
                    | libc::SYS_sendto
                    | libc::SYS_sendmsg
                    | libc::SYS_sendmmsg
            ) {
                continue;
            }
            rules.insert(nr, Vec::new());
        }
        add_common_conditional_rules(&mut rules)?;
        let non_self = vec![rule(vec![cond(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Ne,
            self_pid,
        )?])?];
        rules.insert(libc::SYS_kill, non_self.clone());
        rules.insert(libc::SYS_tgkill, non_self);
        rules.insert(
            libc::SYS_prlimit64,
            vec![rule(vec![
                cond(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, 0)?,
                cond(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, self_pid)?,
            ])?],
        );
        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EPERM as u32),
            arch,
        )
        .map_err(|e| format!("seccomp(sandbox): {e}"))?;
        filter
            .try_into()
            .map_err(|e| format!("seccomp(sandbox bpf): {e}"))
    }

    fn apply_sandbox_net_seccomp() -> Result<(), String> {
        let arch = target_arch()?;
        let self_pid = u64::from(std::process::id());
        let prog = build_sandbox_net_seccomp_bpf(arch, self_pid)?;
        #[cfg(target_arch = "x86_64")]
        apply_x32_kill_filter()?;
        apply_clone3_enosys_filter(arch)?;
        seccompiler::apply_filter(&prog).map_err(|e| format!("seccomp(sandbox apply): {e}"))
    }

    fn build_sandbox_landlock_ruleset(
        executable: &Path,
        root_dir: Option<&Path>,
        read_only: bool,
        allow_network: bool,
        library: Option<&Path>,
        read_files: &[&Path],
    ) -> Result<RulesetCreated, String> {
        let mut ruleset = if allow_network {
            Ruleset::default()
                .set_compatibility(CompatLevel::HardRequirement)
                .handle_access(AccessFs::from_all(ABI::V3))
                .and_then(Ruleset::create)
                .map_err(|e| format!("landlock_create_ruleset(v3 probe): {e}"))?;
            Ruleset::default()
                .handle_access(AccessFs::from_all(ABI::V6))
                .map_err(|e| format!("landlock handle_access(fs): {e}"))?
                .handle_access(BitFlags::from(AccessNet::BindTcp))
                .map_err(|e| format!("landlock handle_access(bind_tcp): {e}"))?
                .scope(Scope::from_all(ABI::V6))
                .map_err(|e| format!("landlock scope(v6): {e}"))?
                .create()
                .map_err(|e| format!("landlock_create_ruleset: {e}"))?
        } else {
            create_ruleset_v3_to_v6(false)?
        };

        for sys in ["/usr", "/lib", "/lib64", "/etc/ld.so.cache"] {
            ruleset = allow_path(ruleset, Path::new(sys), SYSTEM_READ)?;
        }
        if allow_network {
            for net_cfg in [
                "/etc/resolv.conf",
                "/etc/hosts",
                "/etc/nsswitch.conf",
                "/etc/ssl",
                "/etc/ca-certificates",
            ] {
                ruleset = allow_path(
                    ruleset,
                    Path::new(net_cfg),
                    AccessFs::ReadFile | AccessFs::ReadDir,
                )?;
            }
        }
        ruleset = allow_path(ruleset, executable, AccessFs::Execute | AccessFs::ReadFile)?;
        if let Some(lib_dir) = library {
            ruleset = allow_path(ruleset, lib_dir, AccessFs::ReadFile | AccessFs::ReadDir)?;
        }
        for &rf in read_files {
            ruleset = allow_path(ruleset, rf, BitFlags::from(AccessFs::ReadFile))?;
        }
        if let Some(root) = root_dir {
            let rights = if read_only {
                AccessFs::ReadFile | AccessFs::ReadDir
            } else {
                COMMAND_OWN
            };
            ruleset = allow_path(ruleset, root, rights)?;
        }
        ruleset = allow_path(
            ruleset,
            Path::new("/dev/null"),
            AccessFs::ReadFile | AccessFs::WriteFile,
        )?;
        allow_path(
            ruleset,
            Path::new("/dev/urandom"),
            BitFlags::from(AccessFs::ReadFile),
        )
    }

    pub(super) fn confine_sandbox_child_linux(
        executable: &Path,
        root_dir: Option<&Path>,
        read_only: bool,
        allow_network: bool,
        library: Option<&Path>,
        read_files: &[&Path],
    ) -> Result<(), String> {
        rustix::thread::set_no_new_privs(true).map_err(|e| format!("no_new_privs: {e}"))?;

        let ruleset = build_sandbox_landlock_ruleset(
            executable,
            root_dir,
            read_only,
            allow_network,
            library,
            read_files,
        )?;
        finish_landlock(ruleset)?;
        if allow_network {
            apply_sandbox_net_seccomp()
        } else {
            apply_compile_seccomp()
        }
    }

    fn extract_local_bin_dir(executable: &Path) -> Option<std::path::PathBuf> {
        let s = executable.to_str()?;
        let marker = "/.local/bin/";
        let idx = s.find(marker)?;
        let tail = &s[idx + marker.len()..];
        if tail.contains('/') {
            return None;
        }
        Some(std::path::PathBuf::from(&s[..idx + marker.len() - 1]))
    }

    fn build_command_landlock_ruleset(
        executable: &Path,
        work_dir: &Path,
        tmp_dir: &Path,
        allow_loopback: bool,
        loopback_ports_filter: Option<&[u16]>,
        paths: &[super::CommandPath],
    ) -> Result<(RulesetCreated, bool), String> {
        let mut loopback_ports = if allow_loopback {
            collect_loopback_listen_ports()
        } else {
            Vec::new()
        };
        if let Some(allowed) = loopback_ports_filter {
            loopback_ports.retain(|p| allowed.contains(p));
        }

        let allow_bind = allow_loopback && loopback_ports_filter.is_none();
        let mut ruleset = create_ruleset_v3_to_v6(allow_loopback)?;
        if allow_bind {
            ruleset = ruleset
                .add_rule(NetPort::new(0, AccessNet::BindTcp))
                .map_err(|e| format!("landlock net_port(0, bind): {e}"))?;
        }
        for port in loopback_ports {
            ruleset = ruleset
                .add_rule(NetPort::new(port, AccessNet::ConnectTcp))
                .map_err(|e| format!("landlock net_port({port}): {e}"))?;
        }
        for sys in ["/usr", "/bin", "/lib", "/lib64", "/opt/homebrew"] {
            ruleset = allow_path(ruleset, Path::new(sys), SYSTEM_READ)?;
        }
        if let Some(local_bin) = extract_local_bin_dir(executable) {
            ruleset = allow_path(ruleset, &local_bin, SYSTEM_READ)?;
        }
        ruleset = allow_path(
            ruleset,
            Path::new("/etc/ld.so.cache"),
            BitFlags::from(AccessFs::ReadFile),
        )?;
        ruleset = allow_path(ruleset, executable, AccessFs::Execute | AccessFs::ReadFile)?;
        ruleset = allow_path(ruleset, work_dir, COMMAND_OWN)?;
        ruleset = allow_path(ruleset, tmp_dir, COMMAND_OWN)?;
        for allowed in paths {
            let file =
                PathFd::new(&allowed.path).map_err(|_| "could not open path grant".to_owned())?;
            let stat =
                rustix::fs::fstat(&file).map_err(|_| "could not stat path grant".to_owned())?;
            if i128::from(stat.st_dev) != allowed.device || i128::from(stat.st_ino) != allowed.inode
            {
                return Err("path grant changed before confinement".to_owned());
            }
            let mut access = if allowed.writable {
                COMMAND_OWN
            } else {
                AccessFs::ReadDir | AccessFs::ReadFile
            };
            if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Directory
            {
                access &= FILE_ONLY_MASK;
            }
            ruleset = ruleset
                .add_rule(PathBeneath::new(file, access))
                .map_err(|error| format!("path grant: {error}"))?;
        }
        ruleset = allow_path(
            ruleset,
            Path::new("/dev/null"),
            AccessFs::ReadFile | AccessFs::WriteFile,
        )?;
        ruleset = allow_path(
            ruleset,
            Path::new("/dev/urandom"),
            BitFlags::from(AccessFs::ReadFile),
        )?;
        Ok((ruleset, allow_bind))
    }

    pub(super) fn confine_command_child_linux(
        executable: &Path,
        work_dir: &Path,
        tmp_dir: &Path,
        parent_pid: u32,
        allow_loopback: bool,
        loopback_ports_filter: Option<&[u16]>,
        paths: &[super::CommandPath],
    ) -> Result<(), String> {
        rustix::thread::set_no_new_privs(true).map_err(|e| format!("no_new_privs: {e}"))?;

        let (ruleset, allow_bind) = build_command_landlock_ruleset(
            executable,
            work_dir,
            tmp_dir,
            allow_loopback,
            loopback_ports_filter,
            paths,
        )?;
        finish_landlock(ruleset)?;
        apply_command_seccomp(parent_pid, allow_loopback, allow_bind)
    }

    #[cfg(test)]
    mod tests {
        use std::net::TcpListener;
        use std::os::unix::fs::MetadataExt;
        use std::path::Path;

        use super::*;

        #[test]
        fn linux_seccomp_bpf_builders_compile_for_every_profile() {
            let arch = target_arch().expect("supported linux arch");
            let pid = u64::from(std::process::id());
            #[cfg(target_arch = "x86_64")]
            assert_eq!(build_x32_kill_bpf().len(), 4);
            assert!(
                !build_clone3_enosys_bpf(arch)
                    .expect("clone3 bpf")
                    .is_empty()
            );
            assert!(
                !build_compile_seccomp_bpf(arch, pid)
                    .expect("compile bpf")
                    .is_empty()
            );
            assert!(
                !build_sandbox_net_seccomp_bpf(arch, pid)
                    .expect("sandbox net bpf")
                    .is_empty()
            );
            for (loopback, bind) in [(false, false), (true, false), (true, true)] {
                let prog = build_command_seccomp_bpf(arch, std::process::id(), loopback, bind)
                    .expect("command bpf");
                assert!(!prog.is_empty());
            }
        }

        #[test]
        fn linux_extract_local_bin_dir_and_loopback_port_discovery() {
            assert_eq!(
                extract_local_bin_dir(Path::new("/home/u/.local/bin/tool")),
                Some(std::path::PathBuf::from("/home/u/.local/bin"))
            );
            assert_eq!(
                extract_local_bin_dir(Path::new("/home/u/.local/bin/sub/tool")),
                None
            );
            assert_eq!(extract_local_bin_dir(Path::new("/usr/bin/env")), None);

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let port = listener.local_addr().expect("local addr").port();
            let ports = collect_loopback_listen_ports();
            assert!(ports.contains(&port), "port {port} missing from {ports:?}");
            drop(listener);
        }

        #[test]
        fn linux_landlock_ruleset_builders_enforce_grants_and_identity_checks() {
            if !can_confine_linux() {
                return;
            }
            let dir = std::env::temp_dir().join(format!("mo-confine-ll-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let work = dir.join("work");
            let tmp = dir.join("tmp");
            let lib = dir.join("lib");
            std::fs::create_dir_all(&work).expect("work");
            std::fs::create_dir_all(&tmp).expect("tmp");
            std::fs::create_dir_all(&lib).expect("lib");
            let extra_file = dir.join("grant.txt");
            std::fs::write(&extra_file, b"ok").expect("write grant");
            let exe = std::env::current_exe().expect("current exe");
            let file_meta = std::fs::metadata(&extra_file).expect("meta");
            let dir_meta = std::fs::metadata(&lib).expect("dir meta");

            let _ = build_compile_landlock_ruleset(&exe, &work, Some(&lib), &[&extra_file])
                .expect("compile ruleset");
            let _ = build_sandbox_landlock_ruleset(
                &exe,
                Some(&work),
                true,
                false,
                Some(&lib),
                &[&extra_file],
            )
            .expect("sandbox ro ruleset");
            let _ = build_sandbox_landlock_ruleset(
                &exe,
                Some(&work),
                false,
                true,
                None,
                &[&extra_file],
            )
            .expect("sandbox rw+net ruleset");

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let port = listener.local_addr().expect("local addr").port();
            let valid_grants = vec![
                super::super::CommandPath {
                    path: extra_file.clone(),
                    device: i128::from(file_meta.dev()),
                    inode: i128::from(file_meta.ino()),
                    writable: false,
                },
                super::super::CommandPath {
                    path: lib.clone(),
                    device: i128::from(dir_meta.dev()),
                    inode: i128::from(dir_meta.ino()),
                    writable: true,
                },
            ];
            let (_, allow_bind) =
                build_command_landlock_ruleset(&exe, &work, &tmp, true, None, &valid_grants)
                    .expect("command loopback unnarrowed");
            assert!(allow_bind);

            let (_, allow_bind_filtered) = build_command_landlock_ruleset(
                &exe,
                &work,
                &tmp,
                true,
                Some(&[port]),
                &valid_grants,
            )
            .expect("command loopback port-filtered");
            assert!(!allow_bind_filtered);

            let mismatched = vec![super::super::CommandPath {
                path: extra_file.clone(),
                device: i128::from(file_meta.dev()),
                inode: i128::from(file_meta.ino()).wrapping_add(1),
                writable: false,
            }];
            let res = build_command_landlock_ruleset(&exe, &work, &tmp, false, None, &mismatched);
            assert!(res.is_err(), "changed inode must be rejected");
            if let Err(err) = res {
                assert!(err.contains("path grant changed"), "{err}");
            }

            let missing = vec![super::super::CommandPath {
                path: dir.join("missing-grant.txt"),
                device: 0,
                inode: 0,
                writable: false,
            }];
            let res = build_command_landlock_ruleset(&exe, &work, &tmp, false, None, &missing);
            assert!(res.is_err(), "missing grant must be rejected");
            if let Err(err) = res {
                assert!(err.contains("could not open path grant"), "{err}");
            }

            drop(listener);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::*;

    #[test]
    fn exec_deadline_roundtrip_and_rejects_invalid_inputs() {
        let d = ExecDeadline::after(Duration::from_secs(60)).expect("deadline");
        assert!(d.remaining().is_some());
        let encoded = OsString::from(d.argument());
        let parsed = ExecDeadline::parse(&encoded).expect("parse valid deadline");
        assert_eq!(parsed.argument(), d.argument());

        for bad in ["", "abc:1", "1:abc", "-1:0", "1:-5", "1:1000000000", "123"] {
            assert!(
                ExecDeadline::parse(&OsString::from(bad)).is_none(),
                "expected invalid deadline: {bad}"
            );
        }
    }

    #[test]
    fn trampoline_dispatch_rejects_malformed_arguments_cleanly() {
        assert!(
            maybe_run_command_trampoline([OsString::from("mo"), OsString::from("run")]).is_none()
        );

        let cases: &[&[&str]] = &[
            &["--exec-deadline", "bad"],
            &["--loopback-ports", ""],
            &["--loopback-ports", "0"],
            &["--loopback-ports", "notaport"],
            &["--workspace-path", "/tmp"],
            &["--read-path", "/tmp", "baddev", "1"],
            &["--unknown-flag"],
            &[
                "--confine",
                "--no-confine",
                "--allow-loopback",
                "--",
                "arg1",
            ],
            &[
                "--dev",
                "999999999",
                "--ino",
                "999999999",
                "--workdir",
                "/tmp",
                "--tmpdir",
                "/tmp",
                "--cpu",
                "5",
                "--mem",
                "1048576",
                "--ppid",
                "1",
                "--exe",
                "/bin/true",
            ],
        ];
        for args in cases {
            let mut full = vec![
                OsString::from("mo"),
                OsString::from(INTERNAL_COMMAND_TRAMPOLINE_ARG),
            ];
            full.extend(args.iter().map(OsString::from));
            let code = maybe_run_command_trampoline(full).expect("trampoline handled");
            assert_eq!(code, ExitCode::from(1), "case {args:?}");
        }

        let mut too_many = vec![
            OsString::from("mo"),
            OsString::from(INTERNAL_COMMAND_TRAMPOLINE_ARG),
        ];
        for _ in 0..=mo_def::limits::MO_LIMIT_COMMAND_EXTRA_PATHS {
            too_many.extend([
                OsString::from("--read-path"),
                OsString::from("/tmp"),
                OsString::from("1"),
                OsString::from("2"),
            ]);
        }
        assert_eq!(
            maybe_run_command_trampoline(too_many),
            Some(ExitCode::from(1))
        );

        let (a, mut b) = UnixStream::pair().expect("socketpair");
        write_exec_failure(&a, "test failure");
        drop(a);
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut b, &mut buf).expect("read status");
        assert_eq!(buf, "test failure");
    }
}
