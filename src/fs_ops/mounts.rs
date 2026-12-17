//! Discovering, mounting and unmounting backup drives.
//!
//! Two kinds of drives are supported:
//! - regular Linux block devices (listed through `lsblk`), mounted with
//!   `udisksctl` when available and with `sudo mount` otherwise;
//! - Windows drive letters when running under WSL (listed through
//!   `powershell.exe`), mounted with `sudo mount -t drvfs`.

use std::{
    fs,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum DriveKind {
    /// A Linux block device such as `/dev/sdb1`.
    Block,
    /// A Windows drive letter such as `E:` (WSL only).
    Windows,
}

#[derive(Debug, Clone)]
pub struct Drive {
    pub kind: DriveKind,
    /// `/dev/sdb1` for block devices, `E:` for Windows drives.
    pub dev: String,
    pub label: Option<String>,
    pub fs_type: String,
    pub uuid: Option<String>,
    pub mounted_to: Option<String>,
    pub total_space: u64,
    pub removable: bool,
    /// System disks (root fs, WSL virtual disks, C:) are hidden by default
    /// and can never be unmounted from the tool.
    pub system: bool,
}

impl Drive {
    /// Stable identifier used to remember the drive between runs.
    pub fn id(&self) -> String {
        self.uuid.clone().unwrap_or_else(|| self.dev.clone())
    }

    pub fn display_name(&self) -> String {
        match &self.label {
            Some(label) if !label.is_empty() => format!("{} ({})", label, self.dev),
            _ => self.dev.clone(),
        }
    }

    pub fn is_mounted(&self) -> bool {
        self.mounted_to.is_some()
    }
}

/// What has to happen to finish a mount/unmount.
pub enum MountOutcome {
    /// Done without elevated permissions.
    Done(String),
    /// These commands must be run through `sudo` (which may ask for a password).
    NeedsSudo(Vec<Vec<String>>),
}

pub fn is_wsl() -> bool {
    static WSL: OnceLock<bool> = OnceLock::new();
    *WSL.get_or_init(|| {
        fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| {
                let s = s.to_lowercase();
                s.contains("microsoft") || s.contains("wsl")
            })
            .unwrap_or(false)
    })
}

fn has_command(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(cmd).is_file()))
        .unwrap_or(false)
}

