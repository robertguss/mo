use std::collections::BTreeSet;
use std::fmt::Write;
use std::fs;
use std::path::Path;

#[cfg(target_os = "macos")]
pub(super) const EXECUTABLE: &str = "/usr/bin/sandbox-exec";

pub(super) enum Network<'a> {
    Denied,
    Outbound,
    Loopback(&'a [u16]),
}

fn quote(path: &Path) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| "Seatbelt paths must be valid UTF-8".to_owned())?;
    if raw.chars().any(char::is_control) {
        return Err("Seatbelt paths cannot contain control characters".to_owned());
    }
    let mut escaped = String::from("\"");
    for ch in raw.chars() {
        if matches!(ch, '"' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push('"');
    Ok(escaped)
}

fn path_clause(path: &Path) -> Result<String, String> {
    quote(path)?;
    let path = fs::canonicalize(path)
        .map_err(|err| format!("resolve Seatbelt path {}: {err}", path.display()))?;
    let filter = if path.is_dir() { "subpath" } else { "literal" };
    Ok(format!("({filter} {})", quote(&path)?))
}

pub(super) fn profile<'a>(
    read: impl IntoIterator<Item = &'a Path>,
    write: impl IntoIterator<Item = &'a Path>,
    network: Network<'_>,
) -> Result<String, String> {
    let mut policy = String::from("(version 1)\n(deny default)\n");
    policy.push_str("(allow process-exec process-fork)\n(allow signal (target same-sandbox))\n");
    policy.push_str("(allow process-info* (target same-sandbox))\n(allow sysctl-read)\n");
    policy.push_str("(allow file-read-metadata)\n");
    for path in [
        "/System",
        "/usr/lib",
        "/usr/bin",
        "/bin",
        "/usr/share",
        "/dev/random",
        "/dev/urandom",
        "/dev/null",
    ] {
        #[cfg(target_os = "macos")]
        if !Path::new(path).exists() {
            continue;
        }
        let path = Path::new(path);
        let filter = if path.is_dir() { "subpath" } else { "literal" };
        let _ = writeln!(policy, "(allow file-read* ({filter} {}))", quote(path)?);
    }
    policy.push_str("(allow file-write-data (literal \"/dev/null\"))\n");
    let mut reads = BTreeSet::new();
    for path in read {
        reads.insert(path_clause(path)?);
    }
    let mut writes = BTreeSet::new();
    for path in write {
        let clause = path_clause(path)?;
        reads.insert(clause.clone());
        writes.insert(clause);
    }
    for clause in reads {
        let _ = writeln!(policy, "(allow file-read* {clause})");
    }
    for clause in writes {
        let _ = writeln!(policy, "(allow file-write* {clause})");
    }
    match network {
        Network::Denied => {}
        Network::Outbound => {
            policy.push_str("(allow network-outbound)\n");
            for name in [
                "com.apple.SystemConfiguration.DNSConfiguration",
                "com.apple.SystemConfiguration.configd",
                "com.apple.networkd",
            ] {
                let _ = writeln!(policy, "(allow mach-lookup (global-name \"{name}\"))");
            }
        }

        Network::Loopback(ports) => {
            for port in ports.iter().copied().collect::<BTreeSet<_>>() {
                if port == 0 {
                    return Err("Seatbelt loopback port must be nonzero".into());
                }
                let _ = writeln!(
                    policy,
                    "(allow network-outbound (remote ip \"localhost:{port}\"))"
                );
            }
        }
    }
    Ok(policy)
}

fn listening_loopback_ports(table: &str, allowed: Option<&[u16]>) -> Vec<u16> {
    table
        .lines()
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            let protocol = columns.next()?;
            let local = columns.nth(2)?;
            let peer = columns.next()?;
            let state = columns.next()?;
            if !matches!(protocol, "tcp4" | "tcp6" | "tcp46") || peer != "*.*" || state != "LISTEN"
            {
                return None;
            }
            let (address, port) = local.rsplit_once('.')?;
            let ip: std::net::IpAddr = address.parse().ok()?;
            let port = port.parse().ok()?;
            (ip.to_canonical().is_loopback()
                && port != 0
                && allowed.is_none_or(|ports| ports.contains(&port)))
            .then_some(port)
        })
        .collect()
}

