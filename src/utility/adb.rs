use super::{error::CliError, port::PortMapping};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static ADB_PATH: OnceLock<PathBuf> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbMdnsService {
    pub instance: String,
    pub service_type: String,
    pub address: Ipv4Addr,
    pub port: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairResult {
    pub guid: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DeviceWaitResult {
    Connected(String),
    NotReady { serial: String, state: String },
    NotFound,
}

fn adb_filename() -> &'static str {
    if cfg!(windows) { "adb.exe" } else { "adb" }
}

fn find_in_path() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .ok()
            .map(|v| {
                v.split(';')
                    .map(|e| e.trim().to_ascii_lowercase())
                    .filter(|e| !e.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![".com".into(), ".exe".into(), ".bat".into(), ".cmd".into()])
    } else {
        vec![String::new()]
    };

    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in &extensions {
            let candidate = if cfg!(windows) {
                dir.join(format!("adb{}", ext))
            } else {
                dir.join("adb")
            };
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn resolve_adb_path(explicit: Option<&Path>) -> Result<PathBuf, CliError> {
    let raw = match explicit {
        Some(path) => path.to_path_buf(),
        None => match std::env::var_os("ADB").filter(|v| !v.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => return find_in_path().ok_or(CliError::AdbNotFound),
        },
    };

    let candidate = if raw.is_dir() {
        raw.join(adb_filename())
    } else if cfg!(windows) && raw.extension().is_none() {
        let with_exe = raw.with_extension("exe");
        if with_exe.is_file() { with_exe } else { raw }
    } else {
        raw
    };

    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(CliError::AdbNotFound)
    }
}

/// Resolves and stores the adb executable used by all commands.
/// Priority: --adb argument, ADB environment variable, then PATH.
pub fn init_adb_path(explicit: Option<&Path>) -> Result<(), CliError> {
    let path = resolve_adb_path(explicit)?;
    let _ = ADB_PATH.set(path);
    Ok(())
}

pub fn adb_path() -> PathBuf {
    ADB_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from(adb_filename()))
}

fn adb_command() -> Command {
    Command::new(adb_path())
}

pub fn combine_output(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{stdout} {stderr}"),
        (false, true) => stdout,
        (true, false) => stderr,
        (true, true) => String::new(),
    }
}

pub fn adb_ensure_running() -> Result<(), CliError> {
    let adb = adb_path();
    eprintln!("Using ADB: {}", adb.display());
    crate::debug_println(&format!("Checking ADB executable at {}", adb.display()));

    // Check if ADB exists and works
    let output = adb_command()
        .arg("version")
        .output()
        .map_err(|_| CliError::AdbNotFound)?;
    if !output.status.success() {
        return Err(CliError::AdbNotFound);
    }
    let version_info = combine_output(&output);
    crate::debug_println(&format!(
        "ADB version: {}",
        version_info.replace(['\r', '\n'], " | ")
    ));

    crate::debug_println("Starting ADB server");
    let output = adb_command()
        .arg("start-server")
        .output()
        .map_err(CliError::AdbServerError)?;
    if !output.status.success() {
        return Err(CliError::AdbServerError(std::io::Error::other(format!(
            "Failed to start ADB server. {}",
            combine_output(&output)
        ))));
    }

    Ok(())
}

/// Returns the services currently cached by the ADB server's own mDNS discovery.
/// The output format of `adb mdns services` is:
/// `<instance> <service_type> <ipv4>:<port>`
pub fn adb_mdns_services() -> Result<Vec<AdbMdnsService>, CliError> {
    let output = adb_command()
        .arg("mdns")
        .arg("services")
        .output()
        .map_err(CliError::AdbServerError)?;
    if !output.status.success() {
        return Err(CliError::AdbServerError(std::io::Error::other(format!(
            "Failed to list ADB mDNS services. {}",
            combine_output(&output)
        ))));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_mdns_services(&stdout))
}

fn normalize_service_type(service_type: &str) -> String {
    service_type
        .trim_end_matches('.')
        .trim_end_matches(".local")
        .trim_end_matches('.')
        .to_string()
}

