//! Running the backup itself through `rsync`, in a background thread.

use std::{
    collections::HashSet,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct BackupPlan {
    /// Folder whose contents are backed up.
    pub source: PathBuf,
    /// Folder on the drive that receives the contents of `source`.
    pub target: PathBuf,
    /// Anchored rsync exclude patterns (relative to `source`).
    pub excludes: Vec<String>,
    /// Filesystem type of the destination, used to pick rsync flags.
    pub fs_type: String,
    pub dry_run: bool,
    pub mirror: bool,
}

/// Filesystems that can't store Unix permissions/ownership.
fn is_non_posix(fs_type: &str) -> bool {
    matches!(
        fs_type,
        "vfat" | "fat" | "fat32" | "exfat" | "msdos" | "ntfs" | "ntfs3" | "fuseblk" | "drvfs" | "9p"
    )
}

/// Escapes rsync wildcard characters so a path is matched literally.
/// rsync only treats backslash as an escape when the pattern has wildcards.
fn escape_pattern(path: &str) -> String {
    if !path.contains(['*', '?', '[']) {
        return path.to_string();
    }
    let mut out = String::with_capacity(path.len() + 4);
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Converts the absolute ignored paths into rsync patterns anchored at `source`.
pub fn build_excludes(source: &Path, ignore_list: &HashSet<String>) -> Vec<String> {
    let mut excludes: Vec<String> = ignore_list
        .iter()
        .filter_map(|p| Path::new(p).strip_prefix(source).ok())
        .filter_map(|rel| rel.to_str())
        .filter(|rel| !rel.is_empty())
        .map(|rel| format!("/{}", escape_pattern(rel)))
        .collect();
    excludes.sort();
    excludes
}

impl BackupPlan {
    pub fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        if is_non_posix(&self.fs_type) {
            // Keep it to what these filesystems support: recurse, symlinks (where
            // possible) and times, with FAT's 2 second timestamp granularity.
            args.push(if matches!(self.fs_type.as_str(), "vfat" | "fat" | "fat32" | "exfat" | "msdos") {
                "-rt".into()
            } else {
                "-rlt".into()
            });
            args.push("--modify-window=2".into());
        } else {
            args.push("-aH".into());
        }
        args.extend(
            [
                "--human-readable",
                "--partial",
                "--no-inc-recursive",
                "--info=progress2,stats1",
            ]
            .map(String::from),
        );
        if self.dry_run {
            args.push("--dry-run".into());
        }
        if self.mirror {
            args.push("--delete".into());
            args.push("--delete-excluded".into());
        }
        for ex in &self.excludes {
            args.push(format!("--exclude={ex}"));
        }
        let mut src = self.source.to_string_lossy().into_owned();
        if !src.ends_with('/') {
            src.push('/');
        }
        let mut dst = self.target.to_string_lossy().into_owned();
        if !dst.ends_with('/') {
            dst.push('/');
        }
        args.push(src);
        args.push(dst);
        args
    }

    /// Human readable version of the command, for display only.
    pub fn command_line(&self) -> String {
        let mut s = String::from("rsync");
        for a in self.args() {
            s.push(' ');
            if a.contains(|c: char| c.is_whitespace() || "'\"$`\\*?[".contains(c)) {
                s.push('\'');
                s.push_str(&a.replace('\'', r"'\''"));
                s.push('\'');
            } else {
                s.push_str(&a);
            }
        }
        s
    }

    pub fn validate(&self) -> Result<()> {
        if !self.source.is_dir() {
            bail!("source {} is not a folder", self.source.display());
        }
        if self.target.starts_with(&self.source) {
            bail!("destination can't be inside the source folder");
        }
        if self.source.starts_with(&self.target) {
            bail!("destination can't contain the source folder");
        }
        let parent = self.target.parent().context("invalid destination")?;
        if !parent.is_dir() {
            bail!("destination folder {} does not exist", parent.display());
        }
        Ok(())
    }
}

pub enum BackupEvent {
    Progress { percent: u16, info: String },
    Info(String),
    Warn(String),
    /// Ok(true) = success, Ok(false) = finished with some files skipped.
    Finished(Result<bool, String>),
}

pub struct BackupHandle {
    pub rx: Receiver<BackupEvent>,
    cancel: Arc<AtomicBool>,
}

impl BackupHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

/// Parses an rsync `--info=progress2` line such as
/// `  1.23G  45%  12.34MB/s    0:00:12 (xfr#3, to-chk=10/20)`.
fn parse_progress(line: &str) -> Option<(u16, String)> {
    let mut tokens = line.split_whitespace();
    let transferred = tokens.next()?;
    let percent_tok = tokens.next()?;
    let percent: u16 = percent_tok.strip_suffix('%')?.parse().ok()?;
    let rate = tokens.next().unwrap_or("");
    let eta = tokens.next().unwrap_or("");
    let rest: Vec<&str> = tokens.collect();
    let mut info = format!("{transferred} copied  {rate}  ETA {eta}");
    if let Some(chk) = rest.iter().find_map(|t| {
        t.trim_end_matches(')')
            .strip_prefix("to-chk=")
            .or_else(|| t.trim_end_matches(')').strip_prefix("ir-chk="))
    }) {
        info.push_str(&format!("  remaining {chk}"));
    }
    Some((percent.min(100), info))
}

/// Reads a stream and calls `f` per line, treating `\r` as a line break too
/// (rsync rewrites its progress line with carriage returns).
fn for_each_line(stream: impl Read, mut f: impl FnMut(String)) {
    let mut reader = BufReader::new(stream);
    let mut buf = [0u8; 4096];
    let mut line: Vec<u8> = Vec::new();
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !line.is_empty() {
                            f(String::from_utf8_lossy(&line).into_owned());
                            line.clear();
                        }
                    } else {
                        line.push(b);
                    }
                }
            }
        }
    }
    if !line.is_empty() {
        f(String::from_utf8_lossy(&line).into_owned());
    }
}