#[cfg(target_os = "macos")]
pub(super) fn loopback_ports(allowed: Option<&[u16]>) -> Result<Vec<u16>, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let limit = mo_def::limits::MO_LIMIT_COMMAND_OUTPUT_BYTES;
    let mut child = Command::new("/usr/sbin/netstat")
        .args(["-an", "-p", "tcp"])
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("read loopback listeners: {err}"))?;
    let mut table = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("netstat stdout is piped")
        .take(limit + 1)
        .read_to_end(&mut table);
    if read.is_err() || table.len() as u64 > limit {
        let _ = child.kill();
        let _ = child.wait();
        return Err("could not read loopback listeners within the output limit".into());
    }
    if !child.wait().map_err(|err| err.to_string())?.success() {
        return Err("could not list listening TCP sockets".into());
    }
    let data = std::str::from_utf8(&table).map_err(|err| err.to_string())?;
    Ok(listening_loopback_ports(data, allowed))
}

#[cfg(target_os = "macos")]
pub(super) fn available() -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(EXECUTABLE)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(target_os = "macos")]
pub(super) fn wrap(executable: &Path, profile: &str) -> Result<std::process::Command, String> {
    if !available() {
        return Err("Seatbelt executable is unavailable".into());
    }
    let mut command = std::process::Command::new(EXECUTABLE);
    command.args(["-p", profile]).arg(executable);
    Ok(command)
}

#[cfg(target_os = "macos")]
pub(super) fn reexec(executable: &Path, profile: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let mut options = true;
    let args = std::env::args_os().skip(1).filter(|arg| {
        if arg == "--" {
            options = false;
        }
        !options || arg != "--confine-child"
    });
    let error = wrap(executable, profile)?.args(args).exec();
    Err(format!("could not start Seatbelt: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_table_requires_bound_loopback_tcp_and_respects_the_filter() {
        let table = "tcp4 0 0 127.0.0.1.8000 *.* LISTEN\n\
            tcp6 0 0 ::1.9000 *.* LISTEN\n\
            tcp4 0 0 *.7000 *.* LISTEN\n\
            tcp4 0 0 192.0.2.1.6000 *.* LISTEN\n\
            tcp4 0 0 127.0.0.1.5000 127.0.0.1.5001 ESTABLISHED";
        assert_eq!(listening_loopback_ports(table, None), [8000, 9000]);
        assert_eq!(listening_loopback_ports(table, Some(&[9000, 7000])), [9000]);
    }

    #[test]
    fn profiles_use_only_canonical_escaped_grants_and_requested_ports() {
        let root = std::env::temp_dir().join(format!("mo-seatbelt-{}-\\\"", std::process::id()));
        fs::create_dir(&root).unwrap();
        let link = root.with_extension("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();
        let quoted = quote(&canonical).unwrap();
        let read_only = profile([link.as_path()], [], Network::Denied).unwrap();
        assert!(read_only.contains(&format!("(allow file-read* (subpath {quoted}))")));
        assert!(!read_only.contains("(allow file-write*"));
        assert!(!read_only.contains("(allow network-outbound"));
        let writable = profile(
            [],
            [link.as_path()],
            Network::Loopback(&[12345, 12346, 12345]),
        )
        .unwrap();
        assert!(writable.contains(&format!("(allow file-write* (subpath {quoted}))")));
        assert_eq!(writable.matches("localhost:12345").count(), 1);
        assert!(writable.contains("localhost:12346"));
        assert!(!writable.contains("localhost:*"));
        assert!(
            profile([], [], Network::Outbound)
                .unwrap()
                .contains("(allow network-outbound)")
        );
        assert!(
            !profile([], [], Network::Loopback(&[]))
                .unwrap()
                .contains("network-outbound")
        );
        assert!(profile([], [], Network::Loopback(&[0])).is_err());
        assert_eq!(quote(Path::new("/foo\"\\bar")).unwrap(), r#""/foo\"\\bar""#);
        assert!(quote(Path::new("/foo\0bar")).is_err());
        assert!(quote(Path::new("/foo\nbar")).is_err());
        fs::remove_file(link).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
