use std::path::{Path, PathBuf};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;

use crate::backup::{self, BackupEvent, BackupHandle, BackupPlan};
use crate::fs_ops::{
    dir::{FsEntry, FsEntryType, list_dir_own, lock_config, mark_for_ignore},
    mounts::{self, Drive, MountOutcome, get_all_devices},
};

#[derive(Default, PartialEq, Clone, Copy)]
pub enum MenuMode {
    #[default]
    Mount,
    Dir,
}

pub trait MoveUpDown {
    fn move_up(&mut self);
    fn move_down(&mut self);
}

#[derive(Default)]
pub struct DirListState {
    pub curr_path: String,
    pub curr_list: Vec<FsEntry>,
    pub list_state: ListState,
    pub source_path_stack: Vec<(usize, String)>,
}

impl DirListState {
    pub fn open(path: &str) -> Result<DirListState> {
        let mut instance = DirListState {
            curr_list: list_dir_own(Path::new(path))?,
            curr_path: path.to_string(),
            ..Default::default()
        };
        instance.list_state.select(Some(0));
        Ok(instance)
    }

    /// Opens `path`, with every folder between `root` and `path` on the
    /// back-stack so that going back works as if navigated by hand.
    pub fn open_nested(root: &str, path: &str) -> Result<DirListState> {
        let mut instance = DirListState::open(path)?;
        let mut stack: Vec<(usize, String)> = Path::new(path)
            .ancestors()
            .skip(1)
            .take_while(|p| p.starts_with(root))
            .filter_map(|p| p.to_str().map(|s| (0, s.to_string())))
            .collect();
        stack.reverse();
        instance.source_path_stack = stack;
        Ok(instance)
    }

    fn move_dir(&mut self) -> Result<()> {
        let Some(selected_idx) = self.list_state.selected() else {
            return Ok(());
        };
        let Some(selected_item) = self.curr_list.get(selected_idx) else {
            return Ok(());
        };
        if selected_item.e_type == FsEntryType::Folder {
            let path = selected_item.abs_path.clone();
            self.curr_list = list_dir_own(Path::new(&path))?;
            self.source_path_stack
                .push((selected_idx, self.curr_path.clone()));
            self.curr_path = path;
            self.list_state.select(Some(0));
        }
        Ok(())
    }

    /// Goes to the parent folder; returns false when already at the top.
    fn pop_dir(&mut self) -> Result<bool> {
        let Some((selection, back_to)) = self.source_path_stack.pop() else {
            return Ok(false);
        };
        self.curr_list = list_dir_own(Path::new(&back_to))?;
        self.curr_path = back_to;
        self.list_state.select(Some(selection));
        Ok(true)
    }

    pub fn refresh(&mut self) -> Result<()> {
        let selected = self.list_state.selected();
        self.curr_list = list_dir_own(Path::new(&self.curr_path))?;
        self.list_state.select(selected);
        Ok(())
    }
}

impl MoveUpDown for DirListState {
    fn move_up(&mut self) {
        self.list_state.select_previous();
    }

    fn move_down(&mut self) {
        self.list_state.select_next();
    }
}

#[derive(Default)]
pub struct MountListState {
    pub curr_list: Vec<Drive>,
    pub list_state: ListState,
    pub show_all: bool,
    pub preselected: Option<String>,
}

impl MountListState {
    pub fn new(preselected: Option<String>) -> (Self, Option<String>) {
        let mut instance = MountListState {
            preselected,
            ..Default::default()
        };
        let err = instance.refresh().err().map(|e| format!("{e:#}"));
        (instance, err)
    }

    pub fn refresh(&mut self) -> Result<()> {
        let previous = self.selected().map(Drive::id).or(self.preselected.clone());
        self.curr_list = get_all_devices(self.show_all)?;
        let idx = previous
            .and_then(|id| self.curr_list.iter().position(|d| d.id() == id))
            .unwrap_or(0);
        self.list_state.select(Some(idx));
        Ok(())
    }

    pub fn selected(&self) -> Option<&Drive> {
        self.list_state
            .selected()
            .and_then(|i| self.curr_list.get(i))
    }
}

impl MoveUpDown for MountListState {
    fn move_up(&mut self) {
        self.list_state.select_previous();
    }

