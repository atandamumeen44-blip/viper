// Opportunity cooldown after repeated failures

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub struct CooldownMap {
    fails: HashMap<String, (u32, Instant)>,
    max_fails: u32,
    cool_secs: u64,
}

impl CooldownMap {
    pub fn new() -> Self {
        let max_fails = std::env::var("PAIR_MAX_FAILS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        let cool_secs = std::env::var("PAIR_COOLDOWN_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(120);
        Self {
            fails: HashMap::new(),
            max_fails,
            cool_secs,
        }
    }

    pub fn is_cooling(&self, label: &str) -> bool {
        if let Some((n, at)) = self.fails.get(label) {
            if *n >= self.max_fails && at.elapsed() < Duration::from_secs(self.cool_secs) {
                return true;
            }
        }
        false
    }

    pub fn record_fail(&mut self, label: &str) {
        let entry = self.fails.entry(label.to_string()).or_insert((0, Instant::now()));
        if entry.1.elapsed() > Duration::from_secs(self.cool_secs) {
            *entry = (1, Instant::now());
        } else {
            entry.0 += 1;
            entry.1 = Instant::now();
        }
    }

    pub fn record_success(&mut self, label: &str) {
        self.fails.remove(label);
    }
}
