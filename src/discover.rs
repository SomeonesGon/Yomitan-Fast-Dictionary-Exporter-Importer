//! Finds Yomitan's IndexedDB database in Firefox-based browser profiles.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};

use crate::util;

/// Write a log line to the user.
pub type Logger<'a> = &'a mut dyn FnMut(&str);

const BROWSER_DIR_NAMES: &[&str] = &[
    ".mozilla",
    ".zen",
    ".librewolf",
    ".waterfox",
    ".floorp",
    ".mullvad",
    ".tb",
    ".tor-browser",
    ".pulse",
    ".basilisk",
    ".mercury",
    ".icecat",
    ".iceweasel",
    ".libre",
    ".ghostery",
    ".firedragon",
    ".cachy",
    ".abrowser",
    ".wmfox",
];

const SKIP_DIRS: &[&str] = &[
    ".cache",
    ".git",
    ".npm",
    ".cargo",
    ".rustup",
    ".wine",
    "node_modules",
    "Crash Reports",
    "Pending Pings",
];

fn column_text(row: &rusqlite::Row, index: usize) -> rusqlite::Result<String> {
    Ok(match row.get_ref(index)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            String::from_utf8_lossy(bytes).into_owned()
        }
        _ => String::new(),
    })
}

fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
}

/// True when the SQLite file is Yomitan's "dict" IndexedDB database.
pub fn is_yomitan_db(path: &Path) -> bool {
    let Ok(conn) = open_read_only(path) else {
        return false;
    };
    let db_name: rusqlite::Result<String> =
        conn.query_row("SELECT name FROM database", [], |r| column_text(r, 0));
    if db_name.as_deref().ok() != Some("dict") {
        return false;
    }
    let Ok(mut stmt) = conn.prepare("SELECT name FROM object_store") else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| column_text(r, 0)) else {
        return false;
    };
    for name in rows.flatten() {
        if matches!(
            name.as_str(),
            "dictionaries" | "terms" | "kanji" | "termMeta"
        ) {
            return true;
        }
    }
    false
}

fn push_sqlite_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "sqlite"))
        .collect();
    files.sort();
    out.extend(files);
}

/// Collect candidate `idb/*.sqlite` files below a profile folder.
fn candidates_under(root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut found_standard = false;
    for kind in ["default", "permanent", "temporary"] {
        let storage = root.join("storage").join(kind);
        let Ok(entries) = fs::read_dir(&storage) else {
            continue;
        };
        let mut ext_dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .map(|n| n.to_string_lossy().starts_with("moz-extension+++"))
                        .unwrap_or(false)
            })
            .collect();
        ext_dirs.sort();
        for ext in ext_dirs {
            let before = candidates.len();
            push_sqlite_files(&ext.join("idb"), &mut candidates);
            if candidates.len() > before {
                found_standard = true;
            }
        }
    }
    if found_standard {
        return candidates;
    }
    // Also allow pointing at the storage/default folder itself, or a profile
    // layout that differs.
    if let Ok(entries) = fs::read_dir(root) {
        let mut ext_dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .map(|n| n.to_string_lossy().starts_with("moz-extension+++"))
                        .unwrap_or(false)
            })
            .collect();
        ext_dirs.sort();
        for ext in ext_dirs {
            push_sqlite_files(&ext.join("idb"), &mut candidates);
        }
    }
    if candidates.is_empty() {
        push_sqlite_files(&root.join("idb"), &mut candidates);
    }
    if candidates.is_empty() {
        // Recursively look for any idb/*.sqlite file.
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                if file_type.is_dir() {
                    stack.push(path);
                } else if file_type.is_file()
                    && dir.file_name().is_some_and(|n| n == "idb")
                    && path.extension().is_some_and(|e| e == "sqlite")
                {
                    candidates.push(path);
                }
            }
        }
        candidates.sort();
    }
    candidates
}

