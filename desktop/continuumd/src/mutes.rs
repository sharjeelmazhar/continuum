//! Quiet time for phone notifications on this computer: pause them all for a while, or mute
//! single apps (for a while or until unmuted). Muted notifications still reach the
//! Notifications page; only their desktop popups are held back. Expiries are wall-clock unix
//! seconds, so a pause survives a restart or a power cut; the file is written atomically.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// "Until I turn it back on".
pub const FOREVER: u64 = u64::MAX;
const MAX_APPS: usize = 500;
const MAX_FIELD: usize = 256;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MutedApp {
    /// The app's label, for the list of muted apps.
    #[serde(default)]
    pub name: String,
    /// Unix seconds when the mute ends, or [`FOREVER`].
    pub until: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// All phone notifications paused until then (unix seconds; 0 = not paused).
    #[serde(default)]
    pub paused_until: u64,
    /// Package name (or app label when the phone sent none) → its mute.
    #[serde(default)]
    pub apps: BTreeMap<String, MutedApp>,
}

impl State {
    /// Drops what has run out; true if anything changed.
    fn prune(&mut self, now: u64) -> bool {
        let before = (self.paused_until, self.apps.len());
        if self.paused_until != 0 && self.paused_until <= now {
            self.paused_until = 0;
        }
        self.apps.retain(|_, m| m.until > now);
        before != (self.paused_until, self.apps.len())
    }

    /// Whether a notification from this app may pop up now.
    pub fn allows(&self, key: &str, now: u64) -> bool {
        if self.paused_until > now {
            return false;
        }
        !self.apps.get(key).is_some_and(|m| m.until > now)
    }
}

/// The key an app is muted under: its package, or its label for phones that send none.
pub fn app_key(pkg: &str, app: &str) -> String {
    cut(if pkg.is_empty() { app } else { pkg })
}

fn cut(s: &str) -> String {
    let mut end = s.len().min(MAX_FIELD);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Longer than this (a century) means forever: JavaScript callers can't send u64::MAX exactly.
const FOREVER_FROM: u64 = 100 * 365 * 86_400;

/// `seconds` from now, where very long means forever.
fn until(seconds: u64, now: u64) -> u64 {
    if seconds >= FOREVER_FROM {
        FOREVER
    } else {
        now.saturating_add(seconds).min(FOREVER - 1)
    }
}

pub struct Mutes {
    path: Option<PathBuf>,
    state: Mutex<State>,
}

impl Mutes {
    /// Loads `mutes.json` from `dir`; a missing or broken file means nothing is muted.
    pub fn load(dir: PathBuf) -> Self {
        let path = dir.join("mutes.json");
        let mut state: State = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        state.prune(now());
        Self {
            path: Some(path),
            state: Mutex::new(state),
        }
    }

    /// Kept in memory only (tests).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, s: &State) {
        let Some(path) = &self.path else { return };
        if let Ok(json) = serde_json::to_vec_pretty(s)
            && let Err(e) = crate::store::write_atomic(path, &json)
        {
            tracing::warn!("could not save {}: {e}", path.display());
        }
    }

    /// The current state, with run-out entries dropped.
    pub fn get(&self) -> State {
        let mut s = self.lock();
        if s.prune(now()) {
            self.save(&s);
        }
        s.clone()
    }

    pub fn allows(&self, pkg: &str, app: &str) -> bool {
        self.lock().allows(&app_key(pkg, app), now())
    }

    /// Pauses every phone notification for `seconds` (`FOREVER`: until resumed; 0: resume).
    pub fn pause(&self, seconds: u64) {
        let mut s = self.lock();
        s.paused_until = if seconds == 0 {
            0
        } else {
            until(seconds, now())
        };
        self.save(&s);
    }

    /// Mutes an app for `seconds` (`FOREVER`: until unmuted; 0: unmute).
    pub fn mute(&self, key: &str, name: &str, seconds: u64) {
        let key = cut(key);
        if key.is_empty() {
            return;
        }
        let now = now();
        let mut s = self.lock();
        s.prune(now);
        if seconds == 0 {
            s.apps.remove(&key);
        } else if s.apps.len() < MAX_APPS || s.apps.contains_key(&key) {
            s.apps.insert(
                key,
                MutedApp {
                    name: cut(name),
                    until: until(seconds, now),
                },
            );
        }
        self.save(&s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_and_app_mutes_expire() {
        let mut s = State {
            paused_until: 100,
            ..State::default()
        };
        assert!(!s.allows("a", 50));
        assert!(s.allows("a", 100));
        s.apps.insert(
            "a".into(),
            MutedApp {
                name: "A".into(),
                until: 200,
            },
        );
        s.apps.insert(
            "b".into(),
            MutedApp {
                name: "B".into(),
                until: FOREVER,
            },
        );
        assert!(!s.allows("a", 150));
        assert!(s.allows("c", 150));
        assert!(s.allows("a", 200));
        assert!(!s.allows("b", u64::MAX - 1));
        assert!(s.prune(250));
        assert_eq!(s.paused_until, 0);
        assert_eq!(s.apps.keys().collect::<Vec<_>>(), ["b"]);
        assert!(!s.prune(250));
    }

    #[test]
    fn package_or_label_is_the_key() {
        assert_eq!(app_key("com.whatsapp", "WhatsApp"), "com.whatsapp");
        assert_eq!(app_key("", "WhatsApp"), "WhatsApp");
        assert_eq!(app_key(&"é".repeat(300), "").len(), 256);
    }

    #[test]
    fn mutes_are_saved_and_a_broken_file_is_ignored() {
        let dir = std::env::temp_dir().join(format!("continuum-mutes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let m = Mutes::load(dir.clone());
        m.mute("com.whatsapp", "WhatsApp", 3600);
        m.mute("com.slack", "Slack", FOREVER);
        m.pause(FOREVER);
        assert!(!m.allows("com.other", "Other"));
        m.pause(9_007_199_254_740_991); // JavaScript's largest safe integer
        assert_eq!(m.get().paused_until, FOREVER);
        m.pause(0);
        assert!(!m.allows("com.whatsapp", "WhatsApp"));
        assert!(m.allows("com.other", "Other"));

        let again = Mutes::load(dir.clone());
        let s = again.get();
        assert_eq!(s.paused_until, 0);
        assert_eq!(s.apps["com.slack"].until, FOREVER);
        assert_eq!(s.apps["com.whatsapp"].name, "WhatsApp");
        again.mute("com.whatsapp", "", 0);
        assert!(again.allows("com.whatsapp", "WhatsApp"));

        std::fs::write(dir.join("mutes.json"), b"{not json").unwrap();
        assert_eq!(Mutes::load(dir.clone()).get(), State::default());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
