//! The dashboard's Content view: cars and tracks switched off, and new ones
//! uploaded into `custom/` while the server runs.
//!
//! A switched-off car or track stays loaded (a session already on it runs
//! on) but the lobby leaves it out, a select or create naming it is
//! refused, and the AI is never dealt it. The set is kept in
//! `[admin] content_file`.
//!
//! An upload is one file per request. A car is its `car.toml`, written to
//! `<cars_dir>/custom/<car name>/car.toml`; a track is its YAML and any
//! sidecars beside it (`<Stem>.road.msgpack` and the rest from
//! `ats-export`), all written to `<tracks_dir>/custom/<Stem>/`. The
//! sidecars go first: the YAML is what puts the track in the catalog, and a
//! track whose sidecars change is read again by the next session on it.
//! What the server cannot parse is refused before it replaces anything, and
//! an upload never takes a shipped car's or track's id.

use crate::server::ServerState;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tracing::{info, warn};
use uuid::Uuid;

/// The switched-off ids kept in `path`; none when the file is absent or
/// unreadable (logged).
pub fn load_disabled(path: &str) -> BTreeSet<Uuid> {
    if path.trim().is_empty() {
        return BTreeSet::new();
    }
    let Ok(bytes) = std::fs::read(path) else {
        return BTreeSet::new();
    };
    match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(v) => v
            .get("disabled")
            .and_then(|d| d.as_array())
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().and_then(|s| s.parse().ok()))
                    .collect()
            })
            .unwrap_or_default(),
        Err(e) => {
            warn!(
                "{} is not readable ({}); no content is switched off",
                path, e
            );
            BTreeSet::new()
        }
    }
}

/// Write the switched-off ids, beside and renamed so a crash never leaves
/// half a file.
pub fn save_disabled(path: &str, ids: &BTreeSet<Uuid>) -> std::io::Result<()> {
    if path.trim().is_empty() {
        return Ok(());
    }
    let text =
        serde_json::to_string_pretty(&json!({ "disabled": ids })).map_err(std::io::Error::other)?;
    write_atomic(Path::new(path), text.as_bytes())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".upload");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The largest `car.toml` an upload takes.
const MAX_CAR_TOML_BYTES: usize = 1024 * 1024;
/// The largest track YAML an upload takes: the loader makes many times its
/// size in memory, and a shipped track is a few hundred kilobytes.
const MAX_TRACK_YAML_BYTES: usize = 16 * 1024 * 1024;

/// One upload at a time: each checks the catalog, writes and adds with no
/// other upload in between, while the state lock is taken only to read and
/// then to add, never across a write.
static UPLOADS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Names Windows keeps for devices, whatever the extension (`NUL.yaml` is
/// the device too).
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (upper.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.as_bytes()[3].is_ascii_digit())
}

/// A folder or file name made safe to join to a path: letters, digits,
/// `-`, `_`, `.` and spaces (anything else becomes `_`), never `.` or
/// `..` or a Windows device name, at most 64 characters.
fn safe_name(name: &str) -> Option<String> {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == ' ').to_string();
    (!cleaned.is_empty() && !is_windows_device_name(&cleaned)).then_some(cleaned)
}

/// Whether `path` lies under `<dir>/custom`, compared as the loader
/// wrote it (separators normalised).
fn in_custom(path: &str) -> bool {
    path.replace('\\', "/").contains("/custom/") || path.replace('\\', "/").starts_with("custom/")
}

/// The state as an upload uses it: read for the folders, written only to
/// put the new content in, never across a disk write.
type State = tokio::sync::RwLock<ServerState>;

/// Upload a car's `car.toml`. Returns the car's id and name. Blocking: run
/// it off the runtime.
pub fn upload_car(state: &State, bytes: &[u8]) -> Result<serde_json::Value, String> {
    if bytes.len() > MAX_CAR_TOML_BYTES {
        return Err(format!(
            "car.toml is larger than {} MB",
            MAX_CAR_TOML_BYTES / (1024 * 1024)
        ));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "car.toml is not UTF-8 text")?;
    // Parsed from the bytes first: nothing is written until it loads.
    let car =
        crate::car_loader::CarLoader::load_from_str(text, "car.toml").map_err(|e| e.to_string())?;

    let folder = safe_name(&car.name).ok_or("the car has no usable name")?;
    let _one_at_a_time = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    let cars_dir = state.blocking_read().config.content.cars_dir();
    let target = Path::new(&cars_dir)
        .join("custom")
        .join(&folder)
        .join("car.toml");
    // The same custom car again replaces it; another car of the same name
    // is not written over (a file that no longer loads is), and any other
    // car keeps its id.
    let on_disk = crate::car_loader::CarLoader::load_from_file(&target).ok();
    if on_disk.as_ref().is_some_and(|c| c.id != car.id) {
        return Err(format!(
            "{} holds another car; give the new car another name",
            target.display()
        ));
    }
    let replaces_itself = on_disk.is_some();
    if let Some(existing) = state
        .blocking_read()
        .car_configs
        .get(&car.id)
        .filter(|_| !replaces_itself)
    {
        return Err(format!(
            "a car with this id is already loaded ({}); give the new car its own id",
            existing.name
        ));
    }
    write_atomic(&target, text.as_bytes())
        .map_err(|e| format!("cannot write {}: {}", target.display(), e))?;
    info!(
        "Admin uploaded car {} ({}) to {}",
        car.name,
        car.id,
        target.display()
    );
    let reply = json!({ "id": car.id, "name": car.name, "file": target.to_string_lossy() });
    state.blocking_write().car_configs.insert(car.id, car);
    Ok(reply)
}