/// Find Yomitan databases in a profile folder, a storage folder, or a file.
pub fn find_databases_in(path: &Path) -> Vec<PathBuf> {
    if path.is_file() {
        return if is_yomitan_db(path) {
            vec![path.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    let candidates = candidates_under(path);
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for candidate in candidates {
        let resolved = util::resolve_path(&candidate);
        if !seen.insert(resolved.clone()) {
            continue;
        }
        if is_yomitan_db(&resolved) {
            found.push(candidate);
        }
    }
    found
}

/// Read profiles.ini / installs.ini so custom profile locations are found.
pub fn ini_profile_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for ini_name in ["profiles.ini", "installs.ini"] {
        let ini_path = root.join(ini_name);
        if !ini_path.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&ini_path) else {
            continue;
        };
        let mut sections: Vec<Vec<(String, String)>> = Vec::new();
        let mut section: Vec<(String, String)> = Vec::new();
        for line in text.lines().chain(std::iter::once("")) {
            let line = line.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                if !section.is_empty() {
                    sections.push(std::mem::take(&mut section));
                }
            } else if let Some((key, value)) = line.split_once('=') {
                let key = key.trim().to_string();
                let value = value.trim().to_string();
                if let Some(slot) = section.iter_mut().find(|(k, _)| *k == key) {
                    slot.1 = value;
                } else {
                    section.push((key, value));
                }
            }
        }
        if !section.is_empty() {
            sections.push(section);
        }
        for values in sections {
            let get = |name: &str| -> Option<&str> {
                values
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.as_str())
            };
            let Some(raw) = get("Path").filter(|v| !v.is_empty()) else {
                continue;
            };
            let is_relative = get("IsRelative").unwrap_or("1");
            if is_relative == "1" && !raw.contains('/') && !raw.contains(':') {
                paths.push(root.join(raw));
            } else {
                paths.push(util::expanduser(raw));
            }
        }
    }
    paths
}

/// Homes to search. When run as root (for example with sudo), also search the
/// normal user's home, because the browser profiles are there.
pub fn home_dirs() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut homes = vec![util::home_dir()];
    #[cfg(unix)]
    if util::is_root() {
        let mut candidates: Vec<PathBuf> = Vec::new();
        let sudo_user = env::var("SUDO_USER")
            .ok()
            .or_else(|| env::var("DOAS_USER").ok());
        if let Some(user) = sudo_user.filter(|u| !u.is_empty() && u != "root") {
            if let Some(home) = util::passwd_home_for_name(&user) {
                candidates.push(home);
            }
        }
        for (name, uid, home) in util::passwd_entries() {
            let _ = name;
            if uid >= 1000
                && uid != 65534
                && home.to_string_lossy().starts_with("/home/")
                && home.is_dir()
            {
                candidates.push(home);
            }
        }
        for candidate in candidates {
            if !homes.contains(&candidate) && candidate.is_dir() {
                homes.push(candidate);
            }
        }
    }
    homes
}

/// Home folder for default output paths. Use the normal user's home when the
/// app runs as root with sudo, so the user can find the files.
pub fn output_home() -> PathBuf {
    #[cfg(unix)]
    if util::is_root() {
        let sudo_user = env::var("SUDO_USER")
            .ok()
            .or_else(|| env::var("DOAS_USER").ok());
        if let Some(user) = sudo_user.filter(|u| !u.is_empty() && u != "root") {
            if let Some(home) = util::passwd_home_for_name(&user) {
                return home;
            }
        }
        for (_, uid, home) in util::passwd_entries() {
            if uid >= 1000
                && uid != 65534
                && home.to_string_lossy().starts_with("/home/")
                && home.is_dir()
            {
                return home;
            }
        }
    }
    util::home_dir()
}