pub fn start(plan: &BackupPlan) -> Result<BackupHandle> {
    plan.validate()?;
    let mut child = Command::new("rsync")
        .args(plan.args())
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to start rsync (is it installed?)")?;

    let (tx, rx) = mpsc::channel::<BackupEvent>();
    let cancel = Arc::new(AtomicBool::new(false));

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let out_tx: Sender<BackupEvent> = tx.clone();
    let out_t = thread::spawn(move || {
        for_each_line(stdout, |line| {
            let ev = match parse_progress(&line) {
                Some((percent, info)) => BackupEvent::Progress { percent, info },
                None => BackupEvent::Info(line.trim().to_string()),
            };
            let _ = out_tx.send(ev);
        })
    });
    let err_tx = tx.clone();
    let err_t = thread::spawn(move || {
        for_each_line(stderr, |line| {
            let _ = err_tx.send(BackupEvent::Warn(line.trim().to_string()));
        })
    });

    let worker_cancel = cancel.clone();
    thread::spawn(move || {
        let status = loop {
            if worker_cancel.load(Ordering::SeqCst) {
                let _ = child.kill();
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => thread::sleep(Duration::from_millis(100)),
                Err(e) => break Err(e),
            }
        };
        let _ = out_t.join();
        let _ = err_t.join();
        let result = match status {
            Err(e) => Err(format!("failed waiting for rsync: {e}")),
            Ok(_) if worker_cancel.load(Ordering::SeqCst) => Err("backup aborted".to_string()),
            Ok(s) if s.success() => Ok(true),
            // 23: some files could not be transferred, 24: some files vanished.
            Ok(s) if matches!(s.code(), Some(23 | 24)) => Ok(false),
            Ok(s) => Err(format!("rsync failed ({s})")),
        };
        let _ = tx.send(BackupEvent::Finished(result));
    });

    Ok(BackupHandle { rx, cancel })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_line() {
        let (p, info) =
            parse_progress("      1.23G  45%   12.34MB/s    0:00:12 (xfr#3, to-chk=10/20)").unwrap();
        assert_eq!(p, 45);
        assert!(info.contains("1.23G"));
        assert!(info.contains("10/20"));
        assert!(parse_progress("sent 1.2K bytes  received 35 bytes").is_none());
    }

    #[test]
    fn builds_anchored_excludes() {
        let ignore: HashSet<String> = [
            "/home/me/projects",
            "/home/me/media/[old]",
            "/elsewhere/file",
            "/home/me",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let ex = build_excludes(Path::new("/home/me"), &ignore);
        assert_eq!(ex, vec!["/media/\\[old]".to_string(), "/projects".to_string()]);
    }

    #[test]
    fn picks_flags_for_fat() {
        let plan = BackupPlan {
            source: "/a".into(),
            target: "/b/a".into(),
            excludes: vec![],
            fs_type: "exfat".into(),
            dry_run: true,
            mirror: false,
        };
        let args = plan.args();
        assert_eq!(args[0], "-rt");
        assert!(args.contains(&"--dry-run".to_string()));
        assert_eq!(&args[args.len() - 2..], ["/a/", "/b/a/"]);
    }
}