/// Runs a command, capturing its output, killing it after `timeout`.
fn run_captured(cmd: &mut Command, timeout: Duration) -> Result<(bool, String, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out_t = thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err_t = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("command timed out after {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(20));
    };
    let out = out_t.join().unwrap_or_default();
    let err = err_t.join().unwrap_or_default();
    Ok((status.success(), out, err))
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

pub fn get_all_devices(show_all: bool) -> Result<Vec<Drive>> {
    let mut drives = list_block_devices()?;
    if is_wsl() {
        drives.extend(list_windows_drives());
    }
    if !show_all {
        drives.retain(|d| !d.system);
    }
    // Removable drives first, then mounted ones, then by name.
    drives.sort_by(|a, b| {
        b.removable
            .cmp(&a.removable)
            .then(b.is_mounted().cmp(&a.is_mounted()))
            .then(a.dev.cmp(&b.dev))
    });
    Ok(drives)
}

#[derive(Deserialize)]
struct LsblkOutput {
    blockdevices: Vec<LsblkDevice>,
}

#[derive(Deserialize)]
struct LsblkDevice {
    name: String,
    path: Option<String>,
    #[serde(rename = "type")]
    dev_type: Option<String>,
    fstype: Option<String>,
    mountpoint: Option<String>,
    /// util-linux >= 2.37 lists every mountpoint of a device.
    mountpoints: Option<Vec<Option<String>>>,
    label: Option<String>,
    uuid: Option<String>,
    size: Option<Value>,
    rm: Option<Value>,
    hotplug: Option<Value>,
    pkname: Option<String>,
}

/// Older `lsblk` versions print numbers and booleans as strings.
fn value_u64(v: &Option<Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn value_bool(v: &Option<Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        Some(Value::String(s)) => s.trim() == "1" || s.trim() == "true",
        _ => false,
    }
}

fn is_system_mountpoint(mp: &str) -> bool {
    mp == "/"
        || mp == "[SWAP]"
        || ["/boot", "/usr", "/var", "/home", "/nix", "/snap", "/mnt/wsl", "/mnt/wslg"]
            .iter()
            .any(|p| mp == *p || mp.starts_with(&format!("{p}/")))
}

/// Picks the most useful mountpoint of a device mounted in several places
/// (e.g. WSL also exposes the root disk under /mnt/wslg/distro).
fn best_mountpoint(single: Option<String>, many: Option<Vec<Option<String>>>) -> Option<String> {
    let mut all: Vec<String> = many
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .chain(single)
        .filter(|m| !m.is_empty())
        .collect();
    all.sort_by_key(|m| (m.starts_with("/mnt/wsl"), m.len()));
    all.into_iter().next()
}

fn list_block_devices() -> Result<Vec<Drive>> {
    const COLUMNS: &str = "NAME,PATH,TYPE,FSTYPE,LABEL,UUID,SIZE,RM,HOTPLUG,PKNAME";
    let run = |mount_col: &str| {
        run_captured(
            Command::new("lsblk").args(["-J", "-b", "-l", "-o", &format!("{COLUMNS},{mount_col}")]),
            Duration::from_secs(10),
        )
    };
    let (mut ok, mut out, mut err) = run("MOUNTPOINTS").context("failed to run lsblk")?;
    if !ok {
        // Older lsblk without the MOUNTPOINTS column.
        (ok, out, err) = run("MOUNTPOINT").context("failed to run lsblk")?;
    }
    if !ok {
        bail!("lsblk failed: {}", err.trim());
    }
    let parsed: LsblkOutput = serde_json::from_str(&out).context("unexpected lsblk output")?;

    // Disks that have partitions are represented by their partitions instead.
    let parents: Vec<String> = parsed
        .blockdevices
        .iter()
        .filter_map(|d| d.pkname.clone())
        .collect();
    let wsl = is_wsl();

    Ok(parsed
        .blockdevices
        .into_iter()
        .filter(|d| matches!(d.dev_type.as_deref(), Some("disk" | "part" | "crypt")))
        .filter(|d| !parents.contains(&d.name))
        .filter(|d| {
            let fs = d.fstype.as_deref().unwrap_or("");
            !fs.is_empty() && fs != "swap" && !fs.ends_with("_member") && fs != "crypto_LUKS"
        })
        .map(|d| {
            let removable = value_bool(&d.rm) || value_bool(&d.hotplug);
            let mounted_to = best_mountpoint(d.mountpoint, d.mountpoints);
            let system = mounted_to.as_deref().is_some_and(is_system_mountpoint)
                // WSL's own virtual disks show up as fixed block devices.
                || (wsl && !removable);
            Drive {
                kind: DriveKind::Block,
                dev: d.path.unwrap_or_else(|| format!("/dev/{}", d.name)),
                label: d.label,
                fs_type: d.fstype.unwrap_or_default(),
                uuid: d.uuid,
                mounted_to,
                total_space: value_u64(&d.size),
                removable,
                system,
            }
        })
        .collect())
}

/// Decodes the octal escapes (`\040` = space, `\134` = backslash) used in /proc/mounts.
fn unescape_mounts(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 4 <= bytes.len()
            && bytes[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b))
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8) {
                out.push(v);
                i += 4;
                continue;
            }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Maps Windows drive letters (upper case, e.g. 'E') to where they are mounted in WSL.
