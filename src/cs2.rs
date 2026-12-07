//! Counter-Strike 2 kills, from the game itself. CS2 has Valve's "game state
//! integration": given a config file in its cfg folder, it sends your state to a local
//! address whenever it changes, including your kills this round and when a round
//! ends. So there's no screen watching for CS2; `install` writes that file (CS2 reads
//! it when it starts) and `serve` listens on 127.0.0.1 only. Kills only count when
//! the state is yours (not a player you're spectating).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

const PORT: u16 = 27_543;
const FILE: &str = "gamestate_integration_rec.cfg";

/// CS2's cfg folders, in every Steam library.
fn cfg_dirs() -> Vec<PathBuf> {
    let Some(steam) = crate::winutil::user_reg_string(r"Software\Valve\Steam", "SteamPath") else { return Vec::new() };
    let steam = PathBuf::from(steam);
    let mut libs = vec![steam.clone()];
    if let Ok(vdf) = std::fs::read_to_string(steam.join("steamapps").join("libraryfolders.vdf")) {
        for line in vdf.lines() {
            let mut parts = line.split('"').filter(|p| !p.trim().is_empty());
            if parts.next() == Some("path") {
                if let Some(p) = parts.next() {
                    libs.push(PathBuf::from(p.replace("\\\\", "\\")));
                }
            }
        }
    }
    libs.into_iter()
        .map(|l| l.join(r"steamapps\common\Counter-Strike Global Offensive\game\csgo\cfg"))
        .filter(|d| d.is_dir())
        .collect()
}

fn config() -> String {
    format!(
        "\"Rec\"\n{{\n \"uri\" \"http://127.0.0.1:{PORT}/\"\n \"timeout\" \"1.0\"\n \"buffer\" \"0.1\"\n \"throttle\" \"0.1\"\n \"heartbeat\" \"60.0\"\n \"data\"\n {{\n  \"provider\" \"1\"\n  \"round\" \"1\"\n  \"player_id\" \"1\"\n  \"player_state\" \"1\"\n }}\n}}\n"
    )
}

/// Puts the config file in CS2's cfg folder (if CS2 is installed). True if it's there.
pub fn install() -> bool {
    let mut any = false;
    for dir in cfg_dirs() {
        let path = dir.join(FILE);
        if std::fs::read_to_string(&path).is_ok_and(|s| s == config()) {
            any = true;
            continue;
        }
        match std::fs::write(&path, config()) {
            Ok(()) => {
                crate::log!("auto clip: CS2 set up to report kills ({}); takes effect when CS2 next starts", path.display());
                any = true;
            }
            Err(e) => crate::log!("auto clip: can't set up CS2 ({}): {e}", path.display()),
        }
    }
    any
}

/// What one CS2 update means for us.
#[derive(Default)]
pub struct State {
    /// Your kills this round, as last reported.
    kills: Option<u64>,
    phase: String,
}

impl State {
    /// One update (JSON) -> (new kills, the round just ended).
    pub fn update(&mut self, json: &[u8]) -> (u32, bool) {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(json) else { return (0, false) };
        let phase = v["round"]["phase"].as_str().unwrap_or("").to_string();
        let ended = phase == "over" && self.phase != "over";
        if !phase.is_empty() {
            self.phase = phase;
        }
        // Yours, not a player you're watching after dying.
        let me = v["provider"]["steamid"].as_str();
        let them = v["player"]["steamid"].as_str();
        if me.is_none() || me != them {
            return (0, ended);
        }
        let Some(k) = v["player"]["state"]["round_kills"].as_u64() else { return (0, ended) };
        let new = match self.kills {
            Some(old) if k > old => (k - old) as u32,
            _ => 0, // the first update, the same, or a new round (back to 0)
        };
        self.kills = Some(k);
        (new, ended)
    }
}

/// Listens for CS2's updates and passes on kills and round ends.
pub(crate) fn serve(tx: Sender<crate::autoclip::Signal>) {
    let listener = match TcpListener::bind(("127.0.0.1", PORT)) {
        Ok(l) => l,
        Err(e) => return crate::log!("auto clip: can't listen for CS2 on port {PORT}: {e}"),
    };
    std::thread::Builder::new()
        .name("cs2".into())
        .spawn(move || {
            let mut state = State::default();
            for conn in listener.incoming().flatten() {
                let Some(body) = read_post(conn) else { continue };
                let (kills, ended) = state.update(&body);
                let now = Instant::now();
                if kills > 0 && tx.send(crate::autoclip::Signal::Kills(now, kills, "Counter-Strike 2")).is_err() {
                    break;
                }
                if ended && tx.send(crate::autoclip::Signal::RoundOver).is_err() {
                    break;
                }
            }
        })
        .ok();
}

/// Reads one HTTP POST, answers 200, returns its body.
fn read_post(mut s: TcpStream) -> Option<Vec<u8>> {
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let (head_end, len) = loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]).to_ascii_lowercase();
            let len = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
            break (i + 4, len);
        }
        if buf.len() > 1 << 20 {
            return None;
        }
    };
    while buf.len() < head_end + len.min(1 << 20) {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    Some(buf[head_end..].to_vec())
}

#[cfg(test)]
mod tests {
    #[test]
    fn counts_your_kills_not_the_spectated_players() {
        let mut s = super::State::default();
        let upd = |s: &mut super::State, me: &str, kills: u32, phase: &str| {
            s.update(format!(r#"{{"provider":{{"steamid":"1"}},"player":{{"steamid":"{me}","state":{{"round_kills":{kills}}}}},"round":{{"phase":"{phase}"}}}}"#).as_bytes())
        };
        assert_eq!(upd(&mut s, "1", 0, "live"), (0, false));
        assert_eq!(upd(&mut s, "1", 1, "live"), (1, false));
        assert_eq!(upd(&mut s, "1", 3, "live"), (2, false)); // two at once
        assert_eq!(upd(&mut s, "2", 5, "live"), (0, false)); // dead, watching a teammate
        assert_eq!(upd(&mut s, "1", 3, "over"), (0, true));
        assert_eq!(upd(&mut s, "1", 0, "freezetime"), (0, false)); // new round
        assert_eq!(upd(&mut s, "1", 1, "live"), (1, false));
    }

    #[test]
    fn answers_a_post_and_reads_its_body() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut c = std::net::TcpStream::connect(addr).unwrap();
            c.write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"a\": true}").unwrap();
            let mut r = String::new();
            c.read_to_string(&mut r).unwrap();
            r
        });
        let (conn, _) = l.accept().unwrap();
        assert_eq!(super::read_post(conn).unwrap(), b"{\"a\": true}");
        assert!(t.join().unwrap().starts_with("HTTP/1.1 200"));
    }
}
