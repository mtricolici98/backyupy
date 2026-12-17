use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Gauge, List, ListDirection, ListItem, Paragraph, Wrap,
};

use crate::fs_ops::dir::{FsEntry, FsEntryType};
use crate::fs_ops::mounts::{Drive, DriveKind};
use crate::ui::state::{AppState, DirListState, LogLevel, MenuMode, Popup, SelectedMenu};

pub mod state;

fn pane_block<'a>(title: impl Into<Line<'a>>, is_selected: bool) -> Block<'a> {
    Block::default()
        .title(title.into().left_aligned())
        .borders(Borders::ALL)
        .border_type(if is_selected {
            BorderType::Thick
        } else {
            BorderType::Plain
        })
        .border_style(if is_selected {
            Style::new().cyan()
        } else {
            Style::new()
        })
}

/// Render the whole UI.
pub fn render(frame: &mut Frame, app_state: &mut AppState) {
    let has_progress = app_state.progress.is_some();
    let vertical = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(if has_progress { 1 } else { 0 }),
        Constraint::Length(8),
        Constraint::Length(1),
    ]);
    let [top, middle, gauge, bottom, help] = frame.area().layout(&vertical);

    let middle_horizontal =
        Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).spacing(1);
    let [middle_left, middle_right] = middle.layout(&middle_horizontal);

    let title = Line::from_iter([
        Span::from(" Backy Upy ").bold().reversed(),
        Span::from("  "),
        Span::from(target_summary(app_state)).dim(),
    ]);
    frame.render_widget(title, top);

    let left_title = Line::from_iter([
        Span::from(" Source ").bold(),
        Span::from("(Space: skip/include) ").dim(),
    ]);
    render_dir_list(
        frame,
        middle_left,
        &mut app_state.left,
        app_state.selected_state == SelectedMenu::Left,
        left_title,
        true,
    );

    let right_selected = app_state.selected_state == SelectedMenu::Right;
    match app_state.right.menu_mode {
        MenuMode::Mount => render_mount_list(frame, middle_right, app_state, right_selected),
        MenuMode::Dir => {
            let drive = app_state
                .right
                .drive
                .as_ref()
                .map(Drive::display_name)
                .unwrap_or_default();
            let title = Line::from_iter([
                Span::from(" Destination ").bold(),
                Span::from(format!("on {drive} ")).dim(),
            ]);
            render_dir_list(
                frame,
                middle_right,
                &mut app_state.right.dir_list,
                right_selected,
                title,
                false,
            );
        }
    }

    if has_progress {
        render_progress(frame, gauge, app_state);
    }
    render_log(frame, bottom, app_state);
    render_help_line(frame, help, app_state);

    if let Some(popup) = &app_state.popup {
        render_popup(frame, popup, app_state);
    }
}

fn target_summary(app: &AppState) -> String {
    match (&app.right.menu_mode, &app.right.drive) {
        (MenuMode::Dir, Some(_)) => {
            let name = std::path::Path::new(&app.start_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!(
                "{}  ->  {}/{}",
                app.start_path,
                app.right.dir_list.curr_path.trim_end_matches('/'),
                name
            )
        }
        _ => format!("{}  ->  (pick a destination drive)", app.start_path),
    }
}

pub fn render_size(size: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    const BASE: f64 = 1000.0;

    let mut value = size as f64;
    let mut unit = 0;

    while value >= BASE && unit < UNITS.len() - 1 {
        value /= BASE;
        unit += 1;
    }

    if unit == 0 {
        format!("{}{}", size, UNITS[unit])
    } else {
        format!("{:.1}{}", value, UNITS[unit])
    }
}

fn drive_item(drive: &Drive, preselected: bool) -> ListItem<'static> {
    let icon = match drive.kind {
        DriveKind::Windows => "⊞",
        DriveKind::Block if drive.removable => "⏏",
        DriveKind::Block => "🖴",
    };
    let size = if drive.total_space > 0 {
        render_size(drive.total_space)
    } else {
        "?".into()
    };
    let status = match &drive.mounted_to {
        Some(mp) => Span::from(format!("mounted at {mp}")).green(),
        None => Span::from("not mounted (Enter to mount)").yellow(),
    };
    let mut first = vec![
        Span::from(format!("{icon} ")),
        Span::from(drive.display_name()).bold(),
    ];
    if preselected {
        first.push(Span::from("  ★ last used").cyan());
    }
    if drive.system {
        first.push(Span::from("  system").red());
    }
    let second = Line::from_iter([
        Span::from(format!("   {} · {} · ", drive.fs_type, size)).dim(),
        status,
    ]);
    ListItem::new(Text::from(vec![Line::from(first), second]))
}