/// Upload one file of a track: its YAML (which puts it in the catalog) or
/// a sidecar named after it. Blocking: run it off the runtime.
pub fn upload_track_file(
    state: &State,
    file_name: &str,
    bytes: &[u8],
) -> Result<serde_json::Value, String> {
    if is_windows_device_name(file_name.trim()) {
        return Err("the file name is one Windows keeps for a device".into());
    }
    let name = safe_name(file_name).ok_or("a file name is needed")?;
    if name != file_name.trim() {
        return Err("the file name may only hold letters, digits, '-', '_', '.' and spaces".into());
    }
    let stem = name.split('.').next().unwrap_or_default().to_string();
    if stem.is_empty() || stem == name {
        return Err("a track file is named <Track>.yaml or <Track>.<sidecar>".into());
    }
    let lower = name.to_ascii_lowercase();
    let is_track =
        (lower.ends_with(".yaml") || lower.ends_with(".yml")) && lower.matches('.').count() == 1;
    if is_track && bytes.len() > MAX_TRACK_YAML_BYTES {
        return Err(format!(
            "a track file is at most {} MB",
            MAX_TRACK_YAML_BYTES / (1024 * 1024)
        ));
    }

    let _one_at_a_time = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    let tracks_dir = PathBuf::from(state.blocking_read().config.content.tracks_dir());
    let dir = tracks_dir.join("custom").join(&stem);
    let target = dir.join(&name);
    let yaml = dir.join(format!("{stem}.yaml"));

    if !is_track {
        write_atomic(&target, bytes)
            .map_err(|e| format!("cannot write {}: {}", target.display(), e))?;
        // A track already loaded from this folder reads its sidecars again
        // for its next session.
        let st = state.blocking_read();
        let suffix = format!("/{stem}/{stem}.yaml");
        let loaded = st
            .track_configs
            .values()
            .find(|t| {
                t.source_path
                    .as_deref()
                    .is_some_and(|p| in_custom(p) && p.ends_with(&suffix))
            })
            .map(|t| t.id);
        if let Some(id) = loaded {
            st.track_content.register(id, yaml);
        }
        info!(
            "Admin uploaded {} ({} bytes)",
            target.display(),
            bytes.len()
        );
        return Ok(json!({ "file": target.to_string_lossy(), "track": null }));
    }

    let text = std::str::from_utf8(bytes).map_err(|_| "the track file is not UTF-8 text")?;
    // Parsed from the bytes first: a file that does not load is never
    // written, so it is never parsed again at the next start.
    let mut track =
        crate::track_loader::TrackLoader::load_from_string(text).map_err(|e| e.to_string())?;
    // A file of another track at this path is not written over.
    let on_disk = crate::track_loader::TrackLoader::load_catalog_entry(&target).ok();
    if on_disk.is_some_and(|t| t.id != track.id) {
        return Err(format!(
            "{} holds another track; give the new one another name",
            target.display()
        ));
    }
    let content_root = tracks_dir.parent().unwrap_or(&tracks_dir);
    let rel = target
        .strip_prefix(content_root)
        .unwrap_or(&target)
        .to_string_lossy()
        .replace('\\', "/");
    if let Some(existing) = state.blocking_read().track_configs.get(&track.id) {
        if existing.source_path.as_deref() != Some(rel.as_str()) {
            return Err(format!(
                "a track with this track_id is already loaded ({}); give the new track its own track_id",
                existing.name
            ));
        }
    }
    // Written with no lock held; then swapped into the catalog.
    write_atomic(&target, text.as_bytes())
        .map_err(|e| format!("cannot write {}: {}", target.display(), e))?;
    track.source_path = Some(rel);
    info!(
        "Admin uploaded track {} ({}) to {}",
        track.name,
        track.id,
        target.display()
    );
    let reply = json!({ "file": target.to_string_lossy(), "track": { "id": track.id, "name": track.name } });
    let mut st = state.blocking_write();
    st.track_content.register(track.id, target.clone());
    st.track_configs.insert(track.id, track);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_names_keep_plain_names_and_refuse_paths() {
        assert_eq!(
            safe_name("SpaFrankenchamps.yaml").as_deref(),
            Some("SpaFrankenchamps.yaml")
        );
        assert_eq!(safe_name("My Car").as_deref(), Some("My Car"));
        assert_eq!(safe_name("../x").as_deref(), Some("_x"));
        assert_eq!(safe_name("a/b\\c").as_deref(), Some("a_b_c"));
        assert_eq!(safe_name(".."), None);
        assert_eq!(safe_name("   "), None);
        assert_eq!(safe_name("NUL"), None);
        assert_eq!(safe_name("com1.yaml"), None);
        assert_eq!(safe_name("Con .yaml"), None);
        assert_eq!(safe_name("Console").as_deref(), Some("Console"));
        assert_eq!(safe_name("COM10").as_deref(), Some("COM10"));
    }

    #[test]
    fn the_switched_off_set_survives_a_save_and_a_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("content.json");
        let path = path.to_string_lossy().into_owned();
        assert!(load_disabled(&path).is_empty());
        let ids: BTreeSet<Uuid> = [Uuid::from_u128(1), Uuid::from_u128(7)].into();
        save_disabled(&path, &ids).unwrap();
        assert_eq!(load_disabled(&path), ids);
    }
}
