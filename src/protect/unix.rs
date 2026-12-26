use super::Verdict;
use std::path::{Path, PathBuf};

pub struct Rules {
    mac: bool,
    home: Option<PathBuf>,
    /// These belong to the system, with everything inside.
    system: Vec<PathBuf>,
    /// Parts of the above that people and programs may fill and clean.
    open: &'static [&'static str],
    /// These folders, and everything above them, may not be deleted.
    anchors: Vec<PathBuf>,
    /// Keys and passwords.
    secrets: Vec<PathBuf>,
    /// Programs keep settings and data here.
    app_data: Vec<PathBuf>,
    /// Programs keep only copies here, which they can make again.
    caches: Vec<PathBuf>,
    clouds: Vec<(&'static str, PathBuf)>,
}

const LINUX_SYSTEM: &[&str] = &[
    "/bin", "/boot", "/dev", "/efi", "/etc", "/lib", "/lib32", "/lib64", "/libx32", "/lost+found", "/nix", "/ostree",
    "/proc", "/root", "/run", "/sbin", "/snap", "/swap.img", "/swapfile", "/sys", "/sysroot", "/usr", "/var",
];
const MAC_SYSTEM: &[&str] = &[
    "/.vol", "/bin", "/cores", "/dev", "/etc", "/private", "/sbin", "/system", "/tmp", "/usr", "/var",
];
const OPEN: &[&str] = &[
    "/private/tmp", "/private/var/folders", "/private/var/tmp", "/tmp", "/usr/local", "/var/cache", "/var/crash",
    "/var/log", "/var/tmp",
];
const ANCHORS: &[&str] = &[
    "/applications", "/home", "/library", "/media", "/mnt", "/opt", "/opt/homebrew", "/srv", "/users", "/volumes",
];

impl Rules {
    pub fn from_system() -> Self {
        let home = std::env::var_os("HOME").map(|h| crate::sys::resolve(h.into()));
        Self::new(cfg!(target_os = "macos"), home, crate::sys::cloud_roots())
    }

    /// Rules with only these places guarded.
    #[cfg(test)]
    pub fn for_test(system: Option<PathBuf>, home: Option<PathBuf>) -> Self {
        let mut rules = Self::new(cfg!(target_os = "macos"), home, vec![]);
        rules.system = system.iter().map(|p| rules.fold(p)).collect();
        // Tests run in the temporary folder, which is one of these.
        rules.open = &[];
        rules
    }