fn render_mount_list(frame: &mut Frame, area: Rect, app: &mut AppState, is_selected: bool) {
    let mount_list = &mut app.right.mount_list;
    let title = Line::from_iter([
        Span::from(" Destination ").bold(),
        Span::from("— choose a drive ").dim(),
    ]);
    let hint = if mount_list.show_all {
        " a: hide system drives "
    } else {
        " a: show all "
    };
    let block = pane_block(title, is_selected).title(Line::from(hint).dim().right_aligned());

    let items: Vec<ListItem> = mount_list
        .curr_list
        .iter()
        .map(|d| drive_item(d, mount_list.preselected.as_deref() == Some(&d.id())))
        .collect();

    if items.is_empty() {
        let p = Paragraph::new(
            "No drives found.\n\nPlug in the backup drive and press 'r' to refresh,\nor 'a' to also show system drives.",
        )
        .centered()
        .wrap(Wrap { trim: false })
        .block(block);
        frame.render_widget(p, area);
        return;
    }
    let list = List::new(items)
        .highlight_style(Modifier::REVERSED)
        .highlight_symbol("> ")
        .block(block);
    frame.render_stateful_widget(list, area, &mut mount_list.list_state);
}

fn file_item(entry: &FsEntry, show_ignored: bool) -> ListItem<'static> {
    let icon = match entry.e_type {
        FsEntryType::Folder => "🗀 ",
        FsEntryType::File => "  ",
        FsEntryType::ErrorFile => "! ",
    };
    let mut spans = vec![Span::from(format!("{icon}{}", entry.name))];
    let mut style = Style::new();
    if entry.e_type == FsEntryType::ErrorFile {
        style = style.red();
        if let Some(err) = &entry.error {
            spans.push(Span::from(format!("  {err}")));
        }
    } else if show_ignored && entry.ignored {
        style = style.yellow().crossed_out();
        spans.push(Span::from("  skipped").yellow().not_crossed_out().italic());
    } else if show_ignored && entry.ignored_by_parent {
        style = style.dim();
    }
    ListItem::new(Line::from(spans)).style(style)
}

pub fn render_dir_list(
    frame: &mut Frame,
    area: Rect,
    state: &mut DirListState,
    is_selected: bool,
    title: Line,
    show_ignored: bool,
) {
    let items: Vec<ListItem> = state
        .curr_list
        .iter()
        .map(|x| file_item(x, show_ignored))
        .collect();

    let block = pane_block(title, is_selected)
        .title_bottom(Line::from(format!(" {} ", state.curr_path)).dim().right_aligned());
    if !items.is_empty() {
        let list = List::new(items)
            .highlight_style(Modifier::REVERSED)
            .highlight_symbol("> ")
            .block(block);
        frame.render_stateful_widget(list, area, &mut state.list_state);
    } else {
        let p = Paragraph::new("Folder is empty").dim().centered().block(block);
        frame.render_widget(p, area);
    }
}

fn render_progress(frame: &mut Frame, area: Rect, app: &AppState) {
    let Some(p) = &app.progress else {
        return;
    };
    let (color, label) = match &p.finished {
        None => (
            Color::Cyan,
            format!(
                "{}{}%  {}",
                if p.dry_run { "[dry run] " } else { "" },
                p.percent,
                p.info
            ),
        ),
        Some(Ok(true)) => (Color::Green, format!("Done  {}", p.info)),
        Some(Ok(false)) => (Color::Yellow, format!("Done with warnings  {}", p.info)),
        Some(Err(e)) => (Color::Red, e.clone()),
    };
    let gauge = Gauge::default()
        .gauge_style(Style::new().fg(color).bg(Color::DarkGray))
        .percent(p.percent.min(100))
        .label(Span::from(label).bold().white());
    frame.render_widget(gauge, area);
}

