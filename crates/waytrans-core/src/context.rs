use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::translator::{load_glossary_profile_data, GlossaryData};

/// Default maximum number of accepted turns retained in the session ring buffer (FR1).
pub const DEFAULT_LEDGER_CAPACITY: usize = 500;

/// Default character budget for sections 2..5 of an assembled `ContextPack` (FR3).
pub const DEFAULT_CONTEXT_BUDGET_CHARS: usize = 6_000;

/// Maximum number of cross-scene verbatim turns included in section 4 of a `ContextPack` (FR3).
pub const MAX_CROSS_SCENE_TURNS: usize = 12;

/// Canonical identifier for a character card within a profile's registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CharacterId(pub usize);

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

/// One canonical character record within a profile registry (FR2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharacterCard {
    pub id: CharacterId,
    pub canonical_jp: String,
    pub aliases: Vec<String>,
    pub romanized: String,
    pub pronouns: Option<String>,
    pub note: Option<String>,
    pub lines_spoken: u32,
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

/// Immutable context snapshot assembled per translation request (FR3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextPack {
    pub glossary_version: u64,
    pub speaker_cards: Vec<CharacterCard>,
    pub term_locks: Vec<(String, String)>,
    pub current_scene_turns: Vec<TurnRecord>,
    pub cross_scene_turns: Vec<TurnRecord>,
    pub summary: Option<String>,
}

impl ContextPack {
    /// Render sections 1..5 in priority order for inclusion in an LLM prompt.
    pub fn render_prompt_sections(&self) -> String {
        let mut out = String::new();
        if !self.speaker_cards.is_empty() {
            out.push_str("Speaker Cards:\n");
            for c in &self.speaker_cards {
                out.push_str(&format_speaker_card(c));
                out.push('\n');
            }
            out.push('\n');
        }
        if !self.term_locks.is_empty() {
            out.push_str("Term Locks:\n");
            for (src, tgt) in &self.term_locks {
                out.push_str(&format!("- {} => {}\n", src, tgt));
            }
            out.push('\n');
        }
        if !self.current_scene_turns.is_empty() {
            out.push_str("Current Scene Turns:\n");
            for t in &self.current_scene_turns {
                out.push_str(&format_turn(t));
                out.push('\n');
            }
            out.push('\n');
        }
        if !self.cross_scene_turns.is_empty() {
            out.push_str("Recent Prior Turns:\n");
            for t in &self.cross_scene_turns {
                out.push_str(&format_turn(t));
                out.push('\n');
            }
            out.push('\n');
        }
        if let Some(ref s) = self.summary {
            if !s.trim().is_empty() {
                out.push_str("Story Summary:\n");
                out.push_str(s.trim());
                out.push('\n');
            }
        }
        out
    }

    /// Character count of budgeted sections (sections 2..5).
    pub fn budgeted_chars(&self) -> usize {
        let mut n = 0usize;
        for (src, tgt) in &self.term_locks {
            n += src.chars().count() + tgt.chars().count() + 6;
        }
        for t in &self.current_scene_turns {
            n += format_turn(t).chars().count() + 1;
        }
        for t in &self.cross_scene_turns {
            n += format_turn(t).chars().count() + 1;
        }
        if let Some(ref s) = self.summary {
            n += s.trim().chars().count();
        }
        n
    }
}

fn format_speaker_card(c: &CharacterCard) -> String {
    let name = if c.romanized.trim().is_empty() {
        c.canonical_jp.as_str()
    } else {
        c.romanized.as_str()
    };
    let mut parts = vec![format!("- {} => {}", c.canonical_jp, name)];
    if let Some(ref p) = c.pronouns {
        if !p.trim().is_empty() {
            parts.push(format!("pronouns: {}", p.trim()));
        }
    }
    if let Some(ref n) = c.note {
        if !n.trim().is_empty() {
            parts.push(format!("note: {}", n.trim()));
        }
    }
    parts.join(" | ")
}

fn format_turn(t: &TurnRecord) -> String {
    match &t.speaker {
        Some(sp) if !sp.trim().is_empty() => {
            format!("- [{}] {} => {}", sp, t.source, t.translation)
        }
        _ => format!("- {} => {}", t.source, t.translation),
    }
}