    fn move_down(&mut self) {
        self.list_state.select_next();
    }
}

/// The destination pane: first a drive picker, then a folder browser on it.
#[derive(Default)]
pub struct DestinationState {
    pub dir_list: DirListState,
    pub mount_list: MountListState,
    pub menu_mode: MenuMode,
    /// The drive currently being browsed (when in Dir mode).
    pub drive: Option<Drive>,
}

#[derive(Default, PartialEq, Clone, Copy)]
pub enum SelectedMenu {
    #[default]
    Left,
    Right,
    Bottom,
}

#[derive(Default, PartialEq, Clone, Copy)]
pub enum LogLevel {
    #[default]
    Info,
    Success,
    Warn,
    Error,
}

pub struct LogEntry {
    pub level: LogLevel,
    pub message: String,
}

#[derive(Default)]
pub struct LogMenuState {
    pub logs: Vec<LogEntry>,
    pub list_state: ListState,
}

impl MoveUpDown for LogMenuState {
    // The log is drawn bottom-to-top with the newest entry at index 0.
    fn move_up(&mut self) {
        let max = self.logs.len().saturating_sub(1);
        let next = self.list_state.selected().map_or(0, |i| (i + 1).min(max));
        self.list_state.select(Some(next));
    }

    fn move_down(&mut self) {
        let next = self.list_state.selected().map_or(0, |i| i.saturating_sub(1));
        self.list_state.select(Some(next));
    }
}

pub enum Popup {
    ConfirmBackup(BackupPlan),
    ConfirmUnmount(Drive),
    ConfirmAbort,
    ConfirmQuit,
    Help,
}

/// Something that has to run outside the TUI because `sudo` may ask for a password.
pub struct SudoJob {
    pub title: String,
    pub commands: Vec<Vec<String>>,
    pub after: AfterSudo,
}

pub enum AfterSudo {
    Mounted(Drive),
    Unmounted(Drive),
}

pub struct Progress {
    pub percent: u16,
    pub info: String,
    pub dry_run: bool,
    pub finished: Option<Result<bool, String>>,
}

#[derive(Default)]
pub struct AppState {
    pub start_path: String,
    pub left: DirListState,
    pub right: DestinationState,
    pub selected_state: SelectedMenu,
    pub bot: LogMenuState,
    pub popup: Option<Popup>,
    pub backup: Option<BackupHandle>,
    pub progress: Option<Progress>,
    pub pending_sudo: Option<SudoJob>,
    pub should_quit: bool,
}

impl AppState {
    pub fn new(start_path: &str) -> Result<Self> {
        let preselected = lock_config()?.preselected_drive.clone();
        let (mount_list, mount_err) = MountListState::new(preselected);
        let mut app = AppState {
            start_path: start_path.to_string(),
            left: DirListState::open(start_path)?,
            right: DestinationState {
                mount_list,
                ..Default::default()
            },
            ..Default::default()
        };
        app.log(LogLevel::Info, format!("Backing up {start_path}. Press ? for help."));
        if let Some(e) = mount_err {
            app.log(LogLevel::Error, format!("Could not list drives: {e}"));
        }
        Ok(app)
    }

    pub fn log(&mut self, level: LogLevel, message: impl Into<String>) {
        self.bot.logs.push(LogEntry {
            level,
            message: message.into(),
        });
        // Keep following the newest entry unless the user scrolled up.
        if self.bot.list_state.selected().unwrap_or(0) == 0 {
            self.bot.list_state.select(Some(0));
        } else {
            self.bot.list_state.select(self.bot.list_state.selected().map(|i| i + 1));
        }
    }

    fn log_err(&mut self, context: &str, e: anyhow::Error) {
        self.log(LogLevel::Error, format!("{context}: {e:#}"));
    }

    pub fn is_backup_running(&self) -> bool {
        self.backup.is_some()
    }