fn render_log(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let is_selected = app.selected_state == SelectedMenu::Bottom;
    let block = Block::new()
        .title(Line::from(" Log ").bold())
        .borders(Borders::TOP)
        .border_type(if is_selected {
            BorderType::Thick
        } else {
            BorderType::Plain
        })
        .border_style(if is_selected {
            Style::new().cyan()
        } else {
            Style::new()
        });
    // Newest first, drawn from the bottom up.
    let items: Vec<ListItem> = app
        .bot
        .logs
        .iter()
        .rev()
        .map(|x| {
            ListItem::new(x.message.clone()).style(match x.level {
                LogLevel::Info => Style::new(),
                LogLevel::Success => Style::new().green(),
                LogLevel::Warn => Style::new().yellow(),
                LogLevel::Error => Style::new().red(),
            })
        })
        .collect();

    let list = List::new(items)
        .highlight_style(if is_selected {
            Style::new().italic().reversed()
        } else {
            Style::new()
        })
        .direction(ListDirection::BottomToTop)
        .block(block);
    frame.render_stateful_widget(list, area, &mut app.bot.list_state);
}

fn render_help_line(frame: &mut Frame, area: Rect, app: &AppState) {
    let keys: &[(&str, &str)] = match (app.selected_state, app.right.menu_mode) {
        (SelectedMenu::Right, MenuMode::Mount) => &[
            ("Enter", "mount/open"),
            ("u", "unmount"),
            ("r", "refresh"),
            ("a", "all drives"),
        ],
        (SelectedMenu::Right, MenuMode::Dir) => &[
            ("Enter", "open"),
            ("Esc", "back"),
            ("m", "drives"),
            ("u", "unmount"),
        ],
        (SelectedMenu::Left, _) => &[("Enter", "open"), ("Esc", "back"), ("Space", "skip")],
        (SelectedMenu::Bottom, _) => &[("↑↓", "scroll")],
    };
    let mut spans = vec![Span::from(" ←→/Tab ").bold().reversed(), Span::from(" panes  ")];
    for (k, v) in keys {
        spans.push(Span::from(format!(" {k} ")).bold().reversed());
        spans.push(Span::from(format!(" {v}  ")));
    }
    let backup_label = if app.is_backup_running() { "abort" } else { "back up" };
    spans.push(Span::from(" c ").bold().reversed().green());
    spans.push(Span::from(format!(" {backup_label}  ")));
    spans.push(Span::from(" ? ").bold().reversed());
    spans.push(Span::from(" help  "));
    spans.push(Span::from(" q ").bold().reversed());
    spans.push(Span::from(" quit"));
    frame.render_widget(Line::from(spans), area);
}