/// Compact a Japanese nameplate or term by removing whitespace and outer bracket/edge noise.
pub fn compact_jp(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '【' | '】' | '「' | '」' | '『' | '』' | '[' | ']' | '(' | ')' | '（' | '）'
                )
        })
        .collect()
}

/// Levenshtein edit distance in Unicode scalar values.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.is_empty() {
        return bc.len();
    }
    if bc.is_empty() {
        return ac.len();
    }
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut curr = vec![0usize; bc.len() + 1];
    for (i, &ca) in ac.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in bc.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bc.len()]
}

/// Session-scoped context store owned by the tick thread.
#[derive(Debug, Clone)]
pub struct ContextStore {
    profile: String,
    glossary_version: u64,
    capacity: usize,
    characters: Vec<CharacterCard>,
    turns: VecDeque<TurnRecord>,
    term_locks: HashMap<String, String>,
    summary: Option<String>,
}

impl ContextStore {
    pub fn new(profile: impl Into<String>) -> Self {
        Self::with_capacity(profile, DEFAULT_LEDGER_CAPACITY)
    }

    pub fn with_capacity(profile: impl Into<String>, capacity: usize) -> Self {
        Self {
            profile: profile.into(),
            glossary_version: 1,
            capacity: capacity.max(1),
            characters: Vec::new(),
            turns: VecDeque::new(),
            term_locks: HashMap::new(),
            summary: None,
        }
    }

