//! In-memory cooldown registry: after a quota-like error, a
//! (provider, model) pair is skipped for a configurable duration.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct Cooldown {
    inner: Mutex<HashMap<String, Instant>>,
}

fn key(provider: &str, model: &str) -> String {
    format!("{provider}\u{0}{model}")
}

impl Cooldown {
    pub fn new() -> Self {
        Self::default()
    }

    /// Put (provider, model) on cooldown for `secs`. `secs == 0` disables
    /// cooldowns (the pair is never skipped).
    pub fn penalize(&self, provider: &str, model: &str, secs: u64) {
        if secs == 0 {
            return;
        }
        let until = Instant::now() + Duration::from_secs(secs);
        let mut map = self.inner.lock().unwrap();
        // Never shorten an existing cooldown.
        let e = map.entry(key(provider, model)).or_insert(until);
        if until > *e {
            *e = until;
        }
    }

    /// Is this pair currently cooling down?
    pub fn is_cooling(&self, provider: &str, model: &str) -> bool {
        let map = self.inner.lock().unwrap();
        match map.get(&key(provider, model)) {
            Some(until) => *until > Instant::now(),
            None => false,
        }
    }

    /// Seconds remaining on the cooldown (0 when not cooling). Rounds up so a
    /// live cooldown always reports at least 1 second (used for Retry-After).
    pub fn remaining_secs(&self, provider: &str, model: &str) -> u64 {
        let map = self.inner.lock().unwrap();
        match map.get(&key(provider, model)) {
            Some(until) => {
                let d = until.saturating_duration_since(Instant::now());
                let secs = d.as_secs();
                if d.subsec_nanos() > 0 {
                    secs.saturating_add(1) // round up: still cooling
                } else {
                    secs
                }
            }
            None => 0,
        }
    }

    /// Drop expired entries (called occasionally to bound memory).
    /// All active cooldowns as (provider, model, remaining_secs). The model
    /// is `"*"` when `cooldown_scope = "provider"` (whole provider locked).
    pub fn snapshot(&self) -> Vec<(String, String, u64)> {
        let inner = self.inner.lock().expect("cooldown lock");
        let now = Instant::now();
        inner
            .iter()
            .filter(|(_, exp)| **exp > now)
            .map(|(k, exp)| {
                let parts: Vec<&str> = k.split('\u{0}').collect();
                let provider = parts.first().copied().unwrap_or("").to_string();
                let model = parts.get(1).copied().unwrap_or("").to_string();
                let secs = exp.duration_since(now).as_secs();
                (provider, model, secs)
            })
            .collect()
    }

    pub fn purge_expired(&self) {
        let mut map = self.inner.lock().unwrap();
        map.retain(|_, until| *until > Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn penalize_then_skip_then_expire() {
        let cd = Cooldown::new();
        assert!(!cd.is_cooling("p", "m"));
        cd.penalize("p", "m", 1);
        assert!(cd.is_cooling("p", "m"));
        assert!(cd.remaining_secs("p", "m") >= 1);
        // Independent keys.
        assert!(!cd.is_cooling("p", "other"));
        assert!(!cd.is_cooling("q", "m"));
        thread::sleep(Duration::from_millis(1100));
        assert!(!cd.is_cooling("p", "m"));
        assert_eq!(cd.remaining_secs("p", "m"), 0);
    }

    #[test]
    fn zero_disables_cooldown() {
        let cd = Cooldown::new();
        cd.penalize("p", "m", 0);
        assert!(!cd.is_cooling("p", "m"));
    }

    #[test]
    fn never_shortens_existing_cooldown() {
        let cd = Cooldown::new();
        cd.penalize("p", "m", 100);
        cd.penalize("p", "m", 1);
        assert!(cd.remaining_secs("p", "m") > 50);
        // But can extend.
        cd.penalize("p", "m", 200);
        assert!(cd.remaining_secs("p", "m") > 150);
    }

    #[test]
    fn purge_removes_only_expired() {
        let cd = Cooldown::new();
        cd.penalize("a", "m", 0); // no-op
        cd.penalize("b", "m", 100);
        cd.penalize("c", "m", 1);
        thread::sleep(Duration::from_millis(1100));
        cd.purge_expired();
        assert!(!cd.is_cooling("c", "m"));
        assert!(cd.is_cooling("b", "m"));
    }
}