/// When run with sudo, give the output back to the normal user.
pub fn fix_output_owner(path: &Path) {
    #[cfg(unix)]
    {
        if !util::is_root() {
            return;
        }
        let Some(user) = env::var("SUDO_USER")
            .ok()
            .filter(|u| !u.is_empty() && u != "root")
        else {
            return;
        };
        let uid = match util::passwd_entries()
            .into_iter()
            .find(|(n, _, _)| *n == user)
        {
            Some((_, uid, _)) => uid,
            None => return,
        };
        // Look up the group id too (usually the same as the user's primary gid).
        let gid = passwd_gid_for_uid(uid).unwrap_or(uid);
        let mut targets = vec![path.to_path_buf()];
        if path.is_dir() {
            collect_tree(path, &mut targets);
        }
        for target in targets {
            if let Ok(c_path) = std::ffi::CString::new(target.as_os_str().as_encoded_bytes()) {
                let _ = unsafe { libc::chown(c_path.as_ptr(), uid, gid) };
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(unix)]
fn passwd_gid_for_uid(uid: u32) -> Option<u32> {
    let text = fs::read_to_string("/etc/passwd").ok()?;
    for line in text.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 4 && parts[2].parse::<u32>().ok() == Some(uid) {
            return parts[3].parse::<u32>().ok();
        }
    }
    None
}

#[cfg(unix)]
fn collect_tree(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.push(path.clone());
            collect_tree(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn discover_walk(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    found: &mut Vec<PathBuf>,
    stack: &mut Vec<(PathBuf, usize)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let Ok(ft) = fs::symlink_metadata(p) else {
                return false;
            };
            ft.is_dir()
                && !ft.file_type().is_symlink()
                && p.file_name()
                    .map(|n| !SKIP_DIRS.contains(&&*n.to_string_lossy()))
                    .unwrap_or(true)
        })
        .collect();
    children.sort();
    for entry in children {
        let name = entry
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if BROWSER_DIR_NAMES.contains(&name.as_str()) {
            if name == ".mozilla" {
                found.push(entry.join("firefox"));
                found.push(entry.join("seamonkey"));
            } else {
                found.push(entry);
            }
            continue;
        }
        if entry.join("profiles.ini").is_file() || entry.join("installs.ini").is_file() {
            found.push(entry);
            continue;
        }
        if depth < max_depth {
            stack.push((entry, depth + 1));
        }
    }
}

fn discover_profile_dirs(base: &Path, max_depth: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = Vec::new();
    discover_walk(base, 1, max_depth, &mut found, &mut stack);
    while let Some((dir, depth)) = stack.pop() {
        discover_walk(&dir, depth, max_depth, &mut found, &mut stack);
    }
    found
}

fn recursive_profile_inis(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.join("profiles.ini").is_file() || path.join("installs.ini").is_file() {
                out.push(path.clone());
            }
            recursive_profile_inis(&path, out);
        }
    }
}