    /// Create a store seeded from the builtin/profile glossary data (FR2).
    pub fn for_profile(profile: impl Into<String>) -> Self {
        let name = profile.into();
        let mut store = Self::new(name.clone());
        if !name.trim().is_empty() {
            let glossary = load_glossary_profile_data(&name, None);
            store.seed_from_glossary(&glossary);
        }
        store
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn glossary_version(&self) -> u64 {
        self.glossary_version
    }

    pub fn characters(&self) -> &[CharacterCard] {
        &self.characters
    }

    pub fn character(&self, id: CharacterId) -> Option<&CharacterCard> {
        self.characters.iter().find(|c| c.id == id)
    }

    pub fn term_locks(&self) -> &HashMap<String, String> {
        &self.term_locks
    }

    pub fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    /// Seed the character registry from glossary character entries (idempotent).
    pub fn seed_from_glossary(&mut self, glossary: &GlossaryData) {
        let mut keys: Vec<&String> = glossary.characters.keys().collect();
        keys.sort();
        for jp in keys {
            let entry = &glossary.characters[jp];
            let compacted = compact_jp(jp);
            if self
                .characters
                .iter()
                .any(|c| compact_jp(&c.canonical_jp) == compacted)
            {
                continue;
            }
            let id = CharacterId(self.characters.len());
            self.characters.push(CharacterCard {
                id,
                canonical_jp: jp.clone(),
                aliases: Vec::new(),
                romanized: entry.name.clone(),
                pronouns: entry.pronouns.clone(),
                note: entry.note.clone(),
                lines_spoken: 0,
            });
        }
    }

    /// Resolve a raw speaker nameplate to an existing `CharacterId`, or create a new card with
    /// no romanization when unmatched (FR2).
    ///
    /// Matching order:
    /// 1. Compacted text match against `canonical_jp` or any learned alias.
    /// 2. Edit distance 1 against known names/aliases with at least 3 characters.
    pub fn resolve_speaker(&mut self, raw: &str) -> CharacterId {
        if let Some(id) = self.find_speaker_id(raw) {
            return id;
        }
        let id = CharacterId(self.characters.len());
        self.characters.push(CharacterCard {
            id,
            canonical_jp: raw.trim().to_string(),
            aliases: Vec::new(),
            romanized: String::new(),
            pronouns: None,
            note: None,
            lines_spoken: 0,
        });
        id
    }

    /// Non-mutating speaker lookup using compacted match then edit-distance-1 (>= 3 chars).
    pub fn find_speaker_id(&self, raw: &str) -> Option<CharacterId> {
        let target = compact_jp(raw);
        if target.is_empty() {
            return None;
        }
        // Pass 1: compacted exact match.
        for c in &self.characters {
            if compact_jp(&c.canonical_jp) == target
                || c.aliases.iter().any(|a| compact_jp(a) == target)
            {
                return Some(c.id);
            }
        }
        // Pass 2: edit distance 1 for names with at least 3 characters.
        if target.chars().count() >= 3 {
            for c in &self.characters {
                let canon = compact_jp(&c.canonical_jp);
                if canon.chars().count() >= 3 && edit_distance(&target, &canon) == 1 {
                    return Some(c.id);
                }
                for alias in &c.aliases {
                    let ac = compact_jp(alias);
                    if ac.chars().count() >= 3 && edit_distance(&target, &ac) == 1 {
                        return Some(c.id);
                    }
                }
            }
        }
        None
    }

    /// Record a surface alias when a pure glossary hit matches a character card (FR2).
    /// Adds at most one deduplicated alias for a new variant.
    pub fn record_glossary_alias(&mut self, raw: &str, romanized: &str) -> CharacterId {
        let trimmed = raw.trim();
        let target_comp = compact_jp(trimmed);
        let rom_lower = romanized.trim().to_ascii_lowercase();

        let existing_id = self.find_speaker_id(trimmed).or_else(|| {
            if rom_lower.is_empty() {
                None
            } else {
                self.characters
                    .iter()
                    .find(|c| {
                        !c.romanized.is_empty() && c.romanized.to_ascii_lowercase() == rom_lower
                    })
                    .map(|c| c.id)
            }
        });

        let id = match existing_id {
            Some(id) => id,
            None => {
                let id = CharacterId(self.characters.len());
                self.characters.push(CharacterCard {
                    id,
                    canonical_jp: trimmed.to_string(),
                    aliases: Vec::new(),
                    romanized: romanized.trim().to_string(),
                    pronouns: None,
                    note: None,
                    lines_spoken: 0,
                });
                return id;
            }
        };

        if let Some(card) = self.characters.iter_mut().find(|c| c.id == id) {
            let already_canon = compact_jp(&card.canonical_jp) == target_comp;
            let already_alias = card.aliases.iter().any(|a| compact_jp(a) == target_comp);
            if !trimmed.is_empty() && !already_canon && !already_alias {
                card.aliases.push(trimmed.to_string());
            }
            if card.romanized.trim().is_empty() && !romanized.trim().is_empty() {
                card.romanized = romanized.trim().to_string();
            }
        }
        id
    }

    /// Record accepted turns in FIFO ring-buffer order, retaining the most recent `capacity` turns.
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
            if let Some(ref sp) = rec.speaker {
                if let Some(id) = self.find_speaker_id(sp) {
                    if let Some(card) = self.characters.iter_mut().find(|c| c.id == id) {
                        card.lines_spoken = card.lines_spoken.saturating_add(1);
                    }
                }
            }
            if self.turns.len() >= self.capacity {
                self.turns.pop_front();
            }
            self.turns.push_back(rec);
        }
    }

    /// Assemble an immutable `Arc<ContextPack>` in strict priority order (FR3):
    /// 1. Present speaker cards (always included)
    /// 2. Term locks for active profile
    /// 3. Current scene turns, verbatim
    /// 4. Last 12 cross-scene turns, verbatim
    /// 5. Rolling summary (when present)
    ///
    /// Sections 2..5 are constrained to `budget_chars`.
    pub fn assemble(
        &self,
        present_speakers: &[String],
        current_scene_gen: u64,
        budget_chars: usize,
    ) -> Arc<ContextPack> {
        let mut seen_ids = Vec::new();
        let mut speaker_cards = Vec::new();
        for sp in present_speakers {
            if let Some(id) = self.find_speaker_id(sp) {
                if !seen_ids.contains(&id) {
                    seen_ids.push(id);
                    if let Some(card) = self.character(id) {
                        speaker_cards.push(card.clone());
                    }
                }
            }
        }

        let mut remaining = budget_chars;

        // Section 2: Term locks (sorted deterministically).
        let mut sorted_locks: Vec<(&String, &String)> = self.term_locks.iter().collect();
        sorted_locks.sort_by_key(|(k, _)| k.as_str());
        let mut term_locks = Vec::new();
        for (src, tgt) in sorted_locks {
            let cost = src.chars().count() + tgt.chars().count() + 6;
            if cost <= remaining {
                term_locks.push((src.clone(), tgt.clone()));
                remaining -= cost;
            }
        }

        // Section 3: Current scene turns, verbatim (newest kept if budget tight).
        let mut current_scene_turns = Vec::new();
        for t in self
            .turns
            .iter()
            .rev()
            .filter(|t| t.scene_gen == current_scene_gen)
        {
            let cost = format_turn(t).chars().count() + 1;
            if cost <= remaining {
                current_scene_turns.push(t.clone());
                remaining -= cost;
            }
        }
        current_scene_turns.reverse();

        // Section 4: Last 12 cross-scene turns, verbatim.
        let mut cross_scene_turns = Vec::new();
        for t in self
            .turns
            .iter()
            .rev()
            .filter(|t| t.scene_gen != current_scene_gen)
            .take(MAX_CROSS_SCENE_TURNS)
        {
            let cost = format_turn(t).chars().count() + 1;
            if cost <= remaining {
                cross_scene_turns.push(t.clone());
                remaining -= cost;
            }
        }
        cross_scene_turns.reverse();

        // Section 5: Rolling summary (last in priority order).
        let summary = self.summary.as_ref().and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let cost = trimmed.chars().count();
            if cost <= remaining {
                Some(trimmed.to_string())
            } else {
                None
            }
        });

        Arc::new(ContextPack {
            glossary_version: self.glossary_version,
            speaker_cards,
            term_locks,
            current_scene_turns,
            cross_scene_turns,
            summary,
        })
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

    #[test]
    fn three_surface_variants_resolve_to_one_character_id() {
        let mut store = ContextStore::for_profile("persona4");
        let id1 = store.resolve_speaker("花村 陽介");
        let id2 = store.resolve_speaker("花村陽介");
        // Edit distance 1 OCR misread on a 4-char name
        let id3 = store.resolve_speaker("花村陽助");
        assert_eq!(id1, id2);
        assert_eq!(id1, id3);
    }

    #[test]
    fn glossary_hit_adds_single_alias_and_unmatched_creates_blank_romanization_card() {
        let mut store = ContextStore::for_profile("persona4");
        let base_count = store.characters().len();
        let id = store.record_glossary_alias("陽介さん", "Yosuke Hanamura");
        // Second identical alias must not duplicate.
        let id_again = store.record_glossary_alias("陽介さん", "Yosuke Hanamura");
        assert_eq!(id, id_again);
        assert_eq!(store.characters().len(), base_count);
        assert_eq!(store.character(id).unwrap().aliases.len(), 1);

        let unknown_id = store.resolve_speaker("謎の転校生");
        assert_eq!(store.characters().len(), base_count + 1);
        assert!(store.character(unknown_id).unwrap().romanized.is_empty());
    }

    #[test]
    fn assemble_includes_ed1_speaker_card_respects_budget_and_keeps_prior_scene_turns() {
        let mut store = ContextStore::for_profile("persona4");
        store.observe(vec![TurnRecord {
            scene_gen: 1,
            speaker: Some("花村 陽介".into()),
            role: Role::Dialogue,
            source: "前のシーンの長いセリフ".repeat(10),
            translation: "Long line from scene one ".repeat(10),
        }]);
        for i in 0..15 {
            store.observe(vec![TurnRecord {
                scene_gen: 1,
                speaker: Some("花村 陽介".into()),
                role: Role::Dialogue,
                source: format!("scene1-{i}"),
                translation: format!("Prior turn {i}"),
            }]);
        }
        store.observe(vec![TurnRecord {
            scene_gen: 2,
            speaker: Some("天城 雪子".into()),
            role: Role::Dialogue,
            source: "今シーン".into(),
            translation: "Current turn".into(),
        }]);

        let pack = store.assemble(&["花村陽助".to_string()], 2, 320);
        assert_eq!(pack.speaker_cards.len(), 1);
        assert!(pack.speaker_cards[0].romanized.contains("Yosuke"));
        assert!(
            pack.budgeted_chars() <= 320,
            "budgeted chars {} exceeded limit 320",
            pack.budgeted_chars()
        );
        assert!(
            !pack.cross_scene_turns.is_empty(),
            "section 4 must retain prior scene turns after scene cut"
        );
        assert!(pack.cross_scene_turns.len() <= MAX_CROSS_SCENE_TURNS);
        let rendered = pack.render_prompt_sections();
        assert!(rendered.contains("Speaker Cards:"));
        assert!(rendered.contains("Yosuke"));
        assert!(rendered.contains("Recent Prior Turns:"));
    }

    #[test]
    fn speaker_aware_cache_key_separates_speakers_and_invalidates_on_glossary_version() {
        let mut store = ContextStore::for_profile("persona4");
        let yosuke = store.resolve_speaker("花村 陽介");
        let yukiko = store.resolve_speaker("天城 雪子");

        let k_yosuke = build_context_cache_key(
            "openai",
            "ja",
            "en",
            store.profile(),
            Some(yosuke),
            store.glossary_version(),
            "どうなってんだ一体…？",
        );
        let k_yukiko = build_context_cache_key(
            "openai",
            "ja",
            "en",
            store.profile(),
            Some(yukiko),
            store.glossary_version(),
            "どうなってんだ一体…？",
        );
        assert_ne!(k_yosuke, k_yukiko);

        store.bump_glossary_version();
        let k_yosuke_v2 = build_context_cache_key(
            "openai",
            "ja",
            "en",
            store.profile(),
            Some(yosuke),
            store.glossary_version(),
            "どうなってんだ一体…？",
        );
        assert_ne!(k_yosuke, k_yosuke_v2);
    }

    #[test]
    fn term_lock_keeps_first_accepted_spelling_across_three_scenes() {
        let mut store = ContextStore::for_profile("persona4");
        let first = store.lock_term("マヨナカテレビ", "Midnight Channel");
        let second = store.lock_term("マヨナカテレビ", "Mayonaka TV");
        assert_eq!(first, "Midnight Channel");
        assert_eq!(second, "Midnight Channel");

        for scene_gen in 1..=3 {
            let pack = store.assemble(&[], scene_gen, DEFAULT_CONTEXT_BUDGET_CHARS);
            assert!(pack
                .term_locks
                .iter()
                .any(|(k, v)| k == "マヨナカテレビ" && v == "Midnight Channel"));
        }
    }

    #[test]
    fn validator_substitutes_known_card_variation_and_retries_at_most_once() {
        let store = ContextStore::for_profile("persona4");
        let pack = store.assemble(&["花村 陽介".to_string()], 1, DEFAULT_CONTEXT_BUDGET_CHARS);

        // Invented romanization variation "Yousuke Hanamura" -> locked "Yosuke Hanamura"
        let (fixed, violated) = enforce_locked_names("Yousuke Hanamura is right here.", &pack);
        assert!(violated);
        assert!(fixed.contains("Yosuke Hanamura"));

        // Retry helper executes at most one corrective call.
        let mut attempts = 0usize;
        let out =
            validate_with_single_retry("Yousuke Hanamura is right here.", &pack, |_cards_hint| {
                attempts += 1;
                "Yosuke Hanamura is right here.".to_string()
            });
        assert_eq!(attempts, 1);
        assert!(out.contains("Yosuke Hanamura"));
    }

    #[test]
    fn rolling_summary_triggers_every_50_turns_and_stays_within_200_words() {
        let mut store = ContextStore::for_profile("persona4");
        let mut job_count = 0usize;
        for i in 0..55 {
            store.observe(vec![TurnRecord {
                scene_gen: 1,
                speaker: Some("花村 陽介".into()),
                role: Role::Dialogue,
                source: format!("セリフ{i}"),
                translation: format!(
                    "In turn {i} Yosuke checks the midnight channel with Chie and Yukiko."
                ),
            }]);
            if let Some(batch) = store.take_pending_summary_batch() {
                job_count += 1;
                let summary = summarize_turns_locally(&batch);
                assert!(store.apply_summary(summary));
            }
        }
        assert_eq!(job_count, 1);
        let summary = store.summary().expect("summary must exist after 50 turns");
        assert!(!summary.is_empty());
        assert!(
            summary.split_whitespace().count() <= MAX_SUMMARY_WORDS,
            "summary exceeded {} words",
            MAX_SUMMARY_WORDS
        );
    }

    #[test]
    fn background_summary_worker_does_not_block_tick() {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<Vec<TurnRecord>>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<String>();
        let worker = std::thread::spawn(move || {
            if let Ok(batch) = job_rx.recv() {
                std::thread::sleep(std::time::Duration::from_millis(60));
                let _ = done_tx.send(summarize_turns_locally(&batch));
            }
        });
        let mut store = ContextStore::for_profile("persona4");
        for i in 0..50 {
            store.observe(vec![TurnRecord {
                scene_gen: 1,
                speaker: Some("花村 陽介".into()),
                role: Role::Dialogue,
                source: format!("line{i}"),
                translation: format!("Translated line {i}"),
            }]);
        }
        let batch = store.take_pending_summary_batch().expect("50-turn batch");
        job_tx.send(batch).unwrap();

        // Non-blocking poll returns immediately while worker is still sleeping.
        let t0 = std::time::Instant::now();
        assert!(done_rx.try_recv().is_err());
        assert!(t0.elapsed() < std::time::Duration::from_millis(16));

        let summary = done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        assert!(store.apply_summary(summary));
        assert!(store.summary().is_some());
        worker.join().unwrap();
    }

    #[test]
    fn persistence_roundtrips_and_rejects_schema_version_mismatch() {
        let dir = std::env::temp_dir().join(format!(
            "waytrans-context-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("persona4.json");

        let mut store = ContextStore::for_profile("persona4");
        store.lock_term("マヨナカテレビ", "Midnight Channel");
        store.observe(vec![TurnRecord {
            scene_gen: 1,
            speaker: Some("花村 陽介".into()),
            role: Role::Dialogue,
            source: "どうなってんだ一体…？".into(),
            translation: "What on earth is going on...?".into(),
        }]);
        store.apply_summary("Yosuke checked the Midnight Channel.".into());
        store.save_to_path(&path).unwrap();

        let reloaded = ContextStore::load_from_path(&path).unwrap();
        assert_eq!(reloaded.profile(), "persona4");
        assert_eq!(
            reloaded
                .term_locks()
                .get("マヨナカテレビ")
                .map(String::as_str),
            Some("Midnight Channel")
        );
        assert!(reloaded
            .characters()
            .iter()
            .any(|c| c.romanized.contains("Yosuke")));
        assert_eq!(reloaded.len(), 1);
        assert_eq!(
            reloaded.summary(),
            Some("Yosuke checked the Midnight Channel.")
        );

        // Schema version bump must be rejected cleanly without silent corruption.
        let mut raw_val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        raw_val["schema_version"] = serde_json::json!(CONTEXT_SCHEMA_VERSION + 99);
        std::fs::write(&path, serde_json::to_string(&raw_val).unwrap()).unwrap();
        let err = ContextStore::load_from_path(&path)
            .expect_err("mismatched schema version must be rejected");
        assert!(err.contains("schema_version"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn card(id: usize, canonical_jp: &str, romanized: &str) -> CharacterCard {
        CharacterCard {
            id: CharacterId(id),
            canonical_jp: canonical_jp.to_string(),
            aliases: Vec::new(),
            romanized: romanized.to_string(),
            pronouns: None,
            note: None,
            lines_spoken: 0,
        }
    }

    #[test]
    fn enforce_locked_names_never_corrupts_common_english_words() {
        let pack = ContextPack {
            glossary_version: 1,
            speaker_cards: vec![
                card(0, "久慈川りせ", "Rise Kujikawa"),
                card(1, "里中千枝", "Chie Satonaka"),
            ],
            term_locks: Vec::new(),
            current_scene_turns: Vec::new(),
            cross_scene_turns: Vec::new(),
            summary: None,
        };
        let clean = "The risk is low, so we rose early, ate rice, and did not arise from the wise ride to rinse the chin, chip, chief, and chime.";
        let (out, violated) = enforce_locked_names(clean, &pack);
        assert!(!violated, "clean English must not trigger locked-name violation: {out}");
        assert_eq!(out, clean);
    }

    #[test]
    fn enforce_locked_names_corrects_proper_noun_drifts_on_whole_words() {
        let pack = ContextPack {
            glossary_version: 1,
            speaker_cards: vec![
                card(0, "花村陽介", "Yosuke Hanamura"),
                card(1, "伊織順平", "Junpei Iori"),
                card(2, "真田明彦", "Akihiko Sanada"),
            ],
            term_locks: Vec::new(),
            current_scene_turns: Vec::new(),
            cross_scene_turns: Vec::new(),
            summary: None,
        };
        let input = "Yousuke Hanamuro and Junpey met Akihico Sanoda.";
        let (out, violated) = enforce_locked_names(input, &pack);
        assert!(violated);
        assert_eq!(out, "Yosuke Hanamura and Junpei met Akihiko Sanada.");
    }
}

/// Number of newly recorded turns before triggering a background rolling summary (FR6).
pub const SUMMARY_TURN_INTERVAL: usize = 50;

/// Maximum word count retained in a rolling story summary (FR6).
pub const MAX_SUMMARY_WORDS: usize = 200;

/// Current on-disk schema version for per-profile persisted context (FR7).
pub const CONTEXT_SCHEMA_VERSION: u32 = 1;

/// On-disk versioned snapshot of a profile's `ContextStore` (FR7).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedContext {
    schema_version: u32,
    profile: String,
    glossary_version: u64,
    characters: Vec<CharacterCard>,
    term_locks: HashMap<String, String>,
    summary: Option<String>,
    turns: VecDeque<TurnRecord>,
}

/// Default per-profile cache file path under the waytrans cache directory (FR7).
pub fn default_context_cache_path(profile: &str) -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let safe_profile: String = profile
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let filename = if safe_profile.is_empty() {
        "default.json".to_string()
    } else {
        format!("{safe_profile}.json")
    };
    base.join("waytrans").join("context").join(filename)
}

/// Deterministically condense a batch of oldest turns into at most `MAX_SUMMARY_WORDS` words (FR6).
pub fn summarize_turns_locally(turns: &[TurnRecord]) -> String {
    let mut words = Vec::new();
    for t in turns {
        let line = match &t.speaker {
            Some(sp) if !sp.trim().is_empty() => format!("{}: {}", sp.trim(), t.translation.trim()),
            _ => t.translation.trim().to_string(),
        };
        for w in line.split_whitespace() {
            if words.len() >= MAX_SUMMARY_WORDS {
                return words.join(" ");
            }
            words.push(w.to_string());
        }
    }
    words.join(" ")
}

/// Build a speaker-aware, glossary-versioned cache key (FR4).
pub fn build_context_cache_key(
    engine: &str,
    source_lang: &str,
    target_lang: &str,
    profile: &str,
    speaker_id: Option<CharacterId>,
    glossary_version: u64,
    source_text: &str,
) -> String {
    let sp = speaker_id
        .map(|id| id.0.to_string())
        .unwrap_or_else(|| "none".into());
    format!(
        "ctx:{engine}:{source_lang}:{target_lang}:{profile}:{sp}:gv{glossary_version}:{}",
        compact_jp(source_text)
    )
}

impl ContextStore {
    /// Increment the glossary version so older cache keys are invalidated (FR4).
    pub fn bump_glossary_version(&mut self) {
        self.glossary_version = self.glossary_version.saturating_add(1);
    }

    /// Lock a glossary term spelling using first-accepted-wins semantics (FR4).
    pub fn lock_term(&mut self, source_term: &str, target_spelling: &str) -> String {
        let key = source_term.trim().to_string();
        if let Some(existing) = self.term_locks.get(&key) {
            return existing.clone();
        }
        let val = target_spelling.trim().to_string();
        if !key.is_empty() && !val.is_empty() {
            self.term_locks.insert(key, val.clone());
        }
        val
    }

    /// If the ledger has reached `SUMMARY_TURN_INTERVAL` turns, return a copy of the oldest
    /// turns so a background worker can summarize them without blocking a live tick (FR6).
    pub fn take_pending_summary_batch(&self) -> Option<Vec<TurnRecord>> {
        if self.turns.len() < SUMMARY_TURN_INTERVAL || self.summary.is_some() {
            return None;
        }
        Some(
            self.turns
                .iter()
                .take(SUMMARY_TURN_INTERVAL)
                .cloned()
                .collect(),
        )
    }

    /// Apply a completed summary on the tick thread, truncating to `MAX_SUMMARY_WORDS` (FR6).
    pub fn apply_summary(&mut self, raw_summary: String) -> bool {
        let trimmed: Vec<&str> = raw_summary
            .split_whitespace()
            .take(MAX_SUMMARY_WORDS)
            .collect();
        if trimmed.is_empty() {
            return false;
        }
        self.summary = Some(trimmed.join(" "));
        true
    }

    /// Persist the store per profile with `CONTEXT_SCHEMA_VERSION` (FR7).
    pub fn save_to_path(&self, path: &std::path::Path) -> std::result::Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create context cache dir {:?}: {e}", parent))?;
        }
        let payload = PersistedContext {
            schema_version: CONTEXT_SCHEMA_VERSION,
            profile: self.profile.clone(),
            glossary_version: self.glossary_version,
            characters: self.characters.clone(),
            term_locks: self.term_locks.clone(),
            summary: self.summary.clone(),
            turns: self.turns.clone(),
        };
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serialize context store: {e}"))?;
        std::fs::write(path, json).map_err(|e| format!("write context cache {:?}: {e}", path))
    }

    /// Load a persisted store, rejecting mismatched schema versions without silent corruption (FR7).
    pub fn load_from_path(path: &std::path::Path) -> std::result::Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read context cache {:?}: {e}", path))?;
        let data: PersistedContext = serde_json::from_str(&raw)
            .map_err(|e| format!("parse context cache {:?}: {e}", path))?;
        if data.schema_version != CONTEXT_SCHEMA_VERSION {
            return Err(format!(
                "unsupported context schema_version {} (expected {}) in {:?}",
                data.schema_version, CONTEXT_SCHEMA_VERSION, path
            ));
        }
        let mut turns = data.turns;
        while turns.len() > DEFAULT_LEDGER_CAPACITY {
            turns.pop_front();
        }
        Ok(Self {
            profile: data.profile,
            glossary_version: data.glossary_version,
            capacity: DEFAULT_LEDGER_CAPACITY,
            characters: data.characters,
            turns,
            term_locks: data.term_locks,
            summary: data.summary,
        })
    }
}