fn render_popup(frame: &mut Frame, popup: &Popup, app: &AppState) {
    let (title, lines, color): (&str, Vec<Line>, Color) = match popup {
        Popup::ConfirmBackup(plan) => {
            let onoff = |b: bool| if b { Span::from("ON").green().bold() } else { Span::from("off").dim() };
            let mut lines = vec![
                Line::from_iter([Span::from("From:      ").bold(), Span::from(format!("{}/", plan.source.display()))]),
                Line::from_iter([Span::from("Into:      ").bold(), Span::from(format!("{}/", plan.target.display()))]),
                Line::from_iter([
                    Span::from("Skipping:  ").bold(),
                    Span::from(format!("{} ignored item(s)", plan.excludes.len())),
                ]),
                Line::from_iter([
                    Span::from("Drive fs:  ").bold(),
                    Span::from(if plan.fs_type.is_empty() { "unknown".to_string() } else { plan.fs_type.clone() }),
                ]),
                Line::from(""),
                Line::from_iter([Span::from("[d] Dry run (only show what would change): "), onoff(plan.dry_run)]),
                Line::from_iter([
                    Span::from("[x] Mirror (delete files on the drive that are gone or skipped in the source): "),
                    onoff(plan.mirror),
                ]),
                Line::from(""),
                Line::from(plan.command_line()).dim(),
                Line::from(""),
            ];
            if plan.mirror && !plan.dry_run {
                lines.push(
                    Line::from("Mirror is ON: files in the target folder that aren't in the source will be DELETED.")
                        .red()
                        .bold(),
                );
            }
            lines.push(Line::from_iter([
                Span::from(" y/Enter ").reversed().green().bold(),
                Span::from(" start   "),
                Span::from(" n/Esc ").reversed().bold(),
                Span::from(" cancel"),
            ]));
            ("Start backup?", lines, Color::Green)
        }
        Popup::ConfirmUnmount(drive) => {
            let mut lines = vec![];
            if app.progress.as_ref().is_some_and(|p| p.finished.is_some()) {
                lines.push(Line::from("Backup finished.").green().bold());
                lines.push(Line::from(""));
            }
            lines.push(Line::from(format!(
                "Unmount {} ({}) so it can be unplugged safely?",
                drive.display_name(),
                drive.mounted_to.clone().unwrap_or_default()
            )));
            lines.push(Line::from(""));
            lines.push(Line::from_iter([
                Span::from(" y/Enter ").reversed().bold(),
                Span::from(" unmount   "),
                Span::from(" n/Esc ").reversed().bold(),
                Span::from(" keep mounted"),
            ]));
            ("Unmount drive?", lines, Color::Yellow)
        }
        Popup::ConfirmAbort => (
            "Abort backup?",
            vec![
                Line::from("A backup is running. Stop it now?"),
                Line::from("Files already copied stay on the drive.").dim(),
                Line::from(""),
                Line::from(" y: abort   n/Esc: keep going"),
            ],
            Color::Red,
        ),
        Popup::ConfirmQuit => (
            "Quit?",
            vec![
                Line::from("A backup is still running. Quitting will abort it."),
                Line::from(""),
                Line::from(" y: abort and quit   n/Esc: keep going"),
            ],
            Color::Red,
        ),
        Popup::Help => (
            "Help",
            vec![
                Line::from("How it works").bold(),
                Line::from(" 1. Left pane: browse your source folder. Space marks a file/folder to be skipped."),
                Line::from("    Skipped items are saved in .bupyconfig inside the source folder."),
                Line::from(" 2. Right pane: pick your backup drive. Enter mounts it if needed (may ask for"),
                Line::from("    your sudo password), then browse to the folder that should hold the backup."),
                Line::from(" 3. Press c: review and confirm. rsync copies <source>/ into <folder>/<source name>/."),
                Line::from(" 4. When done you are offered to unmount the drive so it can be unplugged."),
                Line::from(""),
                Line::from("Keys").bold(),
                Line::from(" ←/→ h/l Tab   switch pane            ↑/↓ j/k   move"),
                Line::from(" Enter         open folder / mount     Esc/Backspace  go up / back to drives"),
                Line::from(" Space         skip / include item     c         back up (or abort a running one)"),
                Line::from(" m             back to drive list      u         unmount drive"),
                Line::from(" r             refresh                 a         show/hide system drives"),
                Line::from(" q             quit"),
                Line::from(""),
                Line::from("Press any key to close").dim(),
            ],
            Color::Cyan,
        ),
    };

    let area = frame.area();
    let width = area.width.saturating_sub(4).min(100);
    let inner_width = width.saturating_sub(4).max(1);
    // Estimate wrapped height.
    let height: u16 = lines
        .iter()
        .map(|l| (l.width() as u16).div_ceil(inner_width).max(1))
        .sum::<u16>()
        + 2;
    let popup_area = area.centered(
        Constraint::Length(width),
        Constraint::Length(height.min(area.height)),
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(color))
        .title(Line::from(format!(" {title} ")).bold().centered())
        .padding(ratatui::widgets::Padding::horizontal(1));
    frame.render_widget(Clear, popup_area);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(block),
        popup_area,
    );
}