    pub fn new(mac: bool, home: Option<PathBuf>, clouds: Vec<(&'static str, PathBuf)>) -> Self {
        let mut rules = Rules {
            mac,
            home: None,
            system: if mac { MAC_SYSTEM } else { LINUX_SYSTEM }.iter().map(PathBuf::from).collect(),
            open: OPEN,
            anchors: ANCHORS.iter().chain(OPEN).map(PathBuf::from).collect(),
            secrets: Vec::new(),
            app_data: Vec::new(),
            caches: Vec::new(),
            clouds: Vec::new(),
        };
        rules.clouds = clouds.iter().map(|(n, p)| (*n, rules.fold(p))).collect();
        rules.anchors.extend(rules.clouds.iter().map(|c| c.1.clone()));
        if mac {
            rules.app_data.push("/library".into());
        }
        let Some(home) = home.map(|h| rules.fold(&h)).filter(|h| h.parent().is_some()) else { return rules };
        let within = |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|n| home.join(n)).collect() };
        rules.secrets = within(&[".ssh", ".gnupg", ".password-store", "library/keychains", ".local/share/keyrings"]);
        rules.app_data.extend(within(&["library", ".config", ".local", ".var"]));
        rules.caches = within(&["library/caches", ".cache"]);
        rules.anchors.extend(within(&[".local/share", ".var/app", "library/application support", "library/containers"]));
        rules.anchors.extend(rules.app_data.iter().chain(&rules.caches).cloned());
        rules.anchors.push(home.clone());
        rules.home = Some(home);
        rules
    }

    /// Macs usually ignore letter case.
    fn fold(&self, p: &Path) -> PathBuf {
        if self.mac { p.to_string_lossy().to_lowercase().into() } else { p.to_path_buf() }
    }

    pub fn check(&self, path: &Path, system_attribute: bool) -> Verdict {
        let block = |why: &str| Verdict::Block(why.into());
        let p = self.fold(path);
        if p.parent().is_none() {
            return block("A whole drive can't be deleted.");
        }
        let names: Vec<String> = p.iter().map(|n| n.to_string_lossy().into_owned()).collect();
        let is_trash = |n: &String| n == ".trash" || n == ".Trash" || n == ".Trashes" || n == ".trashes" || n.starts_with(".Trash-");
        let own_trash = self.home.as_ref().is_some_and(|h| p.starts_with(h.join(".local/share/Trash")));
        if own_trash || names.iter().any(is_trash) {
            return block("This is the Trash itself, or already in it. Use Empty Trash instead.");
        }
        if self.anchors.iter().any(|a| a.starts_with(&p)) {
            return block("The system, your programs or your account depend on this folder. Pick something inside it.");
        }
        if self.system.iter().any(|s| p.starts_with(s)) && !self.open.iter().any(|o| p.starts_with(o)) {
            return block(if self.mac {
                "This belongs to macOS. Use System Settings > General > Storage to clean it safely."
            } else {
                "This belongs to the system. Use your package manager to clean it safely."
            });
        }
        if self.secrets.iter().any(|s| p.starts_with(s)) {
            return block("Your keys and passwords are stored here. Losing them could lock you out.");
        }
        // Everything around the item itself.
        let around = &names[..names.len() - 1];
        if around.iter().any(|n| n.ends_with(".photoslibrary")) {
            return block("This is inside a Photos library, which would break. Delete pictures in the Photos app instead.");
        }

        let mut notes = Vec::new();
        if let Some((service, _)) = self.clouds.iter().find(|(_, root)| p.starts_with(root)) {
            notes.push(format!("Synced by {service}: it will also be removed from the cloud and your other devices."));
        }
        let cached = self.caches.iter().any(|d| p.starts_with(d));
        let hidden = self.home.as_ref().and_then(|h| p.strip_prefix(h).ok()).is_some_and(|r| r.to_string_lossy().starts_with('.'));
        if self.mac && around.iter().any(|n| n.ends_with(".app")) {
            notes.push("Part of an app, which would stop working. Delete the whole app instead.".into());
        } else if p.starts_with("/usr/local") || p.starts_with("/opt") {
            notes.push("Part of an installed program. Uninstalling it is cleaner.".into());
        } else if p.starts_with("/var") || p.starts_with("/private/var") {
            notes.push("Written by the system or a program, which may still be using it.".into());
        } else if !cached && (hidden || self.app_data.iter().any(|d| p.starts_with(d))) {
            notes.push("Data belonging to an installed program, which may lose settings or stop working.".into());
        }
        if system_attribute {
            notes.push("Marked as a system file.".into());
        }
        if notes.is_empty() { Verdict::Allow } else { Verdict::Warn(notes.join(" ")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked(r: &Rules, p: &str) {
        assert!(matches!(r.check(Path::new(p), false), Verdict::Block(_)), "{p}: {:?}", r.check(Path::new(p), false));
    }

    fn warned(r: &Rules, p: &str, about: &str) {
        match r.check(Path::new(p), false) {
            Verdict::Warn(w) => assert!(w.contains(about), "{p}: {w}"),
            v => panic!("{p}: {v:?}"),
        }
    }

    #[test]
    fn mac() {
        let r = Rules::new(true, Some("/Users/Me".into()), vec![("iCloud", "/Users/Me/Library/Mobile Documents".into())]);
        for p in [
            "/", "/System", "/System/Library/Fonts", "/usr/bin/ls", "/private/var/db/x", "/private/var/vm/sleepimage",
            "/private", "/private/var", "/Applications", "/Library", "/Users", "/Users/Me", "/users/me", "/Users/Me/Library",
            "/Users/Me/Library/Caches", "/Users/Me/Library/Mobile Documents", "/Users/Me/.ssh/id", "/Volumes",
            "/Users/Me/Library/Keychains/login.keychain-db", "/Users/Me/.Trash", "/Users/Me/.Trash/x", "/Volumes/USB/.Trashes",
            "/Users/Me/Pictures/Photos Library.photoslibrary/originals/1", "/etc", "/tmp",
        ] {
            blocked(&r, p);
        }
        warned(&r, "/Users/Me/Library/Mobile Documents/x", "iCloud");
        warned(&r, "/Users/Me/Library/Application Support/App", "settings");
        warned(&r, "/Library/Application Support/App", "settings");
        warned(&r, "/Applications/A.app/Contents/x", "whole app");
        warned(&r, "/Users/Me/.cargo", "settings");
        warned(&r, "/opt/homebrew/Cellar/x", "Uninstalling");
        warned(&r, "/private/var/folders/ab/x", "still be using");
        for p in [
            "/Users/Me/Downloads/x.iso", "/Applications/A.app", "/Users/Me/Library/Caches/x", "/Volumes/USB/old",
            "/Users/Me/Pictures/Photos Library.photoslibrary", "/private/tmp/x", "/Users/Me/usr/x",
        ] {
            assert_eq!(r.check(Path::new(p), false), Verdict::Allow, "{p}");
        }
    }

    #[test]
    fn linux() {
        let r = Rules::new(false, Some("/home/me".into()), vec![("Dropbox", "/home/me/Dropbox".into())]);
        for p in [
            "/", "/usr", "/usr/lib/x.so", "/usr/local", "/etc/fstab", "/boot/vmlinuz", "/var", "/var/lib/docker", "/var/log",
            "/home", "/home/me", "/home/me/Dropbox", "/home/me/.config", "/home/me/.local/share", "/home/me/.gnupg/x",
            "/home/me/.local/share/Trash/files/x", "/mnt/usb/.Trash-1000/files", "/mnt", "/swapfile", "/proc/1", "/tmp",
        ] {
            blocked(&r, p);
        }
        warned(&r, "/home/me/Dropbox/x", "Dropbox");
        warned(&r, "/home/me/.local/share/Steam", "settings");
        warned(&r, "/var/log/big.log", "still be using");
        warned(&r, "/usr/local/bin/x", "Uninstalling");
        for p in ["/home/me/Downloads/x.iso", "/home/me/.cache/x", "/mnt/usb/old", "/srv/x", "/tmp/x", "/home/Me/.config", "/usrlocal"] {
            assert_eq!(r.check(Path::new(p), false), Verdict::Allow, "{p}");
        }
        assert!(matches!(r.check(Path::new("/home/me/x"), true), Verdict::Warn(_)));
    }
}