/// Enforce locked spellings from known character cards and term locks in `output` (FR5).
/// Returns `(corrected_output, had_violation)`.
///
/// Scoped strictly to known cards/aliases (no open-vocabulary NER).
pub fn enforce_locked_names(output: &str, pack: &ContextPack) -> (String, bool) {
    let mut result = output.to_string();
    let mut violated = false;

    for card in &pack.speaker_cards {
        let canonical = card.romanized.trim();
        if canonical.is_empty() {
            continue;
        }
        let canonical_lower = canonical.to_ascii_lowercase();
        for canon_word_raw in canonical.split_whitespace() {
            let canon_word =
                canon_word_raw.trim_matches(|c: char| !c.is_ascii_alphabetic());
            if canon_word.len() < 4 {
                continue;
            }
            let cw_lower = canon_word.to_ascii_lowercase();
            let canon_proper = canon_word
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase());
            let mut spans = Vec::new();
            let bytes = result.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                if bytes[i].is_ascii_alphabetic() {
                    let start = i;
                    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    spans.push((start, i));
                } else {
                    i += 1;
                }
            }
            let mut replacements = Vec::new();
            for (start, end) in spans {
                let tok = &result[start..end];
                if tok.len() < 3 {
                    continue;
                }
                let tl = tok.to_ascii_lowercase();
                if tl == cw_lower {
                    if canon_proper
                        && canon_word.len() >= 5
                        && tok != canon_word
                        && tok
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_uppercase())
                    {
                        replacements.push((start, end, canon_word.to_string()));
                    }
                    continue;
                }
                if canon_proper
                    && canon_word.len() >= 5
                    && tok.len() >= 5
                    && tok
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase())
                    && edit_distance(&tl, &cw_lower) == 1
                    && !canonical_lower.contains(&tl)
                {
                    replacements.push((start, end, canon_word.to_string()));
                }
            }
            if replacements.is_empty() {
                continue;
            }
            for (start, end, replacement) in replacements.into_iter().rev() {
                result.replace_range(start..end, &replacement);
            }
            violated = true;
        }
    }

    (result, violated)
}

/// Validate output against `pack`; on violation, invoke `retry_fn` at most once with the
/// locked card list hint, then fall back to deterministic locked-name substitution (FR5).
pub fn validate_with_single_retry<F>(
    initial_output: &str,
    pack: &ContextPack,
    mut retry_fn: F,
) -> String
where
    F: FnMut(&str) -> String,
{
    let (sanitized, violated) = enforce_locked_names(initial_output, pack);
    if !violated {
        return sanitized;
    }
    let hint = pack.render_prompt_sections();
    let retried = retry_fn(&hint);
    let (final_out, _) = enforce_locked_names(&retried, pack);
    final_out
}
