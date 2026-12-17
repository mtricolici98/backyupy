use std::path::PathBuf;

use clap::Parser;

/// TUI to back up a folder to an external drive with rsync.
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    /// Folder to back up (defaults to your home folder)
    #[arg(short, long)]
    pub path: Option<PathBuf>,
}