fn parse_mdns_services(text: &str) -> Vec<AdbMdnsService> {
    text.lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 3 {
                return None;
            }
            let addr_port = parts[parts.len() - 1];
            let service_type = parts[parts.len() - 2];
            if !service_type.starts_with('_') {
                return None;
            }
            let instance = parts[..parts.len() - 2].join(" ");
            let (addr, port) = addr_port.rsplit_once(':')?;
            let address: Ipv4Addr = addr.parse().ok()?;
            let port: u16 = port.parse().ok()?;
            if port == 0 {
                return None;
            }
            Some(AdbMdnsService {
                instance,
                service_type: normalize_service_type(service_type),
                address,
                port,
            })
        })
        .collect()
}

fn parse_device_states(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty()
                || line.starts_with('*')
                || line.starts_with("List of devices")
                || line.starts_with("adb server")
            {
                return None;
            }
            let mut parts = line.split_whitespace();
            let serial = parts.next()?;
            let state = parts.next()?;
            Some((serial.to_string(), state.to_string()))
        })
        .collect()
}

pub fn adb_device_states() -> Result<Vec<(String, String)>, CliError> {
    let output = adb_command()
        .arg("devices")
        .output()
        .map_err(CliError::AdbServerError)?;

    if !output.status.success() {
        return Err(CliError::AdbServerError(std::io::Error::other(format!(
            "Failed to list devices. {}",
            combine_output(&output)
        ))));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_device_states(&stdout))
}

pub fn adb_list_devices() -> Result<Vec<String>, CliError> {
    Ok(adb_device_states()?
        .into_iter()
        .filter(|(_, state)| state == "device")
        .map(|(serial, _)| serial)
        .collect())
}

/// Returns true when the ADB serial belongs to the given wireless debugging GUID,
/// e.g. serial `adb-XXXX-abc123._adb-tls-connect._tcp` for guid `adb-XXXX-abc123`.
pub fn serial_matches_guid(serial: &str, guid: &str) -> bool {
    serial
        .get(..guid.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(guid))
        && serial
            .as_bytes()
            .get(guid.len())
            .is_none_or(|&byte| byte == b'.')
}

