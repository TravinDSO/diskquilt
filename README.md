# DiskQuilt

A disk-space viewer and cleaner for Windows, written in Rust. Every folder and file is a block sized by the
disk space it really uses.

![DiskQuilt showing a folder as blocks](docs/main.png)

## Run

Download `diskquilt.exe` from [Releases](https://github.com/TravinDSO/diskquilt/releases) and open it, optionally
with a drive or folder: `diskquilt.exe D:\`. It needs 64-bit Windows and no installation. There is no Mac or
Linux version. The file isn't signed, so Windows may warn about an unknown publisher the first time.

## Use

| Action | How |
| --- | --- |
| Look inside a folder | Double-click it, or Enter |
| Go back up | Backspace, or the path links under the toolbar |
| Select several items | Ctrl+click |
| Find files by name | Ctrl+F; matching blocks light up |
| See what changed since an earlier scan | What Grew |
| Find files with identical contents | Duplicates |
| Delete to the Recycle Bin | Del, or right-click |
| Rescan everything / one folder | F5 / right-click |
| Color by depth, file type or age | Setup |
| Turn zoom animation off | Setup (it also follows the Windows "Animation effects" switch) |

![Zooming into a folder and back out](docs/zoom.gif)

| What Grew | Duplicates |
| --- | --- |
| ![Changes since an earlier scan](docs/what-grew.png) | ![Files with identical contents](docs/duplicates.png) |

Deleting only moves things to the Recycle Bin, so space comes back after **Empty Bin**.

The picture follows changes on disk while the window is open. Duplicates are only listed; nothing is
selected or deleted unless you do it.

## Ask Claude or Codex about your files

Setup has buttons that copy the command to run once in a terminal:

    claude mcp add --scope user diskquilt "--" "<path>\diskquilt.exe" --mcp
    codex mcp add diskquilt "--" "<path>\diskquilt.exe" --mcp

The assistant can then scan, search, list the largest files, see what grew, find duplicates and point at things in
the window, which opens by itself if needed. It can suggest a cleanup, but that only opens the confirmation
dialog: nothing moves to the Recycle Bin until you press the button.

![An assistant's cleanup suggestion waiting for confirmation](docs/assistant.png)

The assistant sees file and folder names, sizes and dates, never file contents. Those names go to whichever AI
service it uses. The link accepts only programs running as you on this computer. Turn it off in Setup.

## Safety rules (`src/protect.rs`)

- Refused: drive roots, Windows and its contents, Program Files, user profile and
  Dropbox/OneDrive root folders, page and boot files, drives without a Recycle Bin.
- Warned: anything synced by Dropbox/OneDrive, installed programs, app data, system files.

## What sizes mean

- Size on disk, so sparse, compressed and online-only files count what they occupy.
- Hard-linked files count once. Junctions and symlinks are shown but not followed.
- "System and unreadable" is space in use that no visible file accounts for.
  Click "folders unreadable" to restart as administrator and see more.

## What it stores

The last 12 scans of each location, for What Grew, in `%LOCALAPPDATA%\DiskQuilt\history`
(about 11 MB per scan of a drive with 2.7 million files). It is safe to delete.

## Build

    cargo build --release
    cargo test
    cargo run --release --example scan_report -- C:\

Needs Rust 1.93 or later. The exe ends up in `target/release`.

`src/scan.rs` reads the disk, `tree.rs` holds the results, `layout.rs` computes the
blocks, `app.rs` is the window, `win.rs` wraps Windows APIs. `search.rs`, `history.rs`, `live.rs` and `dupes.rs`
are the features of those names; `mcp.rs` and `app/assist.rs` serve assistants.

## License

[MIT](LICENSE)