fn drvfs_mounts() -> Vec<(char, String)> {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let device = unescape_mounts(fields.next()?);
            let mountpoint = unescape_mounts(fields.next()?);
            let fstype = fields.next()?;
            let options = fields.next().unwrap_or("");
            let is_drvfs = fstype == "drvfs" || (fstype == "9p" && options.contains("aname=drvfs"));
            if !is_drvfs {
                return None;
            }
            // The device looks like `C:\` (or `C:`); only whole drives count.
            let mut chars = device.chars();
            let letter = chars.next()?.to_ascii_uppercase();
            let rest: String = chars.collect();
            if letter.is_ascii_alphabetic() && (rest == ":" || rest == ":\\" || rest == ":/") {
                Some((letter, mountpoint))
            } else {
                None
            }
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WinDisk {
    #[serde(rename = "DeviceID")]
    device_id: String,
    drive_type: Option<u32>,
    volume_name: Option<String>,
    file_system: Option<String>,
    size: Option<u64>,
}

fn list_windows_drives() -> Vec<Drive> {
    let mounted = drvfs_mounts();
    let mountpoint_of = |letter: char| {
        mounted
            .iter()
            .find(|(l, _)| *l == letter)
            .map(|(_, mp)| mp.clone())
    };

    let script = "Get-CimInstance Win32_LogicalDisk | Where-Object { $_.DriveType -in 2,3 } | \
                  Select-Object DeviceID,DriveType,VolumeName,FileSystem,Size | ConvertTo-Json -Compress";
    let listed = run_captured(
        Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", script]),
        Duration::from_secs(15),
    );

    let disks: Vec<WinDisk> = match listed {
        Ok((true, out, _)) => match serde_json::from_str::<Value>(out.trim()) {
            Ok(Value::Array(items)) => items
                .into_iter()
                .filter_map(|v| serde_json::from_value(v).ok())
                .collect(),
            Ok(v @ Value::Object(_)) => serde_json::from_value(v).ok().into_iter().collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };

    if disks.is_empty() {
        // No Windows interop: at least show what is already mounted.
        return mounted
            .iter()
            .map(|(letter, mp)| Drive {
                kind: DriveKind::Windows,
                dev: format!("{letter}:"),
                label: None,
                fs_type: "drvfs".into(),
                uuid: None,
                mounted_to: Some(mp.clone()),
                total_space: 0,
                removable: false,
                system: *letter == 'C',
            })
            .collect();
    }

    disks
        .into_iter()
        .filter_map(|d| {
            let letter = d.device_id.chars().next()?.to_ascii_uppercase();
            Some(Drive {
                kind: DriveKind::Windows,
                dev: format!("{letter}:"),
                label: d.volume_name.filter(|v| !v.is_empty()),
                fs_type: d
                    .file_system
                    .map(|f| f.to_lowercase())
                    .unwrap_or_else(|| "drvfs".into()),
                uuid: None,
                mounted_to: mountpoint_of(letter),
                total_space: d.size.unwrap_or(0),
                removable: d.drive_type == Some(2),
                system: letter == 'C',
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Mounting
// ---------------------------------------------------------------------------

/// Current user's uid and gid, read from /proc/self/status.
fn uid_gid() -> (u32, u32) {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(1000)
    };
    (field("Uid:"), field("Gid:"))
}

fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if s.is_empty() { "drive".into() } else { s }
}

/// Filesystems without Unix ownership: they need uid/gid mount options to be writable.
fn needs_owner_options(fs_type: &str) -> bool {
    matches!(
        fs_type,
        "vfat" | "fat" | "fat32" | "exfat" | "ntfs" | "ntfs3" | "msdos" | "drvfs"
    )
}

pub fn mount(drive: &Drive) -> Result<MountOutcome> {
    if let Some(mp) = &drive.mounted_to {
        return Ok(MountOutcome::Done(mp.clone()));
    }
    let (uid, gid) = uid_gid();
    match drive.kind {
        DriveKind::Block => {
            if has_command("udisksctl") {
                let res = run_captured(
                    Command::new("udisksctl").args([
                        "mount",
                        "-b",
                        &drive.dev,
                        "--no-user-interaction",
                    ]),
                    Duration::from_secs(30),
                );
                if let Ok((true, out, _)) = res {
                    // "Mounted /dev/sdb1 at /media/user/LABEL"
                    if let Some(mp) = out.trim().split(" at ").nth(1) {
                        return Ok(MountOutcome::Done(mp.trim_end_matches('.').to_string()));
                    }
                }
                // Not allowed without a password: fall through to sudo.
            }
            let name = drive
                .label
                .as_deref()
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| drive.dev.trim_start_matches("/dev/"));
            let mp = format!("/mnt/backyupy/{}", sanitize(name));
            let mut mount_cmd = vec!["mount".to_string()];
            if needs_owner_options(&drive.fs_type) {
                mount_cmd.push("-o".into());
                mount_cmd.push(format!("uid={uid},gid={gid}"));
            }
            mount_cmd.push(drive.dev.clone());
            mount_cmd.push(mp.clone());
            Ok(MountOutcome::NeedsSudo(vec![
                vec!["mkdir".into(), "-p".into(), mp],
                mount_cmd,
            ]))
        }
        DriveKind::Windows => {
            let letter = drive
                .dev
                .chars()
                .next()
                .ok_or_else(|| anyhow!("invalid drive letter"))?;
            let mp = format!("/mnt/{}", letter.to_ascii_lowercase());
            Ok(MountOutcome::NeedsSudo(vec![
                vec!["mkdir".into(), "-p".into(), mp.clone()],
                vec![
                    "mount".into(),
                    "-t".into(),
                    "drvfs".into(),
                    "-o".into(),
                    format!("uid={uid},gid={gid},metadata"),
                    format!("{letter}:"),
                    mp,
                ],
            ]))
        }
    }
}

pub fn unmount(drive: &Drive) -> Result<MountOutcome> {
    let Some(mp) = &drive.mounted_to else {
        bail!("{} is not mounted", drive.display_name());
    };
    if drive.system {
        bail!("refusing to unmount system drive {}", drive.display_name());
    }
    // Flush pending writes before anything else.
    let _ = Command::new("sync").status();

    if drive.kind == DriveKind::Block && has_command("udisksctl") {
        let res = run_captured(
            Command::new("udisksctl").args(["unmount", "-b", &drive.dev, "--no-user-interaction"]),
            Duration::from_secs(60),
        );
        if let Ok((true, _, _)) = res {
            // Also power the drive off so it can be unplugged safely; ignore failures.
            let _ = run_captured(
                Command::new("udisksctl").args([
                    "power-off",
                    "-b",
                    &drive.dev,
                    "--no-user-interaction",
                ]),
                Duration::from_secs(30),
            );
            return Ok(MountOutcome::Done(mp.clone()));
        }
    }
    Ok(MountOutcome::NeedsSudo(vec![vec![
        "umount".into(),
        mp.clone(),
    ]]))
}

/// Whether the current user can create files in `path`.
pub fn is_writable(path: &Path) -> bool {
    let probe = path.join(format!(".backyupy-write-test-{}", std::process::id()));
    match fs::File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_proc_mounts() {
        assert_eq!(unescape_mounts(r"C:\134"), r"C:\");
        assert_eq!(unescape_mounts(r"/mnt/my\040drive"), "/mnt/my drive");
        assert_eq!(unescape_mounts(r"plain"), "plain");
        assert_eq!(unescape_mounts(r"end\"), r"end\");
    }

    #[test]
    fn system_mountpoints() {
        assert!(is_system_mountpoint("/"));
        assert!(is_system_mountpoint("/boot/efi"));
        assert!(!is_system_mountpoint("/media/me/SSD"));
        assert!(!is_system_mountpoint("/mnt/e"));
    }
}
