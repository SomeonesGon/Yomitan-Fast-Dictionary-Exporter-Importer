use std::env;
use std::path::{Path, PathBuf};

/// The user's home folder.
pub fn home_dir() -> PathBuf {
    if let Some(home) = env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(home);
    }
    if cfg!(windows) {
        if let Some(profile) = env::var_os("USERPROFILE").filter(|h| !h.is_empty()) {
            return PathBuf::from(profile);
        }
        let drive = env::var_os("HOMEDRIVE").unwrap_or_default();
        let path = env::var_os("HOMEPATH").unwrap_or_default();
        if !path.is_empty() {
            return PathBuf::from(format!(
                "{}{}",
                drive.to_string_lossy(),
                path.to_string_lossy()
            ));
        }
    }
    #[cfg(unix)]
    {
        if let Some(home) = passwd_home_for_uid(unsafe { libc::geteuid() }) {
            return home;
        }
    }
    PathBuf::from("/")
}

/// Expand a leading `~` to the home folder.
pub fn expanduser(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    for sep in ["/", "\\"] {
        let prefix = format!("~{sep}");
        if let Some(rest) = raw.strip_prefix(&prefix) {
            return home_dir().join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Resolve a path to an absolute, normalized path when possible.
pub fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Parse `/etc/passwd` entries: (name, uid, home).
#[cfg(unix)]
pub fn passwd_entries() -> Vec<(String, u32, PathBuf)> {
    let mut result = Vec::new();
    let Ok(text) = std::fs::read_to_string("/etc/passwd") else {
        return result;
    };
    for line in text.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() < 6 {
            continue;
        }
        if let Ok(uid) = parts[2].parse::<u32>() {
            result.push((parts[0].to_string(), uid, PathBuf::from(parts[5])));
        }
    }
    result
}

#[cfg(unix)]
pub fn passwd_home_for_uid(uid: u32) -> Option<PathBuf> {
    passwd_entries()
        .into_iter()
        .find(|(_, u, _)| *u == uid)
        .map(|(_, _, home)| home)
}

#[cfg(unix)]
pub fn passwd_home_for_name(name: &str) -> Option<PathBuf> {
    passwd_entries()
        .into_iter()
        .find(|(n, _, _)| n == name)
        .map(|(_, _, home)| home)
}

/// True when the process runs as root (uid 0) on Unix.
pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_tilde() {
        let home = home_dir();
        assert_eq!(expanduser("~"), home);
        assert_eq!(expanduser("~/x/y"), home.join("x").join("y"));
        assert_eq!(expanduser("/tmp/x"), PathBuf::from("/tmp/x"));
    }
}