    // -----------------------------------------------------------------------
    // Keys
    // -----------------------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.request_quit();
            return;
        }
        if self.popup.is_some() {
            self.handle_popup_key(key.code);
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.request_quit(),
            KeyCode::Char('?') => self.popup = Some(Popup::Help),
            KeyCode::Char('j') | KeyCode::Down => self.handle_down(),
            KeyCode::Char('k') | KeyCode::Up => self.handle_up(),
            KeyCode::Char('h') | KeyCode::Left | KeyCode::BackTab => self.handle_left(),
            KeyCode::Char('l') | KeyCode::Right => self.handle_right(),
            KeyCode::Tab => self.cycle_focus(),
            KeyCode::Char('s') | KeyCode::Esc | KeyCode::Backspace => self.handle_esc(),
            KeyCode::Char('w') | KeyCode::Enter => self.handle_enter(),
            KeyCode::Char('e') | KeyCode::Char(' ') => self.handle_space(),
            KeyCode::Char('c') | KeyCode::Char('b') => self.request_backup(),
            KeyCode::Char('m') => self.show_drives(),
            KeyCode::Char('u') => self.request_unmount(),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('a') => self.toggle_show_all(),
            _ => {}
        }
    }

    fn handle_popup_key(&mut self, code: KeyCode) {
        let Some(popup) = self.popup.take() else {
            return;
        };
        let yes = matches!(code, KeyCode::Char('y') | KeyCode::Enter);
        let no = matches!(code, KeyCode::Char('n') | KeyCode::Esc | KeyCode::Char('q'));
        match popup {
            Popup::Help => {}
            Popup::ConfirmBackup(mut plan) => match code {
                KeyCode::Char('d') => {
                    plan.dry_run = !plan.dry_run;
                    self.popup = Some(Popup::ConfirmBackup(plan));
                }
                KeyCode::Char('x') => {
                    plan.mirror = !plan.mirror;
                    if let Ok(mut config) = lock_config() {
                        config.mirror = plan.mirror;
                        let _ = config.save();
                    }
                    self.popup = Some(Popup::ConfirmBackup(plan));
                }
                _ if yes => self.start_backup(plan),
                _ if no => self.log(LogLevel::Info, "Backup cancelled"),
                _ => self.popup = Some(Popup::ConfirmBackup(plan)),
            },
            Popup::ConfirmUnmount(drive) => {
                if yes {
                    self.unmount(drive);
                } else if !no {
                    self.popup = Some(Popup::ConfirmUnmount(drive));
                }
            }
            Popup::ConfirmAbort => {
                if yes {
                    if let Some(handle) = &self.backup {
                        handle.cancel();
                        self.log(LogLevel::Warn, "Aborting backup...");
                    }
                } else if !no {
                    self.popup = Some(Popup::ConfirmAbort);
                }
            }
            Popup::ConfirmQuit => {
                if yes {
                    if let Some(handle) = &self.backup {
                        handle.cancel();
                    }
                    self.should_quit = true;
                } else if !no {
                    self.popup = Some(Popup::ConfirmQuit);
                }
            }
        }
    }

    fn request_quit(&mut self) {
        if self.is_backup_running() {
            self.popup = Some(Popup::ConfirmQuit);
        } else {
            self.should_quit = true;
        }
    }

    pub fn handle_up(&mut self) {
        match self.selected_state {
            SelectedMenu::Left => self.left.move_up(),
            SelectedMenu::Right => match self.right.menu_mode {
                MenuMode::Mount => self.right.mount_list.move_up(),
                MenuMode::Dir => self.right.dir_list.move_up(),
            },
            SelectedMenu::Bottom => self.bot.move_up(),
        }
    }

    pub fn handle_down(&mut self) {
        match self.selected_state {
            SelectedMenu::Left => self.left.move_down(),
            SelectedMenu::Right => match self.right.menu_mode {
                MenuMode::Mount => self.right.mount_list.move_down(),
                MenuMode::Dir => self.right.dir_list.move_down(),
            },
            SelectedMenu::Bottom => self.bot.move_down(),
        }
    }

    pub fn handle_enter(&mut self) {
        match self.selected_state {
            SelectedMenu::Left => {
                if let Err(e) = self.left.move_dir() {
                    self.log_err("Cannot open folder", e);
                }
            }
            SelectedMenu::Right => match self.right.menu_mode {
                MenuMode::Mount => self.select_drive(),
                MenuMode::Dir => {
                    if let Err(e) = self.right.dir_list.move_dir() {
                        self.log_err("Cannot open folder", e);
                    }
                }
            },
            SelectedMenu::Bottom => {}
        }
    }

    pub fn handle_space(&mut self) {
        match self.selected_state {
            SelectedMenu::Left => {
                let Some(selected) = self.left.list_state.selected() else {
                    return;
                };
                match mark_for_ignore(&mut self.left.curr_list, selected) {
                    Ok(ignored) => {
                        let name = &self.left.curr_list[selected].name;
                        let msg = if ignored {
                            format!("'{name}' will be skipped")
                        } else {
                            format!("'{name}' will be backed up")
                        };
                        self.log(LogLevel::Info, msg);
                    }
                    Err(e) => self.log_err("Could not change ignore list", e),
                }
            }
            SelectedMenu::Right => self.log(
                LogLevel::Warn,
                "Ignoring only works in the Source pane (left)",
            ),
            SelectedMenu::Bottom => {}
        }
    }

    pub fn handle_esc(&mut self) {
        match self.selected_state {
            SelectedMenu::Left => {
                if let Err(e) = self.left.pop_dir() {
                    self.log_err("Cannot open folder", e);
                }
            }
            SelectedMenu::Right if self.right.menu_mode == MenuMode::Dir => {
                match self.right.dir_list.pop_dir() {
                    Ok(true) => {}
                    // At the root of the drive: back to the drive list.
                    Ok(false) => self.show_drives(),
                    Err(e) => self.log_err("Cannot open folder", e),
                }
            }
            _ => {}
        }
    }

    pub fn handle_right(&mut self) {
        self.selected_state = match self.selected_state {
            SelectedMenu::Left => SelectedMenu::Right,
            _ => SelectedMenu::Bottom,
        };
    }

    pub fn handle_left(&mut self) {
        self.selected_state = match self.selected_state {
            SelectedMenu::Bottom => SelectedMenu::Right,
            _ => SelectedMenu::Left,
        };
    }

    fn cycle_focus(&mut self) {
        self.selected_state = match self.selected_state {
            SelectedMenu::Left => SelectedMenu::Right,
            SelectedMenu::Right => SelectedMenu::Bottom,
            SelectedMenu::Bottom => SelectedMenu::Left,
        };
    }

    fn refresh(&mut self) {
        if let Err(e) = self.left.refresh() {
            self.log_err("Cannot refresh source", e);
        }
        match self.right.menu_mode {
            MenuMode::Mount => match self.right.mount_list.refresh() {
                Ok(()) => self.log(LogLevel::Info, "Drive list refreshed"),
                Err(e) => self.log_err("Could not list drives", e),
            },
            MenuMode::Dir => {
                if let Err(e) = self.right.dir_list.refresh() {
                    self.log_err("Cannot refresh destination", e);
                }
            }
        }
    }

    fn toggle_show_all(&mut self) {
        if self.right.menu_mode != MenuMode::Mount {
            return;
        }
        self.right.mount_list.show_all = !self.right.mount_list.show_all;
        if let Err(e) = self.right.mount_list.refresh() {
            self.log_err("Could not list drives", e);
        }
        let msg = if self.right.mount_list.show_all {
            "Showing all drives, including system ones"
        } else {
            "Hiding system drives"
        };
        self.log(LogLevel::Info, msg);
    }

    // -----------------------------------------------------------------------
    // Drives
    // -----------------------------------------------------------------------

    fn show_drives(&mut self) {
        self.right.menu_mode = MenuMode::Mount;
        self.right.drive = None;
        if let Err(e) = self.right.mount_list.refresh() {
            self.log_err("Could not list drives", e);
        }
    }

    fn select_drive(&mut self) {
        let Some(drive) = self.right.mount_list.selected().cloned() else {
            return;
        };
        if drive.is_mounted() {
            self.enter_drive(drive);
            return;
        }
        self.log(LogLevel::Info, format!("Mounting {}...", drive.display_name()));
        match mounts::mount(&drive) {
            Ok(MountOutcome::Done(mp)) => self.after_mount(drive, Some(mp)),
            Ok(MountOutcome::NeedsSudo(commands)) => {
                self.pending_sudo = Some(SudoJob {
                    title: format!("Mounting {}", drive.display_name()),
                    commands,
                    after: AfterSudo::Mounted(drive),
                })
            }
            Err(e) => self.log_err("Mount failed", e),
        }
    }

    /// Re-reads the drive list and opens the freshly mounted drive.
    fn after_mount(&mut self, drive: Drive, mountpoint: Option<String>) {
        if let Err(e) = self.right.mount_list.refresh() {
            self.log_err("Could not list drives", e);
        }
        let refreshed = self
            .right
            .mount_list
            .curr_list
            .iter()
            .find(|d| d.dev == drive.dev)
            .cloned();
        let mut drive = refreshed.unwrap_or(drive);
        if drive.mounted_to.is_none() {
            drive.mounted_to = mountpoint;
        }
        match &drive.mounted_to {
            Some(mp) => {
                self.log(LogLevel::Success, format!("Mounted {} at {mp}", drive.display_name()));
                self.enter_drive(drive);
            }
            None => self.log(LogLevel::Error, format!("{} did not get mounted", drive.display_name())),
        }
    }

    fn enter_drive(&mut self, drive: Drive) {
        let Some(mp) = drive.mounted_to.clone() else {
            return;
        };
        // Reopen the last used destination if it's on this drive.
        let last = lock_config().ok().and_then(|c| c.destination.clone());
        let start = last
            .filter(|d| Path::new(d).starts_with(&mp) && Path::new(d).is_dir())
            .unwrap_or_else(|| mp.clone());
        let listing = DirListState::open_nested(&mp, &start).or_else(|_| DirListState::open(&mp));
        match listing {
            Ok(list) => {
                let opened = list.curr_path.clone();
                if !mounts::is_writable(Path::new(&opened)) {
                    self.log(
                        LogLevel::Warn,
                        format!("{opened} is not writable by you: pick a folder you own, or the backup will fail"),
                    );
                }
                self.right.dir_list = list;
                self.right.menu_mode = MenuMode::Dir;
                self.right.drive = Some(drive);
                self.selected_state = SelectedMenu::Right;
            }
            Err(e) => self.log_err(&format!("Cannot open {mp}"), e),
        }
    }

    fn request_unmount(&mut self) {
        if self.is_backup_running() {
            self.log(LogLevel::Warn, "Can't unmount while a backup is running");
            return;
        }
        let drive = match self.right.menu_mode {
            MenuMode::Dir => self.right.drive.clone(),
            MenuMode::Mount => self.right.mount_list.selected().cloned(),
        };
        match drive {
            Some(d) if d.system => self.log(LogLevel::Warn, "System drives can't be unmounted from here"),
            Some(d) if d.is_mounted() => self.popup = Some(Popup::ConfirmUnmount(d)),
            Some(d) => self.log(LogLevel::Info, format!("{} is not mounted", d.display_name())),
            None => {}
        }
    }

    fn unmount(&mut self, drive: Drive) {
        // Leave the drive before unmounting so we don't hold it busy.
        if self.right.menu_mode == MenuMode::Dir {
            self.right.menu_mode = MenuMode::Mount;
            self.right.drive = None;
            self.right.dir_list = DirListState::default();
        }
        match mounts::unmount(&drive) {
            Ok(MountOutcome::Done(_)) => self.after_unmount(drive),
            Ok(MountOutcome::NeedsSudo(commands)) => {
                self.pending_sudo = Some(SudoJob {
                    title: format!("Unmounting {}", drive.display_name()),
                    commands,
                    after: AfterSudo::Unmounted(drive),
                })
            }
            Err(e) => self.log_err("Unmount failed", e),
        }
    }

    fn after_unmount(&mut self, drive: Drive) {
        let _ = self.right.mount_list.refresh();
        let still_mounted = self
            .right
            .mount_list
            .curr_list
            .iter()
            .any(|d| d.dev == drive.dev && d.is_mounted());
        if still_mounted {
            self.log(LogLevel::Error, format!("{} is still mounted", drive.display_name()));
        } else {
            self.log(
                LogLevel::Success,
                format!("{} unmounted, it's safe to unplug it", drive.display_name()),
            );
        }
    }

    pub fn finish_sudo(&mut self, job: SudoJob, result: Result<()>) {
        match (job.after, result) {
            (AfterSudo::Mounted(drive), Ok(())) => self.after_mount(drive, None),
            (AfterSudo::Unmounted(drive), Ok(())) => self.after_unmount(drive),
            (_, Err(e)) => {
                self.log_err(&format!("{} failed", job.title), e);
                let _ = self.right.mount_list.refresh();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Backup
    // -----------------------------------------------------------------------

    fn request_backup(&mut self) {
        if self.is_backup_running() {
            self.popup = Some(Popup::ConfirmAbort);
            return;
        }
        if self.right.menu_mode != MenuMode::Dir || self.right.drive.is_none() {
            self.selected_state = SelectedMenu::Right;
            self.log(
                LogLevel::Warn,
                "Pick a destination first: select a drive on the right (Enter mounts it), then the folder to back up into",
            );
            return;
        }
        match self.build_plan() {
            Ok(plan) => self.popup = Some(Popup::ConfirmBackup(plan)),
            Err(e) => self.log_err("Cannot back up", e),
        }
    }

    fn build_plan(&self) -> Result<BackupPlan> {
        let config = lock_config()?;
        let source = PathBuf::from(&self.start_path);
        let name = source
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "backup".into());
        let target = Path::new(&self.right.dir_list.curr_path).join(name);
        let plan = BackupPlan {
            excludes: backup::build_excludes(&source, &config.ignore_list),
            source,
            target,
            fs_type: self
                .right
                .drive
                .as_ref()
                .map(|d| d.fs_type.clone())
                .unwrap_or_default(),
            dry_run: false,
            mirror: config.mirror,
        };
        plan.validate()?;
        Ok(plan)
    }

    fn start_backup(&mut self, plan: BackupPlan) {
        if let Ok(mut config) = lock_config() {
            config.destination = Some(self.right.dir_list.curr_path.clone());
            config.preselected_drive = self.right.drive.as_ref().map(Drive::id);
            if let Err(e) = config.save() {
                drop(config);
                self.log_err("Could not save config", e);
            }
        }
        self.log(LogLevel::Info, plan.command_line());
        match backup::start(&plan) {
            Ok(handle) => {
                self.log(
                    LogLevel::Info,
                    format!(
                        "{} {} -> {}",
                        if plan.dry_run { "Dry run of" } else { "Backing up" },
                        plan.source.display(),
                        plan.target.display()
                    ),
                );
                self.backup = Some(handle);
                self.progress = Some(Progress {
                    percent: 0,
                    info: "starting...".into(),
                    dry_run: plan.dry_run,
                    finished: None,
                });
            }
            Err(e) => self.log_err("Could not start backup", e),
        }
    }

    /// Drains the events sent by the rsync worker thread.
    pub fn poll_backup(&mut self) {
        let Some(handle) = &self.backup else {
            return;
        };
        let events: Vec<BackupEvent> = handle.rx.try_iter().collect();
        for event in events {
            match event {
                BackupEvent::Progress { percent, info } => {
                    if let Some(p) = &mut self.progress {
                        p.percent = percent;
                        p.info = info;
                    }
                }
                BackupEvent::Info(line) if !line.is_empty() => self.log(LogLevel::Info, line),
                BackupEvent::Warn(line) if !line.is_empty() => self.log(LogLevel::Warn, line),
                BackupEvent::Finished(result) => self.backup_finished(result),
                _ => {}
            }
        }
    }

    fn backup_finished(&mut self, result: Result<bool, String>) {
        self.backup = None;
        let dry_run = self.progress.as_ref().is_some_and(|p| p.dry_run);
        match &result {
            Ok(true) => self.log(
                LogLevel::Success,
                if dry_run {
                    "Dry run finished: nothing was copied"
                } else {
                    "Backup finished successfully"
                },
            ),
            Ok(false) => self.log(
                LogLevel::Warn,
                "Backup finished, but some files could not be copied (see warnings above)",
            ),
            Err(e) => self.log(LogLevel::Error, format!("Backup failed: {e}")),
        }
        if let Some(p) = &mut self.progress {
            if result.is_ok() {
                p.percent = 100;
            }
            p.finished = Some(result.clone());
        }
        if let Err(e) = self.right.dir_list.refresh() {
            self.log_err("Cannot refresh destination", e);
        }
        // Offer to unmount the drive right away so it can be unplugged.
        if result.is_ok() && !dry_run
            && let Some(drive) = self.right.drive.clone().filter(|d| !d.system) {
                self.popup = Some(Popup::ConfirmUnmount(drive));
            }
    }
}
