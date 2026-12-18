use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Default maximum number of accepted turns retained in the session ring buffer (FR1).
pub const DEFAULT_LEDGER_CAPACITY: usize = 500;

/// Role classification for a recorded turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Speaker,
    Dialogue,
    Choice,
    Prompt,
    Hud,
    Other,
}

impl Role {
    pub fn from_role_str(role: &str) -> Self {
        match role.trim().to_ascii_lowercase().as_str() {
            "speaker" => Self::Speaker,
            "dialogue" => Self::Dialogue,
            "choice" => Self::Choice,
            "prompt" => Self::Prompt,
            "hud" => Self::Hud,
            _ => Self::Other,
        }
    }
}

/// One accepted source line and its translation, retained with its scene generation (FR1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub scene_gen: u64,
    pub speaker: Option<String>,
    pub role: Role,
    pub source: String,
    pub translation: String,
}

/// Session-scoped context store owned by the tick thread.
///
/// In M1 (#89), this holds the FR1 500-turn ring buffer ledger only.
#[derive(Debug, Clone)]
pub struct ContextStore {
    profile: String,
    capacity: usize,
    turns: VecDeque<TurnRecord>,
}

impl ContextStore {
    pub fn new(profile: impl Into<String>) -> Self {
        Self::with_capacity(profile, DEFAULT_LEDGER_CAPACITY)
    }

    pub fn with_capacity(profile: impl Into<String>, capacity: usize) -> Self {
        Self {
            profile: profile.into(),
            capacity: capacity.max(1),
            turns: VecDeque::new(),
        }
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// Record accepted turns in FIFO ring-buffer order, retaining the most recent `capacity` turns.
    /// Empty source or translation lines are skipped. Duplicate consecutive identical entries within
    /// the same scene generation are avoided so repeated polls of a static frame do not flood the buffer.
    pub fn observe(&mut self, accepted: Vec<TurnRecord>) {
        for rec in accepted {
            if rec.source.trim().is_empty() || rec.translation.trim().is_empty() {
                continue;
            }
            let dup_last = self.turns.back().is_some_and(|last| {
                last.scene_gen == rec.scene_gen
                    && last.role == rec.role
                    && last.source == rec.source
                    && last.translation == rec.translation
            });
            if dup_last {
                continue;
            }
            if self.turns.len() >= self.capacity {
                self.turns.pop_front();
            }
            self.turns.push_back(rec);
        }
    }

    pub fn turns(&self) -> &VecDeque<TurnRecord> {
        &self.turns
    }

    pub fn len(&self) -> usize {
        self.turns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_caps_at_500_turns_and_keeps_newest() {
        let mut store = ContextStore::new("persona4");
        for i in 0..520 {
            store.observe(vec![TurnRecord {
                scene_gen: i as u64,
                speaker: Some("花村 陽介".into()),
                role: Role::Dialogue,
                source: format!("line-{i}"),
                translation: format!("EN line-{i}"),
            }]);
        }
        assert_eq!(store.len(), DEFAULT_LEDGER_CAPACITY);
        assert_eq!(store.turns().front().unwrap().source, "line-20");
        assert_eq!(store.turns().back().unwrap().source, "line-519");
    }

    #[test]
    fn speaker_turns_are_recorded_and_scene_cuts_preserve_history() {
        let mut store = ContextStore::new("persona4");
        store.observe(vec![
            TurnRecord {
                scene_gen: 1,
                speaker: None,
                role: Role::Speaker,
                source: "花村 陽介".into(),
                translation: "Yosuke Hanamura".into(),
            },
            TurnRecord {
                scene_gen: 1,
                speaker: Some("花村 陽介".into()),
                role: Role::Dialogue,
                source: "どうなってんだ一体…？".into(),
                translation: "What on earth is going on...?".into(),
            },
        ]);
        store.observe(vec![TurnRecord {
            scene_gen: 2,
            speaker: Some("天城 雪子".into()),
            role: Role::Dialogue,
            source: "私、見てしまったんです。".into(),
            translation: "I saw it.".into(),
        }]);
        assert_eq!(store.len(), 3);
        assert_eq!(store.turns()[0].role, Role::Speaker);
        assert_eq!(store.turns()[0].scene_gen, 1);
        assert_eq!(store.turns()[2].scene_gen, 2);
    }
}
