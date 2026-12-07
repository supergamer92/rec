//! One-time move from the app's old name, Clipr, to Rec: settings, caches, the
//! default clips folder and the "start with Windows" entry. Runs at startup of
//! the tray process; every step is skipped if there's nothing to move or the
//! destination already exists, and a step that fails (e.g. the clips folder is
//! open in another program) leaves things where they were, still in use.

use crate::config::{APP_NAME, Config};
use std::path::{Path, PathBuf};

const OLD: &str = "Clipr";

/// Returns what it did, for the log (which isn't open yet when this runs).
/// `registry: false` skips the startup entry (for tests against fake folders).
pub fn from_clipr(registry: bool) -> Vec<String> {
    let mut log = Vec::new();
    let mut mv = |from: PathBuf, to: PathBuf, what: &str| -> bool {
        // An empty destination (made by an earlier run or by hand) doesn't count.
        if to.is_dir() && std::fs::read_dir(&to).is_ok_and(|mut d| d.next().is_none()) {
            let _ = std::fs::remove_dir(&to);
        }
        if !from.is_dir() || to.exists() {
            return false;
        }
        match std::fs::rename(&from, &to) {
            Ok(()) => {
                log.push(format!("moved {what}: {} -> {}", from.display(), to.display()));
                true
            }
            Err(e) => {
                log.push(format!("couldn't move {what} {} ({e}); still using it", from.display()));
                false
            }
        }
    };
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);

    if let Some(base) = env("APPDATA") {
        mv(base.join(OLD), base.join(APP_NAME), "settings");
        // The old name's log came along; Rec writes rec.log.
        let _ = std::fs::remove_file(base.join(APP_NAME).join("clipr.log"));
    }
    if let Some(base) = env("LOCALAPPDATA") {
        mv(base.join(OLD), base.join(APP_NAME), "cache");
    }

    // Clips: only the old *default* folder; a folder you picked yourself stays put.
    if let Some(home) = env("USERPROFILE") {
        let (old, new) = (home.join("Videos").join(OLD), home.join("Videos").join(APP_NAME));
        let path = Config::path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(mut cfg) = toml::from_str::<Config>(&text) {
                if same(&cfg.output_dir, &old) && mv(old.clone(), new.clone(), "clips") {
                    cfg.output_dir = new;
                    if let Ok(t) = toml::to_string_pretty(&cfg) {
                        let _ = std::fs::write(&path, t);
                    }
                }
            }
        }
    }

    if registry && crate::winutil::remove_run_entry(OLD) {
        crate::winutil::set_autostart(true);
        log.push("start with Windows: moved to the new name".into());
    }
    log
}

fn same(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
    norm(a) == norm(b)
}
