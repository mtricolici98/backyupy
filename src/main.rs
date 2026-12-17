use std::io::{Write, stdout};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use crossterm::event;
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use ratatui::DefaultTerminal;

use crate::config::Args;
use crate::fs_ops::dir::init_config;
use crate::ui::render;
use crate::ui::state::AppState;

mod backup;
mod config;
mod fs_ops;
mod ui;

fn main() -> Result<()> {
    let args = Args::parse();
    color_eyre::install().map_err(|e| anyhow::anyhow!("{e}"))?;

    let path = match args.path {
        Some(p) => p,
        None => std::env::home_dir().context("could not find your home folder, pass --path")?,
    };
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot open {}", path.display()))?;
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    let path = path
        .to_str()
        .context("the source path must be valid UTF-8")?
        .to_string();

    init_config(&path);
    let app = AppState::new(&path)?;
    ratatui::run(|terminal| app.run(terminal))
}

impl AppState {
    fn run(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        loop {
            self.poll_backup();
            if let Some(job) = self.pending_sudo.take() {
                let result = run_suspended(terminal, &job.title, &job.commands);
                self.finish_sudo(job, result);
            }
            if self.should_quit {
                return Ok(());
            }
            terminal.draw(|frame| render(frame, &mut self))?;
            if event::poll(Duration::from_millis(100))?
                && let Some(key) = event::read()?.as_key_press_event() {
                    self.handle_key(key);
                }
        }
    }
}

/// Leaves the TUI to run commands through `sudo` so it can ask for a password.
fn run_suspended(terminal: &mut DefaultTerminal, title: &str, commands: &[Vec<String>]) -> Result<()> {
    ratatui::restore();
    println!("\n{title}: this needs administrator rights.\n");
    for cmd in commands {
        println!("  sudo {}", cmd.join(" "));
    }
    println!();
    let _ = stdout().flush();

    let mut result = Ok(());
    for cmd in commands {
        match Command::new("sudo").args(cmd).status() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                result = Err(anyhow::anyhow!("`sudo {}` failed ({status})", cmd.join(" ")));
                break;
            }
            Err(e) => {
                result = Err(anyhow::anyhow!("could not run sudo: {e}"));
                break;
            }
        }
    }

    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen)?;
    terminal.clear()?;
    result
}
