# DiskQuilt

A disk-space viewer and cleaner for Windows, macOS and Linux, written in Rust. Every folder and file is a block
sized by the disk space it really uses.

![DiskQuilt showing a folder as blocks](docs/main.png)

| macOS | Linux |
| --- | --- |
| ![DiskQuilt on macOS](docs/macos.png) | ![DiskQuilt on Linux](docs/linux.png) |

## Run

Download the file for your system from [Releases](https://github.com/TravinDSO/diskquilt/releases).

| System | File | Start it |
| --- | --- | --- |
| Windows, 64-bit | `diskquilt.exe` | Open it. There is nothing to install. |
| macOS 11 or later, Apple or Intel | `DiskQuilt-macos.zip` | Unzip, move DiskQuilt to Applications, open it. |
| Linux, glibc 2.35 or later | `diskquilt-linux-x86_64.tar.gz` or `-arm64` | Unpack and run `./diskquilt`. `./install.sh` adds it to your applications menu. |

You can also name a drive or folder to start with: `diskquilt.exe D:\` or `./diskquilt ~/Projects`.

The files aren't signed by a publisher the system knows, so the first time:

- **Windows** may warn about an unknown publisher.
- **macOS** refuses to open it. Go to System Settings > Privacy & Security, scroll down and choose Open Anyway.

macOS also asks before DiskQuilt may look into folders such as Documents. To see everything, and to empty the Trash
from DiskQuilt, turn on Full Disk Access for it in the same settings; clicking "folders unreadable" opens them.

## Use

On a Mac, read Cmd for Ctrl, and Trash for Recycle Bin. On Linux it is the Trash too.

| Action | How |
| --- | --- |
| Look inside a folder | Double-click it, or Enter |
| Go back up | Backspace, or the path links under the toolbar |
| Select several items | Ctrl+click |
| Find files by name | Ctrl+F; matching blocks light up |
| See what changed since an earlier scan | What Grew |
| Find files with identical contents | Duplicates |
| Delete to the Recycle Bin | Del (Cmd+Backspace on a Mac), or right-click |
| Rescan everything / one folder | F5 (Cmd+R on a Mac) / right-click |
| Color by depth, file type or age | Setup |
| Turn zoom animation off | Setup (it also follows the system's own setting) |

![Zooming into a folder and back out](docs/zoom.gif)

| What Grew | Duplicates |
| --- | --- |
| ![Changes since an earlier scan](docs/what-grew.png) | ![Files with identical contents](docs/duplicates.png) |

Deleting only moves things to the Recycle Bin, so space comes back after **Empty Bin**
(**Empty Trash** elsewhere).

The picture follows changes on disk while the window is open, except on Linux when a location has more folders
than the system lets a program watch. Duplicates are only listed; nothing is
selected or deleted unless you do it.

## Ask Claude or Codex about your files

Setup has buttons that copy the command to run once in a terminal (on a Mac, move the app to Applications first):

    claude mcp add --scope user diskquilt "--" "<path to diskquilt>" --mcp
    codex mcp add diskquilt "--" "<path to diskquilt>" --mcp

The assistant can then scan, search, list the largest files, see what grew, find duplicates and point at things in
the window, which opens by itself if needed. It can suggest a cleanup, but that only opens the confirmation
dialog: nothing moves to the Recycle Bin until you press the button.

![An assistant's cleanup suggestion waiting for confirmation](docs/assistant.png)

The assistant sees file and folder names, sizes and dates, never file contents. Those names go to whichever AI
service it uses. The link accepts only programs running as you on this computer. Turn it off in Setup.

## Safety rules (`src/protect/`)

- Refused on Windows: Windows and its contents, Program Files, page and boot files, drives without a Recycle Bin.
- Refused on macOS and Linux: system folders such as `/System`, `/usr` and `/etc`, your keys and passwords, the
  inside of a Photos library, and whatever is already in the Trash.
- Refused everywhere: whole drives, your home folder, and the top folder of Dropbox, OneDrive, iCloud and similar.
- Warned: anything synced by a cloud service, installed programs, app data, system files.

## What sizes mean

- Size on disk, so sparse, compressed and online-only files count what they occupy.
- Hard-linked files count once. Junctions, symlinks and other mounted drives are shown but not followed.
- Copies that share space on APFS or Btrfs each count in full, as the system reports them.
- "System and unreadable" is space in use that no visible file accounts for.
  On Windows, click "folders unreadable" to restart as administrator and see more.

## What it stores

The last 12 scans of each location, for What Grew (about 11 MB per scan of a drive with 2.7 million files). They are
safe to delete:

- Windows: `%LOCALAPPDATA%\DiskQuilt\history`
- macOS: `~/Library/Application Support/DiskQuilt/history`
- Linux: `~/.local/share/DiskQuilt/history`

## Build

    cargo build --release
    cargo test
    cargo run --release --example scan_report -- C:\

Needs Rust 1.93 or later. The program ends up in `target/release`. `packaging/` has the scripts that make the macOS
app and the Linux archive, and every push is built and tested on all three systems.

`src/scan.rs` reads the disk, `tree.rs` holds the results, `layout.rs` computes the
blocks, `app.rs` is the window. `sys.rs` and the `windows.rs` and `unix.rs` files hold what differs between systems. `search.rs`, `history.rs`, `live.rs` and `dupes.rs`
are the features of those names; `mcp.rs` and `app/assist.rs` serve assistants.

## License

[MIT](LICENSE)