/// All profile folders to search for one home folder.
pub fn profile_dirs_for_home(home: &Path) -> Vec<PathBuf> {
    let relative_roots = [
        // Firefox
        ".mozilla/firefox",
        ".config/mozilla/firefox",
        ".mozilla/seamonkey",
        "snap/firefox/common/.mozilla/firefox",
        // Zen Browser
        ".zen",
        "snap/zen-browser/common/.zen",
        "snap/zen/common/.zen",
        // Other Firefox-based browsers
        ".librewolf",
        "snap/librewolf/common/.librewolf",
        ".waterfox",
        ".waterfox/Profiles",
        ".floorp",
        ".mullvad",
        ".mullvad/mullvad-browser",
        ".pulse",
        ".basilisk",
        ".mercury",
        ".icecat",
        ".iceweasel",
        ".ghostery",
        ".firedragon",
        ".abrowser",
        // Tor Browser
        ".tb/tor-browser/Browser/TorBrowser/Data/Browser",
        ".tor-browser/app/Browser/TorBrowser/Data/Browser",
        "tor-browser/app/Browser/TorBrowser/Data/Browser",
        "tor-browser/Browser/TorBrowser/Data/Browser",
        // Flatpak browsers
        ".var/app/org.mozilla.firefox/.mozilla/firefox",
        ".var/app/app.zen_browser.zen/.zen",
        ".var/app/io.github.zen_browser.zen/.zen",
        ".var/app/io.gitlab.librewolf-community/.librewolf",
        ".var/app/net.waterfox.waterfox/.waterfox",
        ".var/app/one.ablaze.floorp/.floorp",
        ".var/app/org.torproject.torbrowser-launcher/.tb/tor-browser/Browser/TorBrowser/Data/Browser",
        ".var/app/net.mullvad.MullvadBrowser/.mullvad/mullvad-browser",
        // macOS
        "Library/Application Support/Firefox",
        "Library/Application Support/Firefox/Profiles",
        "Library/Application Support/zen",
        "Library/Application Support/zen/Profiles",
        "Library/Application Support/LibreWolf",
        "Library/Application Support/LibreWolf/Profiles",
        "Library/Application Support/Waterfox",
        "Library/Application Support/Waterfox/Profiles",
        "Library/Application Support/Floorp",
        "Library/Application Support/Floorp/Profiles",
        "Library/Application Support/MullvadBrowser",
        "Library/Application Support/MullvadBrowser/Profiles",
        "Library/Application Support/TorBrowser-Data/Browser",
        "Library/Application Support/TorBrowser-Data/Browser/Profiles",
    ];
    let xdg_config = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let appdata = env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let localappdata = env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let mut roots: Vec<PathBuf> = relative_roots.iter().map(|r| home.join(r)).collect();
    let mut ini_roots: Vec<PathBuf> = vec![
        home.join(".mozilla/firefox"),
        home.join(".config/mozilla/firefox"),
        xdg_config.join("mozilla/firefox"),
        home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
        home.join("snap/firefox/common/.mozilla/firefox"),
        home.join(".zen"),
        home.join(".var/app/app.zen_browser.zen/.zen"),
        home.join(".var/app/io.github.zen_browser.zen/.zen"),
        home.join(".librewolf"),
        home.join(".var/app/io.gitlab.librewolf-community/.librewolf"),
        home.join(".waterfox"),
        home.join(".var/app/net.waterfox.waterfox/.waterfox"),
        home.join(".floorp"),
        home.join(".var/app/one.ablaze.floorp/.floorp"),
        home.join(".mullvad/mullvad-browser"),
        home.join("Library/Application Support/Firefox"),
        home.join("Library/Application Support/zen"),
        home.join("Library/Application Support/LibreWolf"),
        home.join("Library/Application Support/Waterfox"),
        home.join("Library/Application Support/Floorp"),
        home.join("Library/Application Support/MullvadBrowser"),
        home.join("Library/Application Support/TorBrowser-Data/Browser"),
    ];
    if let Some(appdata_path) = &appdata {
        for rel in [
            "Mozilla/Firefox",
            "Mozilla/Firefox/Profiles",
            "zen",
            "zen/Profiles",
            "LibreWolf",
            "LibreWolf/Profiles",
            "Waterfox",
            "Waterfox/Profiles",
            "Floorp",
            "Floorp/Profiles",
            "Mullvad",
            "Mullvad/Profiles",
            "Tor Browser/Browser/TorBrowser/Data/Browser",
        ] {
            let path = appdata_path.join(rel);
            roots.push(path.clone());
            ini_roots.push(path);
        }
    }
    if let Some(local_path) = &localappdata {
        for rel in ["Mozilla/Firefox/Profiles", "zen/Profiles", "zen"] {
            roots.push(local_path.join(rel));
        }
        let packages = local_path.join("Packages");
        if let Ok(entries) = fs::read_dir(&packages) {
            let mut package_dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            package_dirs.sort();
            for package in package_dirs {
                let name = package
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if ![
                    "firefox",
                    "zen",
                    "librewolf",
                    "waterfox",
                    "floorp",
                    "mullvad",
                    "tor",
                ]
                .iter()
                .any(|key| name.contains(key))
                {
                    continue;
                }
                let profiles_dir = package.join("LocalCache/Roaming/Mozilla/Firefox/Profiles");
                if profiles_dir.is_dir() {
                    roots.push(profiles_dir.clone());
                    ini_roots.push(profiles_dir);
                }
                if package.is_dir() {
                    recursive_profile_inis(&package, &mut ini_roots);
                }
            }
        }
    }

    // Look through flatpak, snap, and the home folder for any other
    // Firefox-based browser folders.
    let mut profile_roots: Vec<PathBuf> = Vec::new();
    for (sweep_base, depth) in [
        (home.join(".var/app"), 3usize),
        (home.join("snap"), 4usize),
        (home.to_path_buf(), 2usize),
        (xdg_config.clone(), 2usize),
    ] {
        if sweep_base.is_dir() {
            profile_roots.extend(discover_profile_dirs(&sweep_base, depth));
        }
    }
    if let Some(appdata_path) = &appdata {
        if appdata_path.is_dir() {
            profile_roots.extend(discover_profile_dirs(appdata_path, 2));
        }
    }
    let mac_support = home.join("Library/Application Support");
    if mac_support.is_dir() {
        profile_roots.extend(discover_profile_dirs(&mac_support, 2));
    }
    profile_roots.extend(roots);
    profile_roots.extend(ini_roots);

    let mut result: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let add = |path: PathBuf, result: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>| {
        if !path.is_dir() {
            return;
        }
        let key = util::resolve_path(&path);
        if seen.insert(key) {
            result.push(path);
        }
    };
    for base in &profile_roots {
        if !base.is_dir() {
            continue;
        }
        if base.join("profiles.ini").is_file() || base.join("installs.ini").is_file() {
            for path in ini_profile_paths(base) {
                add(path, &mut result, &mut seen);
            }
        }
        if base.join("storage").is_dir() || base.join("idb").is_dir() {
            add(base.clone(), &mut result, &mut seen);
        }
        if let Ok(entries) = fs::read_dir(base) {
            let mut children: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .map(|n| !SKIP_DIRS.contains(&&*n.to_string_lossy()))
                            .unwrap_or(true)
                })
                .collect();
            children.sort();
            for child in children {
                add(child, &mut result, &mut seen);
            }
        }
    }
    result
}

