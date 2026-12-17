# Backyupy

This is supposed to be a small back-up tool that allows selecting files to include and ignore.

The idea is born from my small bash script that I had to call, with an ever increasing amount of files/folders to exclude, as I didn't want to move some files (e.g., projects that I have in git, media that is replaceable, downloads).

Backup itself is done via `rsync` with a future potential for `rclone` to be integrated to handle remote (cloud) back-up.

## Usage

```sh
cargo run --release -- --path ~/   # folder to back up, defaults to your home folder
```

1. **Source (left pane):** browse the folder, press `Space` to skip/include a file or folder. Skipped items are stored in `.bupyconfig` inside the source folder.
2. **Destination (right pane):** pick the backup drive. `Enter` mounts it if it isn't mounted yet (via `udisksctl`, or `sudo mount` if that's not possible; the TUI steps aside so `sudo` can ask for your password). Then browse to the folder that should hold the backup.
3. Press `c`, review the plan (toggle dry run with `d`, mirror mode with `x`) and confirm. The source is copied with `rsync` into `<chosen folder>/<source folder name>/`, with a progress bar.
4. When it's done you are offered to unmount the drive so it can be unplugged.

The last used drive and destination folder are remembered. Press `?` in the app for all keys.

On **WSL**, Windows drive letters (e.g. an external SSD showing up as `E:`) are listed too, and can be mounted with `mount -t drvfs`.

Requirements: `rsync` and `lsblk`; `udisksctl` (optional) for password-less mounting.
