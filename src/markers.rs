//! Kill markers: where in each clip the kills happened (seconds from its start), for
//! the timeline in the clips window. Kept in one small index next to the settings
//! rather than inside the videos, so saving stays a plain stream copy. Both the
//! recorder (on save) and the clips window (rename, trim) update it.
//!
//! Starred clips (favourites, which the storage limit never deletes) are kept the
//! same way, in `starred.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// One process at a time edits the file; the other process re-reads it each time.
static LOCK: Mutex<()> = Mutex::new(());

fn file() -> PathBuf {
    crate::config::app_dir().join("kills.json")
}

fn stars_file() -> PathBuf {
    crate::config::app_dir().join("starred.json")
}

/// Index key: the clip's full path, case-folded (Windows paths are case-insensitive).
fn key(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").to_lowercase()
}

fn load<V: serde::de::DeserializeOwned>(at: &Path) -> BTreeMap<String, V> {
    std::fs::read(at).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn store<V: serde::Serialize>(at: &Path, map: &BTreeMap<String, V>) {
    if let Some(dir) = at.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = at.with_extension("json.new");
    if serde_json::to_vec(map).is_ok_and(|b| std::fs::write(&tmp, b).is_ok()) {
        let _ = std::fs::rename(&tmp, at);
    }
}

fn edit_at(at: &Path, f: impl FnOnce(&mut BTreeMap<String, Vec<f64>>)) {
    edit_any(at, f, |v: &Vec<f64>| !v.is_empty());
}

fn edit_any<V: serde::Serialize + serde::de::DeserializeOwned>(at: &Path, f: impl FnOnce(&mut BTreeMap<String, V>), keep: fn(&V) -> bool) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = load(at);
    f(&mut map);
    // Forget clips that are gone (deleted, or moved outside Rec).
    map.retain(|k, v| keep(v) && Path::new(k).exists());
    store(at, &map);
}

/// Stars or unstars a clip.
pub fn star(clip: &Path, on: bool) {
    edit_any(&stars_file(), |m: &mut BTreeMap<String, bool>| {
        m.insert(key(clip), on);
    }, |v| *v);
}

/// Starred clips, by `key`; check one with `is_starred`.
pub fn starred() -> BTreeMap<String, bool> {
    load(&stars_file())
}

pub fn is_starred(map: &BTreeMap<String, bool>, clip: &Path) -> bool {
    map.get(&key(clip)).copied().unwrap_or(false)
}

/// Records `clip`'s kill times (replacing any it had).
pub fn set(clip: &Path, kills: &[f64]) {
    let mut v: Vec<f64> = kills.iter().map(|t| (t * 100.0).round() / 100.0).collect();
    v.sort_by(f64::total_cmp);
    edit_at(&file(), |m| {
        m.insert(key(clip), v);
    });
}

/// Everything known, by `key`.
pub fn all() -> BTreeMap<String, Vec<f64>> {
    load(&file())
}

/// Kill times for one clip, from a map returned by `all`.
pub fn of<'a>(map: &'a BTreeMap<String, Vec<f64>>, clip: &Path) -> &'a [f64] {
    map.get(&key(clip)).map(Vec::as_slice).unwrap_or(&[])
}

/// The clip was renamed: its markers and star follow it.
pub fn rename(from: &Path, to: &Path) {
    edit_at(&file(), |m| {
        if let Some(v) = m.remove(&key(from)) {
            m.insert(key(to), v);
        }
    });
    edit_any(&stars_file(), |m: &mut BTreeMap<String, bool>| {
        if let Some(v) = m.remove(&key(from)) {
            m.insert(key(to), v);
        }
    }, |v| *v);
}

/// A trimmed copy of `src` from `start` to `end` s keeps the kills inside it.
pub fn trimmed(src: &Path, dst: &Path, start: f64, end: f64) {
    let kills: Vec<f64> = of(&all(), src).iter().filter(|t| (start..=end).contains(*t)).map(|t| t - start).collect();
    if !kills.is_empty() {
        set(dst, &kills);
    }
}

/// Where kills at wall-clock `kills` fall in a clip `duration` s long that ended at
/// `end`. Kills outside the clip are left out.
pub fn offsets(kills: &[std::time::SystemTime], end: std::time::SystemTime, duration: f64) -> Vec<f64> {
    kills
        .iter()
        .filter_map(|k| {
            let before_end = match end.duration_since(*k) {
                Ok(d) => d.as_secs_f64(),
                Err(e) => -e.duration().as_secs_f64(),
            };
            let at = duration - before_end;
            // A kill right at the edge (timing is good to ~0.1 s) still counts.
            (-0.3..=duration + 0.3).contains(&at).then(|| at.clamp(0.0, duration))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    #[test]
    fn kills_land_where_they_happened_in_the_clip() {
        let end = SystemTime::now();
        let s = |secs: f64| end - Duration::from_secs_f64(secs);
        // A 30 s clip: kills 5 s and 20 s before its end; one before it started; one
        // a hair after the end (timing jitter) still counts, pinned to the end.
        let k = [s(5.0), s(20.0), s(45.0), end + Duration::from_millis(100)];
        let got = super::offsets(&k, end, 30.0);
        assert_eq!(got.len(), 3);
        assert!((got[0] - 25.0).abs() < 1e-6 && (got[1] - 10.0).abs() < 1e-6 && got[2] == 30.0, "{got:?}");
    }

    #[test]
    fn markers_follow_renames_and_trims_and_forget_deleted_clips() {
        let dir = std::env::temp_dir().join(format!("rec-markers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("kills.json");
        let (a, b) = (dir.join("A.mp4"), dir.join("B.mp4"));
        std::fs::write(&a, b"x").unwrap();
        super::edit_at(&index, |m| {
            m.insert(super::key(&a), vec![3.0, 12.5]);
        });
        std::fs::rename(&a, &b).unwrap();
        super::edit_at(&index, |m| {
            let v = m.remove(&super::key(&a)).unwrap();
            m.insert(super::key(&b), v);
        });
        let map = super::load::<Vec<f64>>(&index);
        assert_eq!(super::of(&map, &b), [3.0, 12.5]);
        // Case doesn't matter on Windows.
        assert_eq!(super::of(&map, Path::new(&b.to_string_lossy().to_uppercase())), [3.0, 12.5]);
        std::fs::remove_file(&b).unwrap();
        super::edit_at(&index, |_| {});
        assert!(super::load::<Vec<f64>>(&index).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    use std::path::Path;
}