fn scan_home_for_yomitan(home: &Path) -> Vec<PathBuf> {
    let skip = [
        ".cache",
        ".git",
        ".npm",
        ".cargo",
        ".rustup",
        ".wine",
        "node_modules",
        "Trash",
        ".Trash-1000",
    ];
    let max_depth = 12usize;
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(home.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if dir
            .file_name()
            .map(|n| n.to_string_lossy().starts_with("moz-extension+++"))
            .unwrap_or(false)
        {
            let idb = dir.join("idb");
            if idb.is_dir() {
                let mut dbs: Vec<PathBuf> = fs::read_dir(&idb)
                    .map(|entries| {
                        entries
                            .flatten()
                            .map(|e| e.path())
                            .filter(|p| p.extension().is_some_and(|e| e == "sqlite"))
                            .collect()
                    })
                    .unwrap_or_default();
                dbs.sort();
                for db in dbs {
                    if is_yomitan_db(&db) {
                        found.push(util::resolve_path(&db));
                    }
                }
            }
            continue;
        }
        if depth >= max_depth {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if skip.contains(&name.as_str()) {
                    continue;
                }
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    found
}

/// All profile folders to search on this computer.
pub fn default_profile_dirs(log: Logger) -> Vec<PathBuf> {
    let homes = home_dirs();
    let mut result: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for home in &homes {
        for path in profile_dirs_for_home(home) {
            let key = util::resolve_path(&path);
            if seen.insert(key) {
                result.push(path);
            }
        }
    }
    if util::is_root() && homes.len() > 1 {
        let extra = homes[1..]
            .iter()
            .map(|h| h.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        log(&format!(
            "Running as root; also searching the user's profile folders in {extra}"
        ));
    }
    result
}

/// Find all Yomitan databases, sorted with the most recently modified first.
pub fn find_all_databases(profile: Option<&str>, log: Logger) -> Result<Vec<PathBuf>, String> {
    let mut found: Vec<PathBuf> = Vec::new();
    if let Some(profile) = profile {
        let path = util::expanduser(profile);
        if !path.exists() {
            return Err(format!("Path does not exist: {}", path.display()));
        }
        found = find_databases_in(&path);
    } else {
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for dir_path in default_profile_dirs(log) {
            for candidate in find_databases_in(&dir_path) {
                let resolved = util::resolve_path(&candidate);
                if seen.insert(resolved.clone()) {
                    found.push(resolved);
                }
            }
        }
        if found.is_empty() {
            // Last resort: look through the home folder for a Yomitan database.
            for home in home_dirs() {
                found = scan_home_for_yomitan(&home);
                if !found.is_empty() {
                    break;
                }
            }
        }
    }
    if found.is_empty() {
        return Err(
            "No Yomitan dictionary database found in the browser profiles (Firefox, Zen, \
             LibreWolf, Waterfox, Floorp, Tor Browser, and other Firefox-based browsers). \
             Make sure Yomitan is installed in the browser and has at least one dictionary. \
             If your browser is in another place, pass its profile folder with --profile \
             (for example ~/.mozilla/firefox/xxxxx.default-release)."
                .to_string(),
        );
    }
    if found.len() > 1 {
        found.sort_by(|a, b| {
            let ta = fs::metadata(a)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let tb = fs::metadata(b)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            tb.cmp(&ta)
        });
    }
    Ok(found)
}

/// Find the Yomitan database. When several exist, use the newest one.
pub fn find_database(profile: Option<&str>, log: Logger) -> Result<PathBuf, String> {
    let mut found = find_all_databases(profile, log)?;
    if found.len() > 1 {
        if profile.is_some() {
            let lines = found
                .iter()
                .map(|p| format!("  {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(format!(
                "Found more than one Yomitan dictionary database. Choose one:\n{lines}\nPass the profile folder with --profile."
            ));
        }
        let lines = found
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n");
        log(&format!(
            "Found several Yomitan databases; using the newest one:\n{lines}"
        ));
    }
    Ok(found.remove(0))
}
