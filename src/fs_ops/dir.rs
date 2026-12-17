use anyhow::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, DirEntry},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

#[derive(Debug, PartialEq)]
pub enum FsEntryType {
    File,
    Folder,
    ErrorFile,
}

#[derive(Debug)]
pub struct FsEntry {
    pub name: String,
    pub abs_path: String,
    pub error: Option<String>,
    /// Explicitly ignored (in the config's ignore list).
    pub ignored: bool,
    /// Ignored because one of its parent folders is ignored.
    pub ignored_by_parent: bool,
    pub e_type: FsEntryType,
}

impl FsEntry {
    fn err_entry(err: String) -> Self {
        FsEntry {
            name: String::from("???"),
            abs_path: String::from("???"),
            error: Some(err),
            ignored: false,
            ignored_by_parent: false,
            e_type: FsEntryType::ErrorFile,
        }
    }
    fn from_de_and_config(de: DirEntry, config: &BupyConfig) -> Self {
        let mut instance = Self::from(de);
        instance.ignored = config.ignore_list.contains(&instance.abs_path);
        instance.ignored_by_parent = Path::new(&instance.abs_path)
            .ancestors()
            .skip(1)
            .any(|p| p.to_str().is_some_and(|p| config.ignore_list.contains(p)));
        instance
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BupyConfig {
    pub ignore_list: HashSet<String>,
    /// Id (UUID or device) of the drive used for the last backup.
    pub preselected_drive: Option<String>,
    /// Destination folder used for the last backup.
    pub destination: Option<String>,
    /// Delete files on the destination that no longer exist in the source.
    pub mirror: bool,
    pub base_path: String,
}

impl BupyConfig {
    pub fn new(base_path: &str) -> Self {
        BupyConfig {
            base_path: String::from(base_path),
            ..Default::default()
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Path::new(&self.base_path).join(".bupyconfig");
        let config_str = serde_json::to_string_pretty(self)?;
        fs::write(path, config_str).map_err(Error::new)
    }
}

impl From<DirEntry> for FsEntry {
    fn from(de: DirEntry) -> Self {
        let Ok(name) = de.file_name().into_string() else {
            return FsEntry::err_entry("Unparsable name".to_string());
        };

        let Ok(abs_path) = de.path().into_os_string().into_string() else {
            return FsEntry::err_entry("Unparsable path".to_string());
        };

        let Ok(ft) = de.file_type() else {
            return FsEntry::err_entry("Unknown file type".to_string());
        };

        FsEntry {
            name,
            abs_path,
            error: None,
            ignored: false,
            ignored_by_parent: false,
            e_type: if ft.is_dir() {
                FsEntryType::Folder
            } else {
                FsEntryType::File
            },
        }
    }
}

pub fn list_dir_own(path: &Path) -> Result<Vec<FsEntry>> {
    let dir_s = std::fs::read_dir(path)?;
    let config = lock_config()?;
    let mut tmp: Vec<FsEntry> = dir_s
        .map(|f| match f {
            Ok(de) => FsEntry::from_de_and_config(de, &config),
            Err(e) => FsEntry::err_entry(format!("{:?}", e)),
        })
        .collect();
    // Folders first, then files, alphabetically (case-insensitive).
    tmp.sort_by(|a, b| {
        (a.e_type != FsEntryType::Folder)
            .cmp(&(b.e_type != FsEntryType::Folder))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(tmp)
}

static CONFIG: OnceLock<Arc<Mutex<BupyConfig>>> = OnceLock::new();

fn get_config_instance(base_path: &str) -> Arc<Mutex<BupyConfig>> {
    let config = fs::read_to_string(Path::new(base_path).join(".bupyconfig"))
        .ok()
        .and_then(|c| serde_json::from_str::<BupyConfig>(&c).ok())
        .map(|mut c| {
            c.base_path = base_path.to_string();
            c
        })
        .unwrap_or_else(|| BupyConfig::new(base_path));
    Arc::new(Mutex::new(config))
}

pub fn init_config(base_path: &str) {
    CONFIG.get_or_init(|| get_config_instance(base_path));
}

pub fn get_config() -> &'static Arc<Mutex<BupyConfig>> {
    CONFIG.get().expect("config must be initialised first")
}

pub fn lock_config() -> Result<MutexGuard<'static, BupyConfig>> {
    get_config()
        .lock()
        .map_err(|err| anyhow::anyhow!("configuration mutex is poisoned: {err}"))
}

pub fn mark_for_ignore(list: &mut [FsEntry], index: usize) -> Result<bool> {
    let Some(entry) = list.get_mut(index) else {
        return Err(Error::msg("Failed to find listing to ignore"));
    };
    if entry.e_type == FsEntryType::ErrorFile {
        return Err(Error::msg("Cannot ignore an unreadable entry"));
    }
    entry.ignored = !entry.ignored;
    let mut config = lock_config()?;
    if entry.ignored {
        config.ignore_list.insert(entry.abs_path.clone());
    } else {
        config.ignore_list.remove(&entry.abs_path);
    }
    config.save()?;
    Ok(entry.ignored)
}