/// Polls `adb devices` until a matching serial reaches the `device` state.
pub fn adb_wait_for_device<F>(matches: F, timeout: Duration) -> Result<DeviceWaitResult, CliError>
where
    F: Fn(&str) -> bool,
{
    crate::debug_println(&format!(
        "Waiting up to {:.1}s for an ADB device to become ready",
        timeout.as_secs_f64()
    ));
    let deadline = Instant::now() + timeout;
    let mut last_not_ready: Option<(String, String)> = None;
    let mut last_logged: Option<String> = None;

    loop {
        for (serial, state) in adb_device_states()? {
            if !matches(&serial) {
                continue;
            }
            if state == "device" {
                return Ok(DeviceWaitResult::Connected(serial));
            }
            if last_logged.as_deref() != Some(serial.as_str()) {
                crate::debug_println(&format!("Device {serial} is currently {state}"));
                last_logged = Some(serial.clone());
            }
            last_not_ready = Some((serial, state));
        }

        if Instant::now() >= deadline {
            return Ok(match last_not_ready {
                Some((serial, state)) => DeviceWaitResult::NotReady { serial, state },
                None => DeviceWaitResult::NotFound,
            });
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn adb_reverse_port(device_name: &str, mapping: &PortMapping) -> Result<(), CliError> {
    crate::debug_println(&format!(
        "Running '{} -s {} reverse tcp:{} tcp:{}'",
        adb_path().display(),
        device_name,
        mapping.device_port,
        mapping.host_port
    ));
    let output = adb_command()
        .arg("-s")
        .arg(device_name)
        .arg("reverse")
        .arg(format!("tcp:{}", mapping.device_port))
        .arg(format!("tcp:{}", mapping.host_port))
        .output()
        .map_err(CliError::AdbServerError)?;

    if !output.status.success() {
        return Err(CliError::AdbServerError(std::io::Error::other(format!(
            "Failed to reverse port {}:{}. {}",
            mapping.device_port,
            mapping.host_port,
            combine_output(&output)
        ))));
    }

    Ok(())
}

fn parse_pair_guid(text: &str) -> Option<String> {
    let start = text.find("[guid=")? + "[guid=".len();
    let rest = &text[start..];
    let end = rest.find(']')?;
    let guid = rest[..end].trim();
    if guid.is_empty() {
        None
    } else {
        Some(guid.to_string())
    }
}

pub fn adb_pair_device(
    address: Ipv4Addr,
    pairing_port: u16,
    password: &str,
) -> Result<PairResult, CliError> {
    let pair_target = format!("{}:{}", address, pairing_port);
    crate::debug_println(&format!(
        "Running '{} pair {} {}'",
        adb_path().display(),
        pair_target,
        password
    ));
    let output = adb_command()
        .arg("pair")
        .arg(&pair_target)
        .arg(password)
        .output()
        .map_err(CliError::AdbServerError)?;
    let pair_output = combine_output(&output);
    crate::debug_println(&format!("adb pair output: {}", pair_output));
    if !output.status.success() || !pair_output.to_lowercase().contains("successfully paired") {
        return Err(CliError::AdbServerError(std::io::Error::other(format!(
            "Failed to pair with device at {}. {}",
            pair_target, pair_output
        ))));
    }

    Ok(PairResult {
        guid: parse_pair_guid(&pair_output),
    })
}

pub fn adb_connect_device(address: Ipv4Addr, debugging_port: u16) -> Result<(), CliError> {
    let connect_target = format!("{}:{}", address, debugging_port);
    crate::debug_println(&format!(
        "Running '{} connect {}'",
        adb_path().display(),
        connect_target
    ));
    let output = adb_command()
        .arg("connect")
        .arg(&connect_target)
        .output()
        .map_err(CliError::AdbServerError)?;
    let connect_output = combine_output(&output);
    crate::debug_println(&format!("adb connect output: {}", connect_output));
    let lower = connect_output.to_lowercase();
    // adb connect returns exit code 0 even when it cannot connect, so validate its output too.
    if !output.status.success()
        || lower.contains("cannot connect")
        || lower.contains("failed to connect")
        || lower.contains("unable to connect")
        || lower.contains("failed to authenticate")
        || !lower.contains("connected to")
    {
        return Err(CliError::AdbServerError(std::io::Error::other(format!(
            "Failed to connect to device at {}. {}",
            connect_target, connect_output
        ))));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_mdns_services() {
        let output = "List of discovered mdns services\n\
studio-abc123def4\t_adb-tls-pairing._tcp\t192.168.1.23:41234\n\
adb-R5CT123-abcDEF\t_adb-tls-connect._tcp.local.\t192.168.1.23:39876\n\
adb-other\t_adb._tcp\t192.168.1.40:5555\n";
        let services = parse_mdns_services(output);
        assert_eq!(services.len(), 3);
        assert_eq!(services[0].instance, "studio-abc123def4");
        assert_eq!(services[0].service_type, "_adb-tls-pairing._tcp");
        assert_eq!(services[0].address, Ipv4Addr::new(192, 168, 1, 23));
        assert_eq!(services[0].port, 41234);
        assert_eq!(services[1].service_type, "_adb-tls-connect._tcp");
    }

    #[test]
    fn parses_pair_guid() {
        assert_eq!(
            parse_pair_guid("Successfully paired to 192.168.1.23:41234 [guid=adb-R5CT123-abcDEF]"),
            Some("adb-R5CT123-abcDEF".to_string())
        );
        assert_eq!(parse_pair_guid("unexpected output"), None);
    }

    #[test]
    fn matches_guid_serials() {
        assert!(serial_matches_guid(
            "adb-R5CT123-abcDEF._adb-tls-connect._tcp",
            "adb-R5CT123-abcDEF"
        ));
        assert!(serial_matches_guid(
            "123.45.67.89:37000",
            "123.45.67.89:37000"
        ));
        assert!(!serial_matches_guid(
            "adb-R5CT123-abcDE._adb-tls-connect._tcp",
            "adb-R5CT123-abcDEF"
        ));
        assert!(!serial_matches_guid(
            "adb-other._adb-tls-connect._tcp",
            "adb-R5CT123-abcDEF"
        ));
    }

    #[test]
    fn parses_device_states() {
        let output = "List of devices attached\n\
adb-R5CT123-abcDEF._adb-tls-connect._tcp\tdevice\n\
192.168.1.23:39876\toffline\n\
192.168.1.23:5555\tunauthorized\n\n";
        let states = parse_device_states(output);
        assert_eq!(
            states,
            vec![
                (
                    "adb-R5CT123-abcDEF._adb-tls-connect._tcp".to_string(),
                    "device".to_string()
                ),
                ("192.168.1.23:39876".to_string(), "offline".to_string()),
                ("192.168.1.23:5555".to_string(), "unauthorized".to_string()),
            ]
        );
    }
}
