//! Named profiles: "save this look, put it back later".
//!
//! LG's OnScreen Control for Windows calls this "My Profile" and can export a monitor's
//! settings to a file and import them again. This app keeps the same idea in a smaller
//! shape: named profiles in one JSON file, no import or export of LG's own profile files.
//!
//! File safety:
//! * a file that fails to parse is moved to `profiles.json.bad` before the app falls
//!   back to an empty store, and it is never silently overwritten on the next save;
//! * saves go through a `.tmp` file plus `fs::rename`, so a crash mid-write cannot
//!   leave a half-written store.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    /// VCP code -> value. Only codes this build may write through the ordinary path
    /// ever get stored; the UI leaves out 0x15 (picture mode). A profile that was
    /// hand-edited or saved by an older build can still contain other codes, such as
    /// 0x60 (input source, which this app no longer writes) - `ui::App::apply_profile`
    /// skips every code `codes::check_write` refuses.
    pub values: BTreeMap<u16, u16>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Store {
    pub profiles: Vec<Profile>,
    // There is no stored "autostart" flag. The Settings box reads whether the login
    // entry exists (`App::autostart_path`); an `"autostart"` key from an older file is
    // ignored on load (serde skips unknown keys here) and dropped at the next save.
    /// "Show diagnostics" switch: adds the Advanced readout page.
    #[serde(default)]
    pub diagnostics: bool,
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".config"));
    base.join("softknob")
}

pub fn store_path() -> PathBuf {
    config_dir().join("profiles.json")
}

/// The login autostart entry's path. `App` is handed this path at construction: a
/// normal run gets the real one, `--self-test` and `--screenshot` get one inside the
/// stand-in's private folder, so no check ever touches the user's real config or real
/// login entry.
pub fn autostart_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".config"));
    base.join("autostart").join("io.github.elienop.SoftKnob.desktop")
}

/// Load one file (there is no "load the default path" wrapper on purpose: an App
/// is *handed* its store path). Only `NotFound` means "no profiles yet"; any other
/// read error (one non-UTF-8 byte gives `InvalidData`, a permission change gives
/// `PermissionDenied`) goes down the set-aside path, so a file the user wrote is
/// never silently overwritten by the next save. A parse error likewise moves the
/// file to `<path>.bad` (a second bad file takes `.bad-1` and so on).
pub fn load_from(path: &Path) -> (Store, Option<String>) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Store::default(), None),
        Err(e) => return set_aside(path, &format!("could not be read: {e}")),
    };
    match serde_json::from_str::<Store>(&text) {
        Ok(mut store) => {
            store.profiles.retain(|p| !p.name.is_empty() && !p.values.is_empty());
            (store, None)
        }
        Err(e) => set_aside(path, &format!("could not be understood: {e}")),
    }
}

fn set_aside(path: &Path, why: &str) -> (Store, Option<String>) {
    let aside = bad_name(path);
    let moved = match fs::rename(path, &aside) {
        Ok(()) => format!(
            "moved the unreadable file aside to {} ({why})",
            aside.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        ),
        Err(we) => format!("{why}, and it could not be set aside (rename: {we})"),
    };
    (Store::default(), Some(moved))
}

fn bad_name(path: &Path) -> PathBuf {
    let mut candidate = PathBuf::from(format!("{}.bad", path.display()));
    let mut n = 1;
    while candidate.exists() {
        candidate = PathBuf::from(format!("{}.bad-{n}", path.display()));
        n += 1;
    }
    candidate
}

/// Write through `<path>.tmp` then rename: atomic on POSIX, so a crash leaves either
/// the old file or the new one, never a mix. (No "save to the default path" wrapper:
/// the path always travels with the App.)
pub fn save_to(store: &Store, path: &Path) -> Result<PathBuf, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    let text = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path.to_path_buf())
}
