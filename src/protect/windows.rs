use super::Verdict;
use std::path::{Path, PathBuf};

pub struct Rules {
    windows: PathBuf,
    /// These folders, and everything above them, may not be deleted.
    anchors: Vec<PathBuf>,
    programs: Vec<PathBuf>,
    app_data: Vec<PathBuf>,
    clouds: Vec<(&'static str, PathBuf)>,
}

fn lower(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().to_lowercase())
}

/// Files and folders Windows keeps at the root of a drive.
const ROOT_SYSTEM: &[&str] = &[
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    "bootmgr",
    "bootnxt",
    "boot",
    "efi",
    "recovery",
    "system volume information",
];

impl Rules {
    pub fn from_system() -> Self {
        Self::new(|v| std::env::var_os(v).map(PathBuf::from), crate::sys::cloud_roots())
    }

    /// Rules with only these places guarded.
    #[cfg(test)]
    pub fn for_test(system: Option<PathBuf>, home: Option<PathBuf>) -> Self {
        let get = |v: &str| match v {
            "SystemRoot" => system.clone(),
            "USERPROFILE" => home.clone(),
            _ => None,
        };
        Self::new(get, vec![])
    }

    pub fn new(env: impl Fn(&str) -> Option<PathBuf>, clouds: Vec<(&'static str, PathBuf)>) -> Self {
        let get = |names: &[&str]| -> Vec<PathBuf> { names.iter().filter_map(|n| env(n)).map(|p| lower(&p)).collect() };
        let windows = env("SystemRoot").map_or_else(|| PathBuf::from(r"c:\windows"), |p| lower(&p));
        let programs = get(&["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]);
        let app_data = get(&["ProgramData", "APPDATA", "LOCALAPPDATA"]);
        let clouds: Vec<_> = clouds.into_iter().map(|(n, p)| (n, lower(&p))).collect();
        let mut anchors = get(&["USERPROFILE", "PUBLIC"]);
        anchors.push(windows.clone());
        anchors.extend(programs.iter().chain(&app_data).cloned());
        anchors.extend(clouds.iter().map(|c| c.1.clone()));
        Rules { windows, anchors, programs, app_data, clouds }
    }

    pub fn check(&self, path: &Path, system_attribute: bool) -> Verdict {
        let p = lower(path);
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
        let (Some(name), Some(parent)) = (name, p.parent()) else {
            return Verdict::Block("A whole drive can't be deleted.".into());
        };
        let at_root = parent.parent().is_none();
        if at_root && name == "$recycle.bin" {
            return Verdict::Block("This is the Recycle Bin itself. Use Empty Bin instead.".into());
        }
        if at_root && ROOT_SYSTEM.contains(&name.as_str()) {
            return Verdict::Block("Windows needs this to start or run.".into());
        }
        if self.anchors.iter().any(|a| a.starts_with(&p)) {
            return Verdict::Block("Windows, your programs or your account depend on this folder. Pick something inside it.".into());
        }
        if p.starts_with(&self.windows) && !p.starts_with(self.windows.join("temp")) {
            return Verdict::Block("This belongs to Windows. Use Settings > System > Storage to clean it safely.".into());
        }

        let mut notes = Vec::new();
        if let Some((service, _)) = self.clouds.iter().find(|(_, root)| p.starts_with(root)) {
            notes.push(format!("Synced by {service}: it will also be removed from the cloud and your other devices."));
        }
        if self.programs.iter().any(|d| p.starts_with(d)) {
            notes.push("Part of an installed program. Uninstalling it in Settings is cleaner.".into());
        } else if self.app_data.iter().any(|d| p.starts_with(d)) {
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

    fn rules() -> Rules {
        Rules::new(
            |v| {
                Some(PathBuf::from(match v {
                    "SystemRoot" => r"C:\WINDOWS",
                    "ProgramFiles" => r"C:\Program Files",
                    "ProgramData" => r"C:\ProgramData",
                    "USERPROFILE" => r"C:\Users\me",
                    "LOCALAPPDATA" => r"C:\Users\me\AppData\Local",
                    _ => return None,
                }))
            },
            vec![("Dropbox", PathBuf::from(r"D:\My Dropbox"))],
        )
    }

    #[test]
    fn blocks_critical_paths() {
        for p in [
            r"C:\", r"D:\", r"C:\Windows", r"c:\windows\System32\ntdll.dll", r"C:\Program Files", r"C:\Users",
            r"C:\Users\me", r"C:\Users\me\AppData", r"C:\pagefile.sys", r"D:\System Volume Information",
            r"C:\$Recycle.Bin", r"D:\My Dropbox",
        ] {
            assert!(matches!(rules().check(Path::new(p), false), Verdict::Block(_)), "{p}");
        }
    }

    #[test]
    fn warns_and_allows() {
        let r = rules();
        let warn = |p: &str| match r.check(Path::new(p), false) {
            Verdict::Warn(w) => w,
            v => panic!("{p}: {v:?}"),
        };
        assert!(warn(r"D:\my dropbox\old.zip").contains("Dropbox"));
        assert!(warn(r"C:\Program Files\App").contains("Uninstalling"));
        assert!(warn(r"C:\Users\me\AppData\Local\App\cache").contains("settings"));
        for p in [r"C:\Users\me\Downloads\x.iso", r"C:\Windows\Temp\x", r"C:\Windowsish", r"D:\stuff\pagefile.sys"] {
            assert_eq!(r.check(Path::new(p), false), Verdict::Allow, "{p}");
        }
        assert!(matches!(r.check(Path::new(r"D:\odd.sys"), true), Verdict::Warn(_)));
    }
}
