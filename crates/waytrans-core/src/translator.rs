use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;
use tracing::debug;

use crate::layout::is_cjk_char;
use crate::types::{DialogueBlock, DialogueTurn, Engine, Result, WaytransError};

static CACHE_TRAILING_PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[…・.。、\s]+$").expect("valid regex"));
static CONTEXT_PREFIX_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^(?:Context|Background|Question|Option|Choice|Line|Lines|Dialogue|Prompt|Speech|Serif|Subtitle|Speaker|Message|Text|Translation|Q|A|話者|台詞|質問|選択肢|文脈)\s*\d*\s*[:：\-—]\s*",
    )
    .expect("valid regex")
});
static JA_HESITANT_QUESTION_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(みようか)(?:…+|[・.]{2,})$").expect("valid regex"));
static DUP_THE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bthe\s+the\b").expect("valid regex"));
static MULTI_NL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s*\n+\s*").expect("valid regex"));
static MULTI_WS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[ \t]{2,}").expect("valid regex"));
static SPACE_BEFORE_PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\s+([!?.,;:])").expect("valid regex"));
static BROKEN_ELLIPSIS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?:\.\s+\.\s+\.|\.{4,})").expect("valid regex"));
static PIPE_SPLIT_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s*\|\|\|\s*").expect("valid regex"));
static JSON_OBJECT_EXTRACT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\{[\s\S]*\}").expect("valid regex"));
static JSON_ARRAY_EXTRACT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\[[\s\S]*\]").expect("valid regex"));
static LLM_LEADING_TAG_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(?:\d+[.)]\s*|\[[^\]]{1,24}\]\s*)+").expect("valid regex"));
static LEAKED_ROLE_PREFIX_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^(?:\.\s*(?:choice|option|dialogue|speaker|prompt|line|lines|context|history|subtitle|text|translation|narration|thought|monologue)\s*[,:：]\s*|(?:choice|dialogue|speaker|prompt|context|subtitle|translation|narration|thought|inner\s+thought|monologue|note|話者|台詞|質問|選択肢|文脈)\s*\d*\s*[:：]\s*|(?:line|lines)\s*\d+\s*[:：]\s*)+",
    )
    .expect("valid regex")
});
static LEADING_STRAY_PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[,;、，；]+\s*").expect("valid regex"));
static CACHE_SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);
const CACHE_SAVE_DEBOUNCE: Duration = Duration::from_secs(2);

const BROWSER_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

pub struct BoundedLruCache {
    maxsize: usize,
    inner: Mutex<LruState>,
}

struct LruState {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

impl BoundedLruCache {
    pub fn new(maxsize: usize) -> Self {
        Self {
            maxsize: maxsize.max(1),
            inner: Mutex::new(LruState {
                map: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let mut guard = self.inner.lock().ok()?;
        let val = guard.map.get(key)?.clone();
        guard.order.retain(|k| k != key);
        guard.order.push_back(key.to_string());
        Some(val)
    }

    pub fn set(&self, key: String, value: String) {
        if value.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if guard.map.contains_key(&key) {
            guard.order.retain(|k| k != &key);
        }
        guard.map.insert(key.clone(), value);
        guard.order.push_back(key);
        while guard.map.len() > self.maxsize {
            if let Some(oldest) = guard.order.pop_front() {
                guard.map.remove(&oldest);
            }
        }
    }

    pub fn snapshot(&self) -> HashMap<String, String> {
        self.inner
            .lock()
            .map(|g| g.map.clone())
            .unwrap_or_default()
    }
}

fn default_cache_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("waytrans")
        .join("translations.json")
}

fn default_glossary_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("waytrans")
        .join("glossary.json")
}

fn default_profiles_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("waytrans")
        .join("profiles")
}

fn normalize_cache_text(text: &str) -> String {
    CACHE_TRAILING_PUNCT_RE.replace(text.trim(), "").into_owned()
}

fn compact_cjk_ws(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '\u{3000}')
        .collect()
}

fn replace_cjk_tolerant(haystack: &str, needle: &str, replacement: &str) -> String {
    if haystack.contains(needle) {
        return haystack.replace(needle, replacement);
    }
    if needle.chars().any(is_cjk_char) {
        let compact_needle = compact_cjk_ws(needle);
        if !compact_needle.is_empty() {
            if haystack.contains(&compact_needle) {
                return haystack.replace(&compact_needle, replacement);
            }
            if compact_cjk_ws(haystack) == compact_needle {
                return replacement.to_string();
            }
        }
    }
    haystack.to_string()
}

pub fn apply_glossary(text: &str, glossary: &HashMap<String, String>) -> String {
    if glossary.is_empty() {
        return text.to_string();
    }
    let mut entries: Vec<(&String, &String)> = glossary.iter().collect();
    entries.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
    let mut out = text.to_string();
    for (src, dst) in entries {
        out = replace_cjk_tolerant(&out, src.as_str(), dst.as_str());
    }
    out
}

use crate::context::{
    build_context_cache_key, compact_jp, validate_with_single_retry, ContextPack,
};
use crate::vn_layout::{classify_block_roles, strip_decorative_vn_brackets, ClassifiedBlock};

pub fn pure_glossary_translation(
    text: &str,
    source_lang: &str,
    target_lang: &str,
    glossary: &HashMap<String, String>,
) -> Option<String> {
    if glossary.is_empty() || !is_cjk_lang(source_lang) || is_cjk_lang(target_lang) {
        return None;
    }
    let trimmed = strip_decorative_vn_brackets(text.trim());
    if trimmed.is_empty() || !trimmed.chars().any(is_cjk_char) {
        return None;
    }
    let replaced = apply_glossary(trimmed, glossary);
    let cleaned = clean_translated_text(&replaced);
    if cleaned != trimmed && !cleaned.is_empty() && !cleaned.chars().any(is_cjk_char) {
        Some(cleaned)
    } else {
        None
    }
}

/// Normalize unambiguous colloquial Japanese contractions, glottal stops, and VN punctuation
/// before sending to Google MT (which often mangles spoken slang like `つーか` or `っ！`),
/// without altering LLM inputs or cache keys.
pub fn normalize_ja_for_mt(text: &str) -> String {
    let mut out = text.to_string();
    for (slang, std_form) in [
        ("っつーか", "っていうか"),
        ("つーか", "っていうか"),
        ("っつーの", "っていうの"),
        ("なってんだ", "なっているんだ"),
        ("めんどくせー", "めんどくさい"),
        ("めんどくせえ", "めんどくさい"),
        ("わかんねー", "わからない"),
        ("わかんねえ", "わからない"),
        ("わからねー", "わからない"),
        ("わからねえ", "わからない"),
        ("うるせー", "うるさい"),
        ("うるせえ", "うるさい"),
        ("できねー", "できない"),
        ("できねえ", "できない"),
        ("知らねー", "知らない"),
        ("知らねえ", "知らない"),
        ("しらねー", "しらない"),
        ("しらねえ", "しらない"),
        ("すまねー", "すまない"),
        ("すまねえ", "すまない"),
        ("いけねー", "いけない"),
        ("じゃねー", "じゃない"),
        ("じゃねえ", "じゃない"),
        ("ちげー", "ちがう"),
        ("ちげえ", "ちがう"),
        ("すげー", "すごい"),
        ("すげえ", "すごい"),
        ("やべー", "やばい"),
        ("やべえ", "やばい"),
        ("うめー", "うまい"),
        ("うめえ", "うまい"),
        ("てめー", "てめえ"),
        ("おめー", "おまえ"),
        ("おめえ", "おまえ"),
        ("……", "…"),
        ("・・・", "…"),
        ("――", "—"),
        ("──", "—"),
        ("っ！", "！"),
        ("ッ！", "！"),
        ("っ？", "？"),
        ("ッ？", "？"),
        ("っ…", "…"),
        ("ッ…", "…"),
    ] {
        if out.contains(slang) {
            out = out.replace(slang, std_form);
        }
    }
    out
}

pub fn prepare_source_text_with_glossary(
    text: &str,
    source_lang: &str,
    glossary: &HashMap<String, String>,
) -> String {
    let out = apply_glossary(text, glossary);
    if source_lang.to_ascii_lowercase().starts_with("ja") {
        JA_HESITANT_QUESTION_RE.replace(&out, "${1}？...").into_owned()
    } else {
        out
    }
}

fn prepare_for_google_mt(
    text: &str,
    source_lang: &str,
    glossary: &HashMap<String, String>,
) -> String {
    let base = prepare_source_text_with_glossary(text, source_lang, glossary);
    if source_lang.to_ascii_lowercase().starts_with("ja") {
        normalize_ja_for_mt(&base)
    } else {
        base
    }
}

pub fn prepare_source_text(text: &str, source_lang: &str, _target_lang: &str) -> String {
    let empty = HashMap::new();
    prepare_source_text_with_glossary(text, source_lang, &empty)
}

pub fn clean_translated_text(text: &str) -> String {
    let mut cleaned = text
        .trim()
        .replace(['「', '」', '『', '』', '【', '】'], "")
        .replace("? ...", "?...");
    cleaned = BROKEN_ELLIPSIS_RE.replace_all(&cleaned, "...").into_owned();
    cleaned = SPACE_BEFORE_PUNCT_RE.replace_all(&cleaned, "$1").into_owned();
    cleaned = MULTI_WS_RE.replace_all(&cleaned, " ").into_owned();
    cleaned = DUP_THE_RE.replace_all(&cleaned, "the").into_owned();
    cleaned.trim().to_string()
}

fn is_leading_contraction_apostrophe(rest: &str) -> bool {
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    if word.is_empty() {
        return false;
    }
    if word.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return true;
    }
    matches!(
        word.to_ascii_lowercase().as_str(),
        "cause"
            | "em"
            | "til"
            | "till"
            | "tis"
            | "twas"
            | "twere"
            | "twill"
            | "twould"
            | "round"
            | "bout"
            | "neath"
            | "gainst"
            | "n"
            | "s"
            | "d"
            | "ll"
            | "ve"
            | "re"
            | "m"
    )
}

fn outer_double_quotes_enclose_whole(chars: &[char]) -> bool {
    let mut in_quote = true;
    for &c in &chars[1..chars.len() - 1] {
        if matches!(c, '"' | '“' | '”') {
            in_quote = !in_quote;
            if !in_quote {
                return false;
            }
        }
    }
    in_quote
}

fn strip_outer_quotes(s: &str) -> &str {
    let mut t = s.trim();
    loop {
        let chars: Vec<char> = t.chars().collect();
        if chars.len() >= 2
            && matches!(chars[0], '"' | '“')
            && matches!(chars[chars.len() - 1], '"' | '”')
            && outer_double_quotes_enclose_whole(&chars)
        {
            let start = chars[0].len_utf8();
            let end = t.len() - chars[chars.len() - 1].len_utf8();
            t = t[start..end].trim();
            continue;
        }
        if chars.len() >= 2
            && matches!(chars[0], '\'' | '‘')
            && matches!(chars[chars.len() - 1], '\'' | '’')
        {
            let start = chars[0].len_utf8();
            let end = t.len() - chars[chars.len() - 1].len_utf8();
            t = t[start..end].trim();
            continue;
        }
        if let Some(&first) = chars.first() {
            if matches!(first, '"' | '“' | '”') {
                let count = chars.iter().filter(|&&c| matches!(c, '"' | '“' | '”')).count();
                if count % 2 == 1 {
                    t = t[first.len_utf8()..].trim();
                    continue;
                }
            } else if matches!(first, '\'' | '‘' | '’') {
                let rest = &t[first.len_utf8()..];
                let rest_has_closing = chars[1..].iter().any(|&c| matches!(c, '\'' | '’'));
                if !rest_has_closing && !is_leading_contraction_apostrophe(rest) {
                    t = rest.trim();
                    continue;
                }
            }
        }
        if let Some(&last) = chars.last() {
            if matches!(last, '"' | '“' | '”') {
                let prev_is_digit = chars
                    .len()
                    .checked_sub(2)
                    .and_then(|i| chars.get(i))
                    .is_some_and(|c| c.is_ascii_digit());
                let count = chars.iter().filter(|&&c| matches!(c, '"' | '“' | '”')).count();
                if count % 2 == 1 && !prev_is_digit {
                    t = t[..t.len() - last.len_utf8()].trim();
                    continue;
                }
            }
        }
        break;
    }
    t
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharacterEntry {
    pub name: String,
    pub pronouns: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlossaryData {
    pub characters: HashMap<String, CharacterEntry>,
    pub terms: HashMap<String, String>,
    pub window_match: Vec<String>,
}

impl GlossaryData {
    pub fn to_flat_map(&self) -> HashMap<String, String> {
        let mut out = self.terms.clone();
        for (k, entry) in &self.characters {
            out.insert(k.clone(), entry.name.clone());
        }
        out
    }

    pub fn extend(&mut self, other: GlossaryData) {
        self.terms.extend(other.terms);
        self.characters.extend(other.characters);
        for pat in other.window_match {
            if !self.window_match.contains(&pat) {
                self.window_match.push(pat);
            }
        }
    }
}

pub fn load_glossary_data(path: Option<&Path>) -> GlossaryData {
    let target = path.map(PathBuf::from).unwrap_or_else(default_glossary_path);
    let Ok(raw) = fs::read_to_string(&target) else {
        return GlossaryData::default();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return GlossaryData::default();
    };
    let mut data = GlossaryData::default();
    if let Some(Value::Array(arr)) = map.get("window_match") {
        for item in arr {
            if let Some(s) = item.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    data.window_match.push(t.to_string());
                }
            }
        }
    }
    if let Some(Value::Object(chars)) = map.get("characters") {
        for (k, v) in chars {
            let key = k.trim();
            if key.is_empty() {
                continue;
            }
            match v {
                Value::String(s) => {
                    let name = s.trim();
                    if !name.is_empty() {
                        data.characters.insert(
                            key.to_string(),
                            CharacterEntry {
                                name: name.to_string(),
                                pronouns: None,
                                note: None,
                            },
                        );
                    }
                }
                Value::Object(obj) => {
                    let name = obj
                        .get("name")
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if name.is_empty() {
                        continue;
                    }
                    let pronouns = obj
                        .get("pronouns")
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let note = obj
                        .get("note")
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    data.characters.insert(
                        key.to_string(),
                        CharacterEntry {
                            name: name.to_string(),
                            pronouns,
                            note,
                        },
                    );
                }
                _ => {}
            }
        }
    }
    if let Some(Value::Object(terms)) = map.get("terms") {
        for (k, v) in terms {
            if let Some(s) = v.as_str() {
                let key = k.trim();
                let val = s.trim();
                if !key.is_empty() && !val.is_empty() {
                    data.terms.insert(key.to_string(), val.to_string());
                }
            }
        }
    }
    for (k, v) in map {
        if k != "characters" && k != "terms" && k != "window_match" {
            if let Some(s) = v.as_str() {
                let key = k.trim();
                let val = s.trim();
                if !key.is_empty() && !val.is_empty() {
                    data.terms.insert(key.to_string(), val.to_string());
                }
            }
        }
    }
    data
}

pub fn load_user_glossary(path: Option<&Path>) -> HashMap<String, String> {
    load_glossary_data(path).to_flat_map()
}

fn builtin_profiles() -> Vec<(&'static str, GlossaryData)> {
    let mut out = Vec::new();

    // Persona 4 Golden (Steam / JP & EN titles)
    let mut p4g = GlossaryData::default();
    p4g.window_match = vec![
        "persona 4".into(),
        "ペルソナ4".into(),
        "steam_app_1113000".into(),
        "p4g".into(),
    ];
    for (jp, name, pronouns, note) in [
        ("花村陽介", "Yosuke Hanamura", "he/him", None),
        ("陽介", "Yosuke", "he/him", None),
        ("里中千枝", "Chie Satonaka", "she/her", None),
        ("千枝", "Chie", "she/her", None),
        ("天城雪子", "Yukiko Amagi", "she/her", None),
        ("雪子", "Yukiko", "she/her", None),
        ("堂島菜々子", "Nanako Dojima", "she/her", Some("young cousin")),
        ("菜々子", "Nanako", "she/her", Some("young cousin")),
        ("堂島遼太郎", "Ryotaro Dojima", "he/him", Some("uncle")),
        ("堂島", "Dojima", "he/him", Some("uncle")),
        ("巽完二", "Kanji Tatsumi", "he/him", None),
        ("完二", "Kanji", "he/him", None),
        ("久慈川りせ", "Rise Kujikawa", "she/her", None),
        ("りせ", "Rise", "she/her", None),
        ("白鐘直斗", "Naoto Shirogane", "she/her", None),
        ("直斗", "Naoto", "she/her", None),
        ("クマ", "Teddie", "he/him", None),
        ("足立透", "Tohru Adachi", "he/him", None),
        ("足立", "Adachi", "he/him", None),
        ("マリー", "Marie", "she/her", None),
        ("イゴール", "Igor", "he/him", None),
        ("マーガレット", "Margaret", "she/her", None),
    ] {
        p4g.characters.insert(
            jp.to_string(),
            CharacterEntry {
                name: name.to_string(),
                pronouns: Some(pronouns.to_string()),
                note: note.map(str::to_string),
            },
        );
    }
    for (jp, en) in [
        ("マヨナカテレビ", "the Midnight Channel"),
        ("ジュネス", "Junes"),
        ("稲羽市", "Inaba"),
        ("稲羽", "Inaba"),
        ("八十神高校", "Yasogami High"),
        ("ベルベットルーム", "the Velvet Room"),
        ("シャドウ", "Shadow"),
        ("ペルソナ", "Persona"),
    ] {
        p4g.terms.insert(jp.to_string(), en.to_string());
    }
    out.push(("persona4", p4g));

    let mut p3r = GlossaryData::default();
    p3r.window_match = vec![
        "persona 3".into(),
        "ペルソナ3".into(),
        "p3r".into(),
        "steam_app_2161700".into(),
    ];
    for (jp, name, pronouns, note) in [
        ("真田明彦", "Akihiko Sanada", "he/him", None),
        ("真田", "Sanada", "he/him", None),
        ("伊織順平", "Junpei Iori", "he/him", None),
        ("順平", "Junpei", "he/him", None),
        ("岳羽ゆかり", "Yukari Takeba", "she/her", None),
        ("ゆかり", "Yukari", "she/her", None),
        ("桐条美鶴", "Mitsuru Kirijo", "she/her", None),
        ("美鶴", "Mitsuru", "she/her", None),
        ("山岸風花", "Fuuka Yamagishi", "she/her", None),
        ("風花", "Fuuka", "she/her", None),
        ("アイギス", "Aigis", "she/her", None),
        ("コロマル", "Koromaru", "he/him", None),
        ("天田乾", "Ken Amada", "he/him", None),
        ("天田", "Amada", "he/him", None),
        ("荒垣真次郎", "Shinjiro Aragaki", "he/him", None),
        ("荒垣", "Aragaki", "he/him", None),
        ("望月綾時", "Ryoji Mochizuki", "he/him", None),
        ("綾時", "Ryoji", "he/him", None),
        ("エリザベス", "Elizabeth", "she/her", None),
        ("イゴール", "Igor", "he/him", None),
        ("ファルロス", "Pharos", "he/him", None),
        ("幾月修司", "Shuji Ikutsuki", "he/him", None),
        ("幾月", "Ikutsuki", "he/him", None),
    ] {
        p3r.characters.insert(
            jp.to_string(),
            CharacterEntry {
                name: name.to_string(),
                pronouns: Some(pronouns.to_string()),
                note: note.map(str::to_string),
            },
        );
    }
    for (jp, en) in [
        ("タルタロス・エントランス", "Tartarus Entrance"),
        ("タルタロス", "Tartarus"),
        ("影時間", "the Dark Hour"),
        ("特別課外活動部", "SEES"),
        ("ベルベットルーム", "the Velvet Room"),
        ("シャドウ", "Shadow"),
        ("ペルソナ", "Persona"),
    ] {
        p3r.terms.insert(jp.to_string(), en.to_string());
    }
    out.push(("persona3", p3r));

    // Steins;Gate
    let mut sg = GlossaryData::default();
    sg.window_match = vec![
        "steins;gate".into(),
        "シュタインズ・ゲート".into(),
        "steam_app_412830".into(),
    ];
    for (jp, name, pronouns) in [
        ("岡部倫太郎", "Rintaro Okabe", "he/him"),
        ("岡部", "Okabe", "he/him"),
        ("牧瀬紅莉栖", "Kurisu Makise", "she/her"),
        ("紅莉栖", "Kurisu", "she/her"),
        ("椎名まゆり", "Mayuri Shiina", "she/her"),
        ("まゆり", "Mayuri", "she/her"),
        ("橋田至", "Itaru Hashida", "he/him"),
        ("ダル", "Daru", "he/him"),
    ] {
        sg.characters.insert(
            jp.to_string(),
            CharacterEntry {
                name: name.to_string(),
                pronouns: Some(pronouns.to_string()),
                note: None,
            },
        );
    }
    sg.terms.insert(
        "電話レンジ(仮)".into(),
        "PhoneWave (name subject to change)".into(),
    );
    out.push(("steins_gate", sg));

    // Danganronpa
    let mut dr = GlossaryData::default();
    dr.window_match = vec![
        "danganronpa".into(),
        "ダンガンロンパ".into(),
        "steam_app_413410".into(),
        "steam_app_413420".into(),
    ];
    for (jp, name, pronouns) in [
        ("苗木誠", "Makoto Naegi", "he/him"),
        ("霧切響子", "Kyoko Kirigiri", "she/her"),
        ("モノクマ", "Monokuma", "he/him"),
    ] {
        dr.characters.insert(
            jp.to_string(),
            CharacterEntry {
                name: name.to_string(),
                pronouns: Some(pronouns.to_string()),
                note: None,
            },
        );
    }
    out.push(("danganronpa", dr));

    // Ace Attorney
    let mut aa = GlossaryData::default();
    aa.window_match = vec![
        "ace attorney".into(),
        "逆転裁判".into(),
        "steam_app_787480".into(),
    ];
    for (jp, name, pronouns) in [
        ("成歩堂龍一", "Phoenix Wright", "he/him"),
        ("成歩堂", "Wright", "he/him"),
        ("綾里真宵", "Maya Fey", "she/her"),
        ("御剣怜侍", "Miles Edgeworth", "he/him"),
    ] {
        aa.characters.insert(
            jp.to_string(),
            CharacterEntry {
                name: name.to_string(),
                pronouns: Some(pronouns.to_string()),
                note: None,
            },
        );
    }
    out.push(("ace_attorney", aa));

    out
}

fn builtin_profile_data(profile_name: &str) -> Option<GlossaryData> {
    let key = profile_name
        .trim()
        .trim_end_matches(".json")
        .to_ascii_lowercase();
    builtin_profiles()
        .into_iter()
        .find(|(name, _)| *name == key)
        .map(|(_, data)| data)
}

pub fn load_glossary_profile_data(
    profile_name: &str,
    profiles_dir: Option<&Path>,
) -> GlossaryData {
    let trimmed = profile_name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return GlossaryData::default();
    }
    let dir = profiles_dir
        .map(PathBuf::from)
        .unwrap_or_else(default_profiles_dir);
    let file_name = if trimmed.ends_with(".json") {
        trimmed.to_string()
    } else {
        format!("{trimmed}.json")
    };
    let path = dir.join(file_name);
    let mut merged = builtin_profile_data(trimmed).unwrap_or_default();
    if path.exists() {
        merged.extend(load_glossary_data(Some(&path)));
    }
    merged
}

pub fn load_glossary_profile(
    profile_name: &str,
    profiles_dir: Option<&Path>,
) -> HashMap<String, String> {
    load_glossary_profile_data(profile_name, profiles_dir).to_flat_map()
}

pub fn load_combined_glossary_data(
    glossary_path: Option<&Path>,
    profile_name: Option<&str>,
    profiles_dir: Option<&Path>,
) -> GlossaryData {
    let mut merged = load_glossary_data(glossary_path);
    if let Some(name) = profile_name {
        merged.extend(load_glossary_profile_data(name, profiles_dir));
    }
    merged
}

pub fn load_combined_glossary(
    glossary_path: Option<&Path>,
    profile_name: Option<&str>,
    profiles_dir: Option<&Path>,
) -> HashMap<String, String> {
    load_combined_glossary_data(glossary_path, profile_name, profiles_dir).to_flat_map()
}

pub fn pick_best_ollama_model(installed: &[String], preferred: Option<&str>) -> Option<String> {
    if installed.is_empty() {
        return None;
    }
    if let Some(pref) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(exact) = installed.iter().find(|m| m.as_str() == pref) {
            return Some(exact.clone());
        }
        let pref_base = pref.split(':').next().unwrap_or(pref);
        if let Some(base_match) = installed
            .iter()
            .find(|m| m.split(':').next().unwrap_or(m) == pref_base)
        {
            return Some(base_match.clone());
        }
        return Some(pref.to_string());
    }
    let priority = [
        "qwen2.5:7b",
        "qwen2.5:14b",
        "gemma3:12b",
        "gemma3:4b",
        "qwen2.5:3b",
    ];
    for candidate in priority {
        if let Some(found) = installed.iter().find(|m| m.as_str() == candidate) {
            return Some(found.clone());
        }
    }
    installed.first().cloned()
}

pub fn detect_local_ollama_model(preferred: Option<&str>) -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(300))
        .timeout_read(Duration::from_millis(400))
        .build();
    let resp = agent.get("http://127.0.0.1:11434/api/tags").call().ok()?;
    let val: Value = resp.into_json().ok()?;
    let models = val.get("models")?.as_array()?;
    let names: Vec<String> = models
        .iter()
        .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .filter(|n| !n.is_empty())
        .collect();
    pick_best_ollama_model(&names, preferred)
}

pub const OLLAMA_SESSION_KEEP_ALIVE: i64 = -1;

pub fn is_local_ollama_url(api_url: Option<&str>) -> bool {
    let Some(url) = api_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    url.starts_with("http://127.0.0.1:11434") || url.starts_with("http://localhost:11434")
}

pub fn build_openai_chat_payload(
    url: &str,
    model: &str,
    system_prompt: &str,
    user_payload: &str,
) -> Value {
    let mut body = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_payload }
        ],
        "temperature": 0.1,
        "response_format": { "type": "json_object" }
    });
    if is_local_ollama_url(Some(url)) {
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "keep_alive".to_string(),
                Value::from(OLLAMA_SESSION_KEEP_ALIVE),
            );
        }
    }
    body
}

pub fn unload_local_ollama_model_at(endpoint: &str, model_name: &str) {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(300))
        .timeout_read(Duration::from_millis(1000))
        .build();
    let _ = agent.post(endpoint).send_json(serde_json::json!({
        "model": model_name,
        "keep_alive": 0
    }));
}

pub fn unload_local_ollama_model(api_url: Option<&str>, model: Option<&str>) {
    if !is_local_ollama_url(api_url) {
        return;
    }
    let model_name = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("WAYTRANS_MODEL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "qwen2.5:3b".to_string());
    unload_local_ollama_model_at("http://127.0.0.1:11434/api/generate", &model_name);
}

pub fn find_profile_for_window(
    window_title: &str,
    window_class: &str,
    profiles_dir: Option<&Path>,
) -> Option<String> {
    let title_low = window_title.to_ascii_lowercase();
    let class_low = window_class.to_ascii_lowercase();
    if title_low.is_empty() && class_low.is_empty() {
        return None;
    }
    let dir = profiles_dir
        .map(PathBuf::from)
        .unwrap_or_else(default_profiles_dir);
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|ent| ent.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        paths.sort();

        for path in paths {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let data = load_glossary_data(Some(&path));
            if !data.window_match.is_empty() {
                let matched = data.window_match.iter().any(|pat| {
                    let p = pat.to_ascii_lowercase();
                    !p.is_empty() && (title_low.contains(&p) || class_low.contains(&p))
                });
                if matched {
                    return Some(stem.to_string());
                }
            } else if stem.len() >= 3 {
                let s = stem.to_ascii_lowercase();
                if title_low.contains(&s) || class_low.contains(&s) {
                    return Some(stem.to_string());
                }
            }
        }
    }
    for (name, data) in builtin_profiles() {
        let matched = data.window_match.iter().any(|pat| {
            let p = pat.to_ascii_lowercase();
            !p.is_empty() && (title_low.contains(&p) || class_low.contains(&p))
        });
        if matched {
            return Some(name.to_string());
        }
    }
    None
}

/// Match the first window `(title, class)` in priority order (focused window first,
/// then other open windows) against user or built-in game profiles.
pub fn find_profile_for_windows(
    windows: &[(String, String)],
    profiles_dir: Option<&Path>,
) -> Option<String> {
    for (title, class) in windows {
        if let Some(profile) = find_profile_for_window(title, class, profiles_dir) {
            return Some(profile);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct BlockMeta {
    pub index: usize,
    pub text: String,
    pub role: &'static str,
    pub speaker: String,
}

pub fn block_metas_from_classified(classified: &[ClassifiedBlock]) -> Vec<BlockMeta> {
    classified
        .iter()
        .enumerate()
        .map(|(i, cb)| BlockMeta {
            index: i,
            text: cb.block.combined_text.trim().to_string(),
            role: cb.role.as_str(),
            speaker: cb.speaker.clone().unwrap_or_default(),
        })
        .collect()
}

pub fn detect_block_roles_and_speakers(
    blocks: &[DialogueBlock],
    viewport_height: i32,
) -> Vec<BlockMeta> {
    let classified = classify_block_roles(blocks, viewport_height);
    block_metas_from_classified(&classified)
}

fn parse_llm_json_array_inner(
    raw_text: &str,
    expected_len: usize,
    allow_empty: bool,
) -> Option<Vec<String>> {
    if raw_text.trim().is_empty() || expected_len == 0 {
        return None;
    }
    let mut cleaned = raw_text.trim().to_string();
    if let Some(fence_start) = cleaned.find("```") {
        let after_fence = &cleaned[fence_start + 3..];
        if let Some(nl) = after_fence.find('\n') {
            let body = &after_fence[nl + 1..];
            if let Some(end) = body.rfind("```") {
                cleaned = body[..end].trim().to_string();
            }
        }
    }

    let mut parsed: Option<Value> = serde_json::from_str(&cleaned).ok();
    if parsed.is_none() {
        if let Some(m) = JSON_OBJECT_EXTRACT_RE.find(&cleaned) {
            parsed = serde_json::from_str(m.as_str()).ok();
        }
    }
    if parsed.is_none() {
        if let Some(m) = JSON_ARRAY_EXTRACT_RE.find(&cleaned) {
            parsed = serde_json::from_str(m.as_str()).ok();
        }
    }

    let arr = match parsed? {
        Value::Array(a) => a,
        Value::Object(mut obj) => {
            let candidate = obj
                .remove("translations")
                .or_else(|| obj.remove("items"))
                .or_else(|| obj.remove("lines"));
            match candidate {
                Some(Value::Array(a)) => a,
                _ => return None,
            }
        }
        _ => return None,
    };

    if arr.len() != expected_len {
        return None;
    }
    let mut out = Vec::with_capacity(expected_len);
    for v in arr {
        let s = v.as_str()?.trim();
        if s.is_empty() {
            if allow_empty {
                out.push(String::new());
                continue;
            }
            return None;
        }
        out.push(clean_translated_text(s));
    }
    Some(out)
}

pub fn parse_llm_json_array(raw_text: &str, expected_len: usize) -> Option<Vec<String>> {
    parse_llm_json_array_inner(raw_text, expected_len, false)
}

fn parse_llm_json_array_lenient(raw_text: &str, expected_len: usize) -> Option<Vec<String>> {
    parse_llm_json_array_inner(raw_text, expected_len, true)
}

fn is_cjk_lang(lang: &str) -> bool {
    let l = lang.to_ascii_lowercase();
    l.starts_with("ja") || l.starts_with("jp") || l.starts_with("zh") || l.starts_with("ko")
}

pub fn sanitize_and_validate_translation(
    raw: &str,
    source_lang: &str,
    target_lang: &str,
) -> Option<String> {
    let mut s = raw.trim().to_string();
    for _ in 0..3 {
        let prev = s.clone();
        s = LLM_LEADING_TAG_RE.replace(s.trim(), "").into_owned();
        s = LEAKED_ROLE_PREFIX_RE.replace(s.trim(), "").into_owned();
        s = strip_outer_quotes(&s).to_string();
        s = LEADING_STRAY_PUNCT_RE.replace(s.trim(), "").into_owned();
        if s == prev {
            break;
        }
    }
    let cleaned = clean_translated_text(&s);
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    for bad_tok in [
        "items=",
        "'role':",
        "\"role\":",
        "'role',",
        "\"role\",",
        "'glossary':",
        "\"glossary\":",
        "'speaker':",
        "\"speaker\":",
        "'dialogue':",
        "\"dialogue\":",
        "'dialogue',",
        "\"dialogue\",",
        "'history':",
        "\"history\":",
    ] {
        if lower.contains(bad_tok) {
            return None;
        }
    }
    if (is_cjk_lang(source_lang) || source_lang.eq_ignore_ascii_case("auto"))
        && !is_cjk_lang(target_lang)
    {
        let non_ws: Vec<char> = cleaned.chars().filter(|c| !c.is_whitespace()).collect();
        if !non_ws.is_empty() {
            let cjk_cnt = non_ws.iter().filter(|&&c| is_cjk_char(c)).count();
            if cjk_cnt >= 4 || (cjk_cnt as f64) / (non_ws.len() as f64) > 0.15 {
                return None;
            }
        }
    }
    Some(cleaned)
}

fn parse_cache_key_langs(key: &str) -> (&str, &str) {
    let mut parts = key.split(':');
    let mut first = parts.next().unwrap_or("");
    if first == "p" {
        let _profile = parts.next();
        first = parts.next().unwrap_or("");
    }
    if matches!(first, "openai" | "gemini" | "google") {
        let sl = parts.next().unwrap_or("");
        let tl = parts.next().unwrap_or("");
        (sl, tl)
    } else {
        let tl = parts.next().unwrap_or("");
        (first, tl)
    }
}

pub fn validate_llm_translations(
    out: &mut [String],
    source_lang: &str,
    target_lang: &str,
) -> bool {
    for item in out.iter_mut() {
        let Some(cleaned) = sanitize_and_validate_translation(item, source_lang, target_lang) else {
            return false;
        };
        *item = cleaned;
    }
    true
}

fn parse_google_response(val: &Value) -> Option<String> {
    if let Some(sentences) = val.get("sentences").and_then(|v| v.as_array()) {
        let joined: String = sentences
            .iter()
            .filter_map(|s| s.get("trans").and_then(|t| t.as_str()))
            .collect();
        let trimmed = joined.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(arr) = val.as_array() {
        if arr.iter().all(|v| v.is_string()) {
            let joined: String = arr.iter().filter_map(|v| v.as_str()).collect();
            let trimmed = joined.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(s) = arr.first().and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(inner) = arr.first().and_then(|v| v.as_array()) {
            let mut joined = String::new();
            for seg in inner {
                if let Some(s) = seg.as_str() {
                    joined.push_str(s);
                } else if let Some(s) = seg.as_array().and_then(|a| a.first()).and_then(|v| v.as_str()) {
                    joined.push_str(s);
                }
            }
            let trimmed = joined.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[derive(Clone)]
struct GlossaryCacheSnapshot {
    key: String,
    data: GlossaryData,
    flat: HashMap<String, String>,
}

struct CacheSaveState {
    dirty: bool,
    last_save: Option<Instant>,
}

fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((modified, meta.len()))
}

fn glossary_cache_key(profile: Option<&str>) -> String {
    let profile_trimmed = profile.map(str::trim).filter(|p| !p.is_empty());
    let base_path = default_glossary_path();
    let base_stamp = file_stamp(&base_path);
    let profile_path = profile_trimmed
        .filter(|p| !p.contains('/') && !p.contains('\\') && !p.contains(".."))
        .map(|p| {
            let file_name = if p.ends_with(".json") {
                p.to_string()
            } else {
                format!("{p}.json")
            };
            default_profiles_dir().join(file_name)
        });
    let profile_stamp = profile_path.as_ref().and_then(|p| file_stamp(p));
    format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}",
        profile_trimmed, base_path, base_stamp, profile_path, profile_stamp
    )
}

pub struct TranslatorService {
    cache: BoundedLruCache,
    glossary_cache: Mutex<Option<GlossaryCacheSnapshot>>,
    save_state: Mutex<CacheSaveState>,
    agent: ureq::Agent,
    cache_path: PathBuf,
    pub engine: Engine,
    pub api_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub profile: Option<String>,
}

impl TranslatorService {
    pub fn new(
        engine: Engine,
        api_url: Option<String>,
        model: Option<String>,
        api_key: Option<String>,
    ) -> Self {
        let read_timeout_secs = match engine {
            Engine::Google => 4,
            Engine::OpenAi | Engine::Gemini => 8,
        };
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(2))
            .timeout_read(Duration::from_secs(read_timeout_secs))
            .timeout_write(Duration::from_secs(2))
            .build();
        Self {
            cache: BoundedLruCache::new(2048),
            glossary_cache: Mutex::new(None),
            save_state: Mutex::new(CacheSaveState {
                dirty: false,
                last_save: None,
            }),
            agent,
            cache_path: default_cache_path(),
            engine,
            api_url,
            model,
            api_key,
            profile: None,
        }
    }

    pub fn with_profile(mut self, profile: Option<String>) -> Self {
        self.profile = profile;
        self
    }

    fn cached_glossary_snapshot(&self) -> GlossaryCacheSnapshot {
        let key = glossary_cache_key(self.profile.as_deref());
        if let Ok(guard) = self.glossary_cache.lock() {
            if let Some(snapshot) = guard.as_ref() {
                if snapshot.key == key {
                    return snapshot.clone();
                }
            }
        }
        let data = load_combined_glossary_data(None, self.profile.as_deref(), None);
        let flat = data.to_flat_map();
        let snapshot = GlossaryCacheSnapshot { key, data, flat };
        if let Ok(mut guard) = self.glossary_cache.lock() {
            *guard = Some(snapshot.clone());
        }
        snapshot
    }

    fn active_glossary(&self) -> HashMap<String, String> {
        self.cached_glossary_snapshot().flat
    }

    fn active_glossary_data(&self) -> GlossaryData {
        self.cached_glossary_snapshot().data
    }

    fn mark_cache_dirty(&self) {
        let mut state = match self.save_state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.dirty = true;
    }

    pub fn load_persistent_cache(&self) -> usize {
        let Ok(raw) = fs::read_to_string(&self.cache_path) else {
            return 0;
        };
        let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&raw) else {
            return 0;
        };
        let mut count = 0usize;
        let mut dropped_or_sanitized = false;
        for (k, v) in map {
            let (sl, tl) = parse_cache_key_langs(&k);
            if let Some(cleaned) = sanitize_and_validate_translation(&v, sl, tl) {
                if cleaned != v {
                    dropped_or_sanitized = true;
                }
                self.cache.set(k, cleaned);
                count += 1;
            } else {
                dropped_or_sanitized = true;
            }
        }
        if dropped_or_sanitized {
            self.mark_cache_dirty();
            self.save_persistent_cache();
        }
        count
    }

    pub fn save_persistent_cache(&self) {
        let mut state = match self.save_state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !state.dirty {
            return;
        }
        let now = Instant::now();
        if let Some(last) = state.last_save {
            if now.duration_since(last) < CACHE_SAVE_DEBOUNCE {
                return;
            }
        }
        state.dirty = false;
        state.last_save = Some(now);
        drop(state);
        self.write_persistent_cache();
    }

    pub fn flush_persistent_cache(&self) {
        let mut state = match self.save_state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !state.dirty {
            return;
        }
        state.dirty = false;
        state.last_save = Some(Instant::now());
        drop(state);
        self.write_persistent_cache();
    }

    fn write_persistent_cache(&self) {
        if let Some(parent) = self.cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let snapshot = self.cache.snapshot();
        let seq = CACHE_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .cache_path
            .with_extension(format!("tmp.{}.{seq}", std::process::id()));
        if let Ok(json) = serde_json::to_string(&snapshot) {
            if fs::write(&tmp, json).is_ok() {
                if fs::rename(&tmp, &self.cache_path).is_err() {
                    let _ = fs::remove_file(&tmp);
                }
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    fn cache_prefix(&self, engine: Engine) -> String {
        let eng = if engine == Engine::Google {
            String::new()
        } else {
            format!("{}:", engine.as_str())
        };
        match self
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(profile) => format!("p:{profile}:{eng}"),
            None => eng,
        }
    }

    fn store_translation(
        &self,
        engine: Engine,
        source_lang: &str,
        target_lang: &str,
        orig_txt: &str,
        trans_txt: &str,
        scene_sig: Option<&str>,
        ctx_key: Option<&str>,
    ) {
        let cleaned = orig_txt.trim();
        if cleaned.is_empty() || trans_txt.is_empty() {
            return;
        }
        let Some(valid_trans) = sanitize_and_validate_translation(trans_txt, source_lang, target_lang) else {
            return;
        };
        let prefix = self.cache_prefix(engine);
        if let Some(sig) = scene_sig {
            self.cache.set(
                format!("{prefix}{source_lang}:{target_lang}:ctx:{sig}:{cleaned}"),
                valid_trans.clone(),
            );
        }
        if let Some(ck) = ctx_key {
            self.cache.set(
                format!("{prefix}{source_lang}:{target_lang}:turn:{ck}:{cleaned}"),
                valid_trans.clone(),
            );
        }
        let norm = normalize_cache_text(cleaned);
        if prefix.is_empty() || norm.chars().count() > 12 {
            self.cache.set(
                format!("{prefix}{source_lang}:{target_lang}:{cleaned}"),
                valid_trans.clone(),
            );
            if norm.chars().count() >= 4 {
                self.cache.set(
                    format!("{prefix}{source_lang}:{target_lang}:norm:{norm}"),
                    valid_trans,
                );
            }
        }
        self.mark_cache_dirty();
    }

    fn store_speaker_translation(
        &self,
        engine: Engine,
        source_lang: &str,
        target_lang: &str,
        speaker_src: &str,
        trans_txt: &str,
    ) {
        let norm = compact_cjk_ws(&normalize_cache_text(speaker_src));
        if norm.is_empty() {
            return;
        }
        let Some(valid_trans) = sanitize_and_validate_translation(trans_txt, source_lang, target_lang) else {
            return;
        };
        let prefix = self.cache_prefix(engine);
        self.cache.set(
            format!("{prefix}{source_lang}:{target_lang}:speaker:{norm}"),
            valid_trans,
        );
        self.mark_cache_dirty();
    }

    fn lookup_speaker_cached(
        &self,
        engine: Engine,
        speaker_src: &str,
        source_lang: &str,
        target_lang: &str,
    ) -> Option<String> {
        let norm = compact_cjk_ws(&normalize_cache_text(speaker_src));
        if norm.is_empty() {
            return None;
        }
        let prefix = self.cache_prefix(engine);
        self.cache
            .get(&format!("{prefix}{source_lang}:{target_lang}:speaker:{norm}"))
            .and_then(|hit| sanitize_and_validate_translation(&hit, source_lang, target_lang))
    }

    fn lookup_cached(
        &self,
        engine: Engine,
        orig_txt: &str,
        source_lang: &str,
        target_lang: &str,
        scene_sig: Option<&str>,
        ctx_key: Option<&str>,
    ) -> Option<String> {
        let cleaned = orig_txt.trim();
        if cleaned.is_empty() {
            return None;
        }
        let prefix = self.cache_prefix(engine);
        if let Some(sig) = scene_sig {
            if let Some(hit) = self
                .cache
                .get(&format!("{prefix}{source_lang}:{target_lang}:ctx:{sig}:{cleaned}"))
                .and_then(|v| sanitize_and_validate_translation(&v, source_lang, target_lang))
            {
                return Some(hit);
            }
        }
        if let Some(ck) = ctx_key {
            if let Some(hit) = self
                .cache
                .get(&format!("{prefix}{source_lang}:{target_lang}:turn:{ck}:{cleaned}"))
                .and_then(|v| sanitize_and_validate_translation(&v, source_lang, target_lang))
            {
                return Some(hit);
            }
        }
        let norm = normalize_cache_text(cleaned);
        if !prefix.is_empty() && norm.chars().count() <= 12 {
            return None;
        }
        if let Some(hit) = self
            .cache
            .get(&format!("{prefix}{source_lang}:{target_lang}:{cleaned}"))
            .and_then(|v| sanitize_and_validate_translation(&v, source_lang, target_lang))
        {
            return Some(hit);
        }
        if norm.chars().count() >= 4 {
            return self
                .cache
                .get(&format!("{prefix}{source_lang}:{target_lang}:norm:{norm}"))
                .and_then(|v| sanitize_and_validate_translation(&v, source_lang, target_lang));
        }
        None
    }

    pub fn is_translation_cached(&self, text: &str, source_lang: &str, target_lang: &str) -> bool {
        if self
            .lookup_cached(self.engine, text, source_lang, target_lang, None, None)
            .is_some()
            || self
                .lookup_speaker_cached(self.engine, text, source_lang, target_lang)
                .is_some()
        {
            return true;
        }
        let active_glossary = self.active_glossary();
        pure_glossary_translation(text.trim(), source_lang, target_lang, &active_glossary)
            .is_some()
    }

    fn fast_google_request(&self, text: &str, source_lang: &str, target_lang: &str) -> Option<String> {
        // Primary: clients5 HTTPS
        let clients5 = self
            .agent
            .get("https://clients5.google.com/translate_a/t")
            .set("User-Agent", BROWSER_UA)
            .query("client", "dict-chrome-ex")
            .query("ie", "UTF-8")
            .query("oe", "UTF-8")
            .query("sl", source_lang)
            .query("tl", target_lang)
            .query("q", text)
            .call();

        if let Ok(resp) = clients5 {
            if let Ok(val) = resp.into_json::<Value>() {
                if let Some(parsed) = parse_google_response(&val) {
                    return Some(parsed);
                }
            }
        }

        // Failover: translate.googleapis.com HTTP
        let gtx = self
            .agent
            .get("http://translate.googleapis.com/translate_a/single")
            .set("User-Agent", BROWSER_UA)
            .query("client", "gtx")
            .query("ie", "UTF-8")
            .query("oe", "UTF-8")
            .query("dt", "t")
            .query("sl", source_lang)
            .query("tl", target_lang)
            .query("q", text)
            .call();

        if let Ok(resp) = gtx {
            if let Ok(val) = resp.into_json::<Value>() {
                return parse_google_response(&val);
            }
        }
        None
    }

    fn resolve_llm_config(&self) -> (String, String, String) {
        match self.engine {
            Engine::Gemini => {
                let model = self
                    .model
                    .clone()
                    .or_else(|| std::env::var("WAYTRANS_MODEL").ok().filter(|s| !s.is_empty()))
                    .unwrap_or_else(|| "gemini-2.5-flash-lite".to_string());
                let key = self
                    .api_key
                    .clone()
                    .or_else(|| std::env::var("WAYTRANS_API_KEY").ok().filter(|s| !s.is_empty()))
                    .or_else(|| std::env::var("GEMINI_API_KEY").ok().filter(|s| !s.is_empty()))
                    .or_else(|| std::env::var("GOOGLE_API_KEY").ok().filter(|s| !s.is_empty()))
                    .unwrap_or_default();
                (String::new(), model, key)
            }
            _ => {
                let url = self
                    .api_url
                    .clone()
                    .or_else(|| std::env::var("WAYTRANS_API_URL").ok().filter(|s| !s.is_empty()))
                    .unwrap_or_else(|| "http://127.0.0.1:11434/v1/chat/completions".to_string());
                let model = self
                    .model
                    .clone()
                    .or_else(|| std::env::var("WAYTRANS_MODEL").ok().filter(|s| !s.is_empty()))
                    .unwrap_or_else(|| "qwen2.5:3b".to_string());
                let key = self
                    .api_key
                    .clone()
                    .or_else(|| std::env::var("WAYTRANS_API_KEY").ok().filter(|s| !s.is_empty()))
                    .or_else(|| std::env::var("OPENAI_API_KEY").ok().filter(|s| !s.is_empty()))
                    .or_else(|| std::env::var("GROQ_API_KEY").ok().filter(|s| !s.is_empty()))
                    .or_else(|| std::env::var("OPENROUTER_API_KEY").ok().filter(|s| !s.is_empty()))
                    .unwrap_or_default();
                (url, model, key)
            }
        }
    }

    fn request_llm(&self, system_prompt: &str, user_payload: &str) -> Option<String> {
        let (url, model, key) = self.resolve_llm_config();
        match self.engine {
            Engine::Gemini => {
                if key.is_empty() {
                    return None;
                }
                let endpoint = format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
                );
                let body = serde_json::json!({
                    "system_instruction": { "parts": [{ "text": system_prompt }] },
                    "contents": [{ "role": "user", "parts": [{ "text": user_payload }] }],
                    "generationConfig": { "temperature": 0.1, "responseMimeType": "application/json" }
                });
                let resp = self
                    .agent
                    .post(&endpoint)
                    .query("key", &key)
                    .set("Content-Type", "application/json")
                    .send_json(body)
                    .ok()?;
                let val: Value = resp.into_json().ok()?;
                val.get("candidates")?
                    .get(0)?
                    .get("content")?
                    .get("parts")?
                    .get(0)?
                    .get("text")?
                    .as_str()
                    .map(|s| s.trim().to_string())
            }
            Engine::OpenAi => {
                let body = build_openai_chat_payload(&url, &model, system_prompt, user_payload);
                let mut req = self
                    .agent
                    .post(&url)
                    .set("Content-Type", "application/json");
                if !key.is_empty() {
                    req = req.set("Authorization", &format!("Bearer {key}"));
                }
                let resp = req.send_json(body).ok()?;
                let val: Value = resp.into_json().ok()?;
                val.get("choices")?
                    .get(0)?
                    .get("message")?
                    .get("content")?
                    .as_str()
                    .map(|s| s.trim().to_string())
            }
            Engine::Google => None,
        }
    }
}

impl Drop for TranslatorService {
    fn drop(&mut self) {
        self.flush_persistent_cache();
    }
}

pub fn build_llm_prompts(
    metas: &[BlockMeta],
    recent_history: &[&DialogueTurn],
    glossary_data: &GlossaryData,
    source_lang: &str,
    target_lang: &str,
) -> (String, String) {
    build_llm_prompts_with_context(
        metas,
        recent_history,
        glossary_data,
        None,
        source_lang,
        target_lang,
    )
}

pub fn build_llm_prompts_with_context(
    metas: &[BlockMeta],
    recent_history: &[&DialogueTurn],
    glossary_data: &GlossaryData,
    context_pack: Option<&ContextPack>,
    source_lang: &str,
    target_lang: &str,
) -> (String, String) {
    let mut corpus = String::new();
    for m in metas {
        corpus.push_str(&m.text);
        corpus.push(' ');
        corpus.push_str(&m.speaker);
        corpus.push(' ');
    }
    for h in recent_history {
        corpus.push_str(&h.source);
        corpus.push(' ');
        corpus.push_str(&h.speaker);
        corpus.push(' ');
    }

    let compact_corpus = compact_cjk_ws(&corpus);
    let matches_corpus = |k: &str| -> bool {
        if corpus.contains(k) || recent_history.iter().any(|h| h.speaker == k) {
            return true;
        }
        if k.chars().any(is_cjk_char) {
            let ck = compact_cjk_ws(k);
            if !ck.is_empty() && compact_corpus.contains(&ck) {
                return true;
            }
        }
        false
    };

    let mut glossary_lines: Vec<(String, String)> = Vec::new();
    for (k, entry) in &glossary_data.characters {
        if matches_corpus(k.as_str()) {
            let mut desc = entry.name.clone();
            match (&entry.pronouns, &entry.note) {
                (Some(p), Some(n)) => desc.push_str(&format!(" (pronouns: {p}; {n})")),
                (Some(p), None) => desc.push_str(&format!(" (pronouns: {p})")),
                (None, Some(n)) => desc.push_str(&format!(" ({n})")),
                (None, None) => {}
            }
            glossary_lines.push((k.clone(), desc));
        }
    }
    for (k, v) in &glossary_data.terms {
        if matches_corpus(k.as_str()) {
            glossary_lines.push((k.clone(), v.clone()));
        }
    }
    glossary_lines.sort_by(|a, b| a.0.cmp(&b.0));

    let system_prompt = format!(
        "You localize numbered {source_lang} visual novel and game lines into natural, idiomatic {target_lang} dialogue. \
         Use Glossary, Recent Dialogue, and any [Speaker] tag to resolve omitted pronouns (I, you, he, she, we, they). \
         Follow each character's listed pronouns strictly and preserve exact Glossary spellings. \
         Keep every Japanese/source character name faithfully romanized across dialogue, choices, prompts, and speaker nameplates (using Glossary if listed; never substitute or invent an unrelated name). \
         Translate casual spoken slang, stutters, sentence-ending particles, and idiomatic intensifiers by their real conversational meaning, never literally (for example, 一体 in questions means \"on earth\" / \"what in the world\", never \"one body\" or \"my body\"). \
         For player [choice] menu options with an omitted subject (such as 部屋で見てみる or まだ戻らない), translate them as concise first-person player actions or decisions (e.g. \"Check in my room\", \"Don't go back yet\"), never inventing an unrelated third-person subject like \"He hasn't come back yet\". \
         For [speaker name] entries, output only the faithful romanized character name (using Glossary if listed; never invent an unrelated name). \
         For [choice] entries, keep phrasing concise and parallel so it fits cleanly inside choice buttons. \
         For [thought] entries, render as natural inner thought/monologue without adding narration labels. \
         If a line contains a minor 1-character OCR glitch, infer the intended word from context rather than translating nonsense literally. \
         Return ONLY valid JSON of the form {{\"translations\": [\"...\"]}} with exactly {} translated strings. \
         Never include {source_lang} text, JSON keys, role labels, or explanations inside the strings. \
         Never prefix translations with the speaker's name or [Speaker] tag.",
        metas.len()
    );

    let mut user_prompt = String::new();
    if !glossary_lines.is_empty() {
        user_prompt.push_str("Glossary:\n");
        for (k, v) in glossary_lines {
            user_prompt.push_str(&format!("- {k} = {v}\n"));
        }
        user_prompt.push('\n');
    }
    if !recent_history.is_empty() {
        user_prompt.push_str("Recent Dialogue:\n");
        for h in recent_history {
            if h.speaker.is_empty() {
                user_prompt.push_str(&format!("- {} => {}\n", h.source, h.translation));
            } else {
                user_prompt.push_str(&format!(
                    "- [{}] {} => {}\n",
                    h.speaker, h.source, h.translation
                ));
            }
        }
        user_prompt.push('\n');
    }
    if let Some(pack) = context_pack {
        if !pack.term_locks.is_empty() {
            user_prompt.push_str("Term Locks:\n");
            for (src, tgt) in &pack.term_locks {
                user_prompt.push_str(&format!("- {} => {}\n", src, tgt));
            }
            user_prompt.push('\n');
        }
        if let Some(ref summary) = pack.summary {
            let trimmed = summary.trim();
            if !trimmed.is_empty() {
                user_prompt.push_str("Story Summary:\n");
                user_prompt.push_str(trimmed);
                user_prompt.push_str("\n\n");
            }
        }
    }
    let cjk_src = is_cjk_lang(source_lang);
    user_prompt.push_str(&format!("Lines to translate ({}):\n", metas.len()));
    for (idx, m) in metas.iter().enumerate() {
        let clean_line = if cjk_src {
            MULTI_NL_RE.replace_all(&m.text, "")
        } else {
            MULTI_NL_RE.replace_all(&m.text, " ")
        };
        let trimmed_line = clean_line.trim();
        let is_thought = m.role == "dialogue"
            && ((trimmed_line.starts_with('（') && trimmed_line.ends_with('）'))
                || (trimmed_line.starts_with('(') && trimmed_line.ends_with(')')));
        let mut prefix = String::new();
        if m.role == "speaker" {
            prefix.push_str("[speaker name] ");
        } else if m.role == "choice" {
            prefix.push_str("[choice] ");
        } else if m.role == "prompt" {
            prefix.push_str("[prompt] ");
        } else if is_thought {
            prefix.push_str("[thought] ");
        }
        if !m.speaker.is_empty() {
            prefix.push_str(&format!("[{}] ", m.speaker));
        }
        user_prompt.push_str(&format!("{}. {}{}\n", idx + 1, prefix, clean_line));
    }

    (system_prompt, user_prompt)
}

impl TranslatorService {
    pub fn translate_blocks_llm(
        &self,
        metas: &[BlockMeta],
        history: &[DialogueTurn],
        source_lang: &str,
        target_lang: &str,
    ) -> Option<Vec<String>> {
        self.translate_blocks_llm_with_context(metas, history, None, source_lang, target_lang)
    }

    fn translate_blocks_llm_with_context(
        &self,
        metas: &[BlockMeta],
        history: &[DialogueTurn],
        context_pack: Option<&ContextPack>,
        source_lang: &str,
        target_lang: &str,
    ) -> Option<Vec<String>> {
        if metas.is_empty() {
            return Some(Vec::new());
        }
        let visible: Vec<&str> = metas.iter().map(|m| m.text.as_str()).collect();
        let filtered_hist: Vec<&DialogueTurn> = history
            .iter()
            .filter(|h| !visible.contains(&h.source.as_str()))
            .collect();
        let start = filtered_hist.len().saturating_sub(8);
        let recent_history = &filtered_hist[start..];

        let glossary_data = self.glossary_data_with_context(context_pack);
        let (system_prompt, user_prompt) = build_llm_prompts_with_context(
            metas,
            recent_history,
            &glossary_data,
            context_pack,
            source_lang,
            target_lang,
        );

        let raw = self.request_llm(&system_prompt, &user_prompt)?;
        let mut parsed = parse_llm_json_array_lenient(&raw, metas.len())?;
        let mut invalid_indices = Vec::new();
        for (i, item) in parsed.iter_mut().enumerate() {
            match sanitize_and_validate_translation(item, source_lang, target_lang) {
                Some(cleaned) => *item = cleaned,
                None => {
                    *item = String::new();
                    invalid_indices.push(i);
                }
            }
        }
        if !invalid_indices.is_empty() {
            let texts: Vec<String> = invalid_indices
                .iter()
                .map(|&i| metas[i].text.clone())
                .collect();
            let fallback = self.batch_translate_texts(&texts, source_lang, target_lang);
            for (pos, &idx) in invalid_indices.iter().enumerate() {
                if let Some(translated) = fallback.get(pos) {
                    let cleaned = translated.trim().to_string();
                    if !cleaned.is_empty() {
                        parsed[idx] = cleaned;
                    }
                }
            }
        }
        Some(parsed)
    }

    fn glossary_data_with_context(&self, context_pack: Option<&ContextPack>) -> GlossaryData {
        let mut glossary_data = self.active_glossary_data();
        if let Some(pack) = context_pack {
            for card in &pack.speaker_cards {
                if card.romanized.trim().is_empty() {
                    continue;
                }
                let entry = CharacterEntry {
                    name: card.romanized.clone(),
                    pronouns: card.pronouns.clone(),
                    note: card.note.clone(),
                };
                if !card.canonical_jp.trim().is_empty() {
                    glossary_data
                        .characters
                        .entry(card.canonical_jp.clone())
                        .or_insert_with(|| entry.clone());
                }
                for alias in &card.aliases {
                    if !alias.trim().is_empty() {
                        glossary_data
                            .characters
                            .entry(alias.clone())
                            .or_insert_with(|| entry.clone());
                    }
                }
            }
            for (src, tgt) in &pack.term_locks {
                if !src.trim().is_empty() && !tgt.trim().is_empty() {
                    glossary_data
                        .terms
                        .entry(src.clone())
                        .or_insert_with(|| tgt.clone());
                }
            }
        }
        glossary_data
    }

    fn retry_locked_names_once(
        &self,
        meta: &BlockMeta,
        initial: &str,
        cards_hint: &str,
        source_lang: &str,
        target_lang: &str,
    ) -> String {
        let system_prompt = format!(
            "You are a localization proofreader. Rewrite the rejected {source_lang} line into {target_lang} using only the exact locked character names and term spellings from the locked context. Return ONLY valid JSON of the form {{\"translations\": [\"...\"]}} with exactly 1 translated string."
        );
        let user_prompt = format!(
            "Locked Context:\n{}\nOriginal Line:\n{}\nRejected Translation:\n{}\nLines to translate (1):\n1. {}\n",
            cards_hint.trim(),
            meta.text.trim(),
            initial.trim(),
            meta.text.trim()
        );
        let Some(raw) = self.request_llm(&system_prompt, &user_prompt) else {
            return initial.to_string();
        };
        let Some(mut parsed) = parse_llm_json_array_lenient(&raw, 1) else {
            return initial.to_string();
        };
        let Some(line) = parsed.pop() else {
            return initial.to_string();
        };
        sanitize_and_validate_translation(&line, source_lang, target_lang)
            .unwrap_or_else(|| initial.to_string())
    }

    pub fn translate_single(&self, text: &str, source_lang: &str, target_lang: &str) -> Result<String> {
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return Ok(String::new());
        }
        if source_lang.eq_ignore_ascii_case(target_lang) {
            return Ok(cleaned.to_string());
        }

        let active_glossary = self.active_glossary();
        if let Some(exact) =
            pure_glossary_translation(cleaned, source_lang, target_lang, &active_glossary)
        {
            return Ok(exact);
        }

        if self.engine != Engine::Google {
            if let Some(hit) = self.lookup_cached(self.engine, cleaned, source_lang, target_lang, None, None) {
                return Ok(hit);
            }
            let metas = [BlockMeta {
                index: 0,
                text: cleaned.to_string(),
                role: "dialogue",
                speaker: String::new(),
            }];
            if let Some(mut res) = self.translate_blocks_llm(&metas, &[], source_lang, target_lang) {
                if let Some(first) = res.pop() {
                    if !first.is_empty() {
                        self.store_translation(self.engine, source_lang, target_lang, cleaned, &first, None, None);
                        return Ok(first);
                    }
                }
            }
        }

        let prefix = self.cache_prefix(Engine::Google);
        if let Some(hit) = self
            .cache
            .get(&format!("{prefix}{source_lang}:{target_lang}:{cleaned}"))
        {
            return Ok(hit);
        }
        let prepared = prepare_for_google_mt(cleaned, source_lang, &active_glossary);
        if let Some(raw) = self.fast_google_request(&prepared, source_lang, target_lang) {
            let out = clean_translated_text(&raw);
            self.cache.set(
                format!("{prefix}{source_lang}:{target_lang}:{cleaned}"),
                out.clone(),
            );
            self.mark_cache_dirty();
            return Ok(out);
        }
        Err(WaytransError::Translation("all translation backends failed".into()))
    }

    pub fn batch_translate_texts(
        &self,
        texts: &[String],
        source_lang: &str,
        target_lang: &str,
    ) -> Vec<String> {
        if texts.is_empty() {
            return Vec::new();
        }
        let mut results = vec![String::new(); texts.len()];
        let mut missing_indices = Vec::new();
        let mut missing_texts = Vec::new();

        let active_glossary = self.active_glossary();
        let prefix = self.cache_prefix(Engine::Google);
        for (i, t) in texts.iter().enumerate() {
            let cleaned = t.trim();
            if cleaned.is_empty() {
                continue;
            }
            if source_lang.eq_ignore_ascii_case(target_lang) {
                results[i] = cleaned.to_string();
                continue;
            }
            if let Some(exact) =
                pure_glossary_translation(cleaned, source_lang, target_lang, &active_glossary)
            {
                results[i] = exact;
                continue;
            }
            if let Some(hit) = self
                .cache
                .get(&format!("{prefix}{source_lang}:{target_lang}:{cleaned}"))
            {
                results[i] = hit;
            } else {
                missing_indices.push(i);
                missing_texts.push(cleaned.to_string());
            }
        }

        if missing_texts.is_empty() {
            return results;
        }

        let prepared: Vec<String> = missing_texts
            .iter()
            .map(|t| prepare_for_google_mt(t, source_lang, &active_glossary))
            .collect();
        let payload = prepared.join(" ||| ");
        if let Some(raw) = self.fast_google_request(&payload, source_lang, target_lang) {
            let parts: Vec<String> = PIPE_SPLIT_RE
                .split(&raw)
                .map(clean_translated_text)
                .collect();
            let matched = parts.len().min(missing_texts.len());
            for i in 0..matched {
                if !parts[i].is_empty() {
                    let idx = missing_indices[i];
                    results[idx] = parts[i].clone();
                    self.cache.set(
                        format!("{prefix}{source_lang}:{target_lang}:{}", missing_texts[i]),
                        parts[i].clone(),
                    );
                    self.mark_cache_dirty();
                }
            }
            if matched < missing_texts.len() {
                for i in matched..missing_texts.len() {
                    let p = prepare_for_google_mt(
                        &missing_texts[i],
                        source_lang,
                        &active_glossary,
                    );
                    if let Some(single) = self.fast_google_request(&p, source_lang, target_lang) {
                        let cleaned = clean_translated_text(&single);
                        results[missing_indices[i]] = cleaned.clone();
                        self.cache.set(
                            format!("{prefix}{source_lang}:{target_lang}:{}", missing_texts[i]),
                            cleaned,
                        );
                        self.mark_cache_dirty();
                    }
                }
            }
        } else if missing_texts.len() > 1 {
            for (idx, orig) in missing_indices.iter().zip(missing_texts.iter()) {
                let p = prepare_for_google_mt(orig, source_lang, &active_glossary);
                if let Some(single) = self.fast_google_request(&p, source_lang, target_lang) {
                    let cleaned = clean_translated_text(&single);
                    results[*idx] = cleaned.clone();
                    self.cache
                        .set(format!("{prefix}{source_lang}:{target_lang}:{orig}"), cleaned);
                    self.mark_cache_dirty();
                }
            }
        }

        results
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_llm_batch_results(
        &self,
        metas: &[BlockMeta],
        out: Vec<String>,
        llm_results: &mut [String],
        llm_hit_glossary: &[bool],
        llm_hit_cache: &[bool],
        active_glossary: &HashMap<String, String>,
        source_lang: &str,
        target_lang: &str,
        scene_sig: &str,
        last_turn_key: &str,
        context_pack: Option<&ContextPack>,
        proved_speaker_slot: bool,
    ) {
        let profile = self.profile.as_deref().unwrap_or("");
        for (i, (m, mut tr)) in metas.iter().zip(out.into_iter()).enumerate() {
            if llm_hit_glossary[i] || llm_hit_cache[i] {
                continue;
            }
            if let Some(exact) =
                pure_glossary_translation(&m.text, source_lang, target_lang, active_glossary)
            {
                llm_results[i] = exact;
                continue;
            }
            if proved_speaker_slot && m.role == "speaker" {
                if let Some(pack) = context_pack {
                    tr = ground_proved_speaker_translation(&m.text, &tr, pack);
                }
            }
            if !tr.is_empty() {
                if m.role != "speaker" && !m.speaker.is_empty() {
                    tr = strip_leaked_speaker_prefix(
                        &m.text,
                        &tr,
                        &m.speaker,
                        active_glossary,
                        context_pack,
                    );
                }
                if !(proved_speaker_slot && m.role == "speaker") {
                    if let Some(pack) = context_pack {
                        let initial = tr.clone();
                        tr = validate_with_single_retry(&initial, pack, |hint| {
                            self.retry_locked_names_once(
                                m,
                                &initial,
                                hint,
                                source_lang,
                                target_lang,
                            )
                        });
                    }
                }
                let turn_ctx = Self::build_turn_cache_ctx(
                    self.engine,
                    source_lang,
                    target_lang,
                    profile,
                    m,
                    last_turn_key,
                    context_pack,
                );
                self.store_translation(
                    self.engine,
                    source_lang,
                    target_lang,
                    &m.text,
                    &tr,
                    Some(scene_sig),
                    Some(&turn_ctx),
                );
                if m.role == "speaker" {
                    self.store_speaker_translation(
                        self.engine,
                        source_lang,
                        target_lang,
                        &m.text,
                        &tr,
                    );
                }
                llm_results[i] = tr;
            }
        }
    }

    fn build_turn_cache_ctx(
        engine: Engine,
        source_lang: &str,
        target_lang: &str,
        profile: &str,
        meta: &BlockMeta,
        last_turn_key: &str,
        context_pack: Option<&ContextPack>,
    ) -> String {
        if let Some(pack) = context_pack {
            let speaker_target = if !meta.speaker.is_empty() {
                meta.speaker.as_str()
            } else if meta.role == "speaker" {
                meta.text.as_str()
            } else {
                ""
            };
            let target_compact = compact_jp(speaker_target);
            let speaker_id = if target_compact.is_empty() {
                None
            } else {
                pack.speaker_cards
                    .iter()
                    .find(|c| {
                        compact_jp(&c.canonical_jp) == target_compact
                            || c.aliases.iter().any(|a| compact_jp(a) == target_compact)
                    })
                    .map(|c| c.id)
            };
            build_context_cache_key(
                engine.as_str(),
                source_lang,
                target_lang,
                profile,
                speaker_id,
                pack.glossary_version,
                last_turn_key,
            )
        } else {
            format!("{}|{}", meta.speaker, last_turn_key)
        }
    }

    fn history_from_context_pack(pack: &ContextPack) -> Vec<DialogueTurn> {
        pack.cross_scene_turns
            .iter()
            .chain(pack.current_scene_turns.iter())
            .map(|t| DialogueTurn {
                speaker: t.speaker.clone().unwrap_or_default(),
                source: t.source.clone(),
                translation: t.translation.clone(),
            })
            .collect()
    }

    pub fn translate_contextual_blocks(
        &self,
        blocks: &[DialogueBlock],
        viewport_height: i32,
        dialogue_history: &[DialogueTurn],
        source_lang: &str,
        target_lang: &str,
    ) -> Vec<String> {
        self.translate_contextual_blocks_internal(
            blocks,
            None,
            None,
            dialogue_history,
            viewport_height,
            source_lang,
            target_lang,
            false,
        )
    }

    pub fn translate_contextual_blocks_with_context(
        &self,
        blocks: &[DialogueBlock],
        classified: Option<&[ClassifiedBlock]>,
        context_pack: Option<&ContextPack>,
        viewport_height: i32,
        source_lang: &str,
        target_lang: &str,
    ) -> Vec<String> {
        self.translate_contextual_blocks_with_context_and_slots(
            blocks,
            classified,
            context_pack,
            viewport_height,
            source_lang,
            target_lang,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn translate_contextual_blocks_with_context_and_slots(
        &self,
        blocks: &[DialogueBlock],
        classified: Option<&[ClassifiedBlock]>,
        context_pack: Option<&ContextPack>,
        viewport_height: i32,
        source_lang: &str,
        target_lang: &str,
        proved_speaker_slot: bool,
    ) -> Vec<String> {
        let pack_history = context_pack.map(Self::history_from_context_pack);
        let history = pack_history.as_deref().unwrap_or(&[]);
        self.translate_contextual_blocks_internal(
            blocks,
            classified,
            context_pack,
            history,
            viewport_height,
            source_lang,
            target_lang,
            proved_speaker_slot,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn translate_contextual_blocks_internal(
        &self,
        blocks: &[DialogueBlock],
        classified: Option<&[ClassifiedBlock]>,
        context_pack: Option<&ContextPack>,
        dialogue_history: &[DialogueTurn],
        viewport_height: i32,
        source_lang: &str,
        target_lang: &str,
        proved_speaker_slot: bool,
    ) -> Vec<String> {
        if blocks.is_empty() {
            return Vec::new();
        }
        let metas = match classified {
            Some(cb) if cb.len() == blocks.len() => block_metas_from_classified(cb),
            _ => detect_block_roles_and_speakers(blocks, viewport_height),
        };
        let scene_sig: String = metas
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>()
            .join("|");

        if self.engine != Engine::Google {
            let active_glossary = self.active_glossary();
            let profile = self.profile.as_deref().unwrap_or("");
            let last_turn_key = dialogue_history
                .last()
                .map(|t| format!("{}:{}", t.speaker, t.source))
                .unwrap_or_default();
            let mut llm_results = vec![String::new(); blocks.len()];
            let mut llm_hit_glossary = vec![false; blocks.len()];
            let mut llm_hit_cache = vec![false; blocks.len()];
            let mut missing_indices = Vec::new();
            for (i, m) in metas.iter().enumerate() {
                if m.text.is_empty() {
                    continue;
                }
                if let Some(exact) = pure_glossary_translation(
                    &m.text,
                    source_lang,
                    target_lang,
                    &active_glossary,
                ) {
                    llm_results[i] = exact;
                    llm_hit_glossary[i] = true;
                    continue;
                }
                let name_anchor_role = m.role == "speaker"
                    || (m.role == "prompt"
                        && !m.text.contains('\n')
                        && m.text.trim().chars().count() <= 12);
                if name_anchor_role {
                    if let Some(pack) = context_pack {
                        let min_fuzzy_chars = if m.role == "speaker" {
                            if proved_speaker_slot {
                                Some(2)
                            } else {
                                Some(3)
                            }
                        } else {
                            None
                        };
                        if let Some(card_name) =
                            match_speaker_card_name(&m.text, pack, min_fuzzy_chars)
                        {
                            llm_results[i] = card_name;
                            llm_hit_glossary[i] = true;
                            continue;
                        }
                    }
                    if let Some(hit) = self.lookup_speaker_cached(
                        self.engine,
                        &m.text,
                        source_lang,
                        target_lang,
                    ) {
                        llm_results[i] = hit;
                        llm_hit_cache[i] = true;
                        continue;
                    }
                }
                let turn_ctx = Self::build_turn_cache_ctx(
                    self.engine,
                    source_lang,
                    target_lang,
                    profile,
                    m,
                    &last_turn_key,
                    context_pack,
                );
                if let Some(hit) = self.lookup_cached(
                    self.engine,
                    &m.text,
                    source_lang,
                    target_lang,
                    Some(&scene_sig),
                    Some(&turn_ctx),
                ) {
                    llm_results[i] = hit;
                    llm_hit_cache[i] = true;
                } else {
                    missing_indices.push(i);
                }
            }
            if missing_indices.is_empty() {
                return llm_results;
            }
            let missing_metas: Vec<BlockMeta> = missing_indices
                .iter()
                .map(|&i| metas[i].clone())
                .collect();
            if let Some(out) = self.translate_blocks_llm_with_context(
                &missing_metas,
                dialogue_history,
                context_pack,
                source_lang,
                target_lang,
            ) {
                let mut out_full = vec![String::new(); metas.len()];
                for (pos, &orig_idx) in missing_indices.iter().enumerate() {
                    if let Some(line) = out.get(pos) {
                        out_full[orig_idx] = line.clone();
                    }
                }
                self.merge_llm_batch_results(
                    &metas,
                    out_full,
                    &mut llm_results,
                    &llm_hit_glossary,
                    &llm_hit_cache,
                    &active_glossary,
                    source_lang,
                    target_lang,
                    &scene_sig,
                    &last_turn_key,
                    context_pack,
                    proved_speaker_slot,
                );
                return llm_results;
            }
            debug!("LLM translation unavailable/failed; falling back to Google Translate");
        }

        if !source_lang.to_ascii_lowercase().starts_with("ja") {
            let texts: Vec<String> = blocks.iter().map(|b| b.combined_text.clone()).collect();
            return self.batch_translate_texts(&texts, source_lang, target_lang);
        }

        let mut prompt_indices = Vec::new();
        let mut choice_indices = Vec::new();
        for (i, m) in metas.iter().enumerate() {
            match m.role {
                "prompt" => prompt_indices.push(i),
                "choice" => choice_indices.push(i),
                _ => {}
            }
        }
        let has_choices_and_prompt = !prompt_indices.is_empty() && !choice_indices.is_empty();

        let active_glossary = self.active_glossary();
        let mut results = vec![String::new(); blocks.len()];
        let mut missing = false;
        for (i, b) in blocks.iter().enumerate() {
            let txt = b.combined_text.trim();
            if txt.is_empty() {
                continue;
            }
            let is_speaker = metas.get(i).map(|m| m.role == "speaker").unwrap_or(false);
            if let Some(exact) =
                pure_glossary_translation(txt, source_lang, target_lang, &active_glossary)
            {
                results[i] = exact;
            } else if is_speaker
                && self
                    .lookup_speaker_cached(self.engine, txt, source_lang, target_lang)
                    .is_some()
            {
                results[i] = self
                    .lookup_speaker_cached(self.engine, txt, source_lang, target_lang)
                    .unwrap();
            } else if is_speaker
                && self
                    .lookup_speaker_cached(Engine::Google, txt, source_lang, target_lang)
                    .is_some()
            {
                results[i] = self
                    .lookup_speaker_cached(Engine::Google, txt, source_lang, target_lang)
                    .unwrap();
            } else if let Some(hit) = self.lookup_cached(
                Engine::Google,
                txt,
                source_lang,
                target_lang,
                Some(&scene_sig),
                None,
            ) {
                results[i] = hit;
            } else {
                missing = true;
            }
        }
        if !missing {
            return results;
        }

        let collapse_nl = |s: &str| -> String {
            if source_lang.to_ascii_lowercase().starts_with("ja")
                || source_lang.to_ascii_lowercase().starts_with("zh")
                || source_lang.to_ascii_lowercase().starts_with("ko")
            {
                MULTI_NL_RE.replace_all(s, "").into_owned()
            } else {
                MULTI_NL_RE.replace_all(s, " ").into_owned()
            }
        };

        let visible: Vec<&str> = blocks.iter().map(|b| b.combined_text.trim()).collect();
        let hist_candidates: Vec<String> = dialogue_history
            .iter()
            .map(|h| h.source.trim().to_string())
            .filter(|s| !s.is_empty() && !visible.contains(&s.as_str()))
            .collect();
        let hist_start = hist_candidates.len().saturating_sub(2);
        let hist_tail = &hist_candidates[hist_start..];

        let mut script_lines = Vec::new();
        let mut line_to_block_idx: Vec<Option<usize>> = Vec::new();
        for (idx, h_text) in hist_tail.iter().enumerate() {
            let c = collapse_nl(h_text);
            script_lines.push(format!(
                "文脈{}：{}",
                idx + 1,
                prepare_for_google_mt(&c, source_lang, &active_glossary)
            ));
            line_to_block_idx.push(None);
        }

        if has_choices_and_prompt {
            for (p_num, &blk_i) in prompt_indices.iter().enumerate() {
                let raw_t = prepare_for_google_mt(
                    &collapse_nl(blocks[blk_i].combined_text.trim()),
                    source_lang,
                    &active_glossary,
                );
                let label = if prompt_indices.len() == 1 {
                    "質問".to_string()
                } else {
                    format!("質問{}", p_num + 1)
                };
                script_lines.push(format!("{label}：{raw_t}"));
                line_to_block_idx.push(Some(blk_i));
            }
            for (c_num, &blk_i) in choice_indices.iter().enumerate() {
                let raw_t = prepare_for_google_mt(
                    &collapse_nl(blocks[blk_i].combined_text.trim()),
                    source_lang,
                    &active_glossary,
                );
                script_lines.push(format!("選択肢{}：{raw_t}", c_num + 1));
                line_to_block_idx.push(Some(blk_i));
            }
        } else if blocks.len() == 1 && hist_tail.is_empty() {
            let raw_t = prepare_for_google_mt(
                &collapse_nl(blocks[0].combined_text.trim()),
                source_lang,
                &active_glossary,
            );
            script_lines.push(raw_t);
            line_to_block_idx.push(Some(0));
        } else {
            let mut dialogue_num = 0usize;
            for (blk_i, b) in blocks.iter().enumerate() {
                let raw_t = prepare_for_google_mt(
                    &collapse_nl(b.combined_text.trim()),
                    source_lang,
                    &active_glossary,
                );
                if metas.get(blk_i).map(|m| m.role == "speaker").unwrap_or(false) {
                    script_lines.push(format!("話者：{raw_t}"));
                } else {
                    dialogue_num += 1;
                    script_lines.push(format!("台詞{dialogue_num}：{raw_t}"));
                }
                line_to_block_idx.push(Some(blk_i));
            }
        }

        let payload = script_lines.join("\n");
        let raw_out = self.fast_google_request(&payload, source_lang, target_lang);
        if let Some(ref raw) = raw_out {
            if blocks.len() == 1 && hist_tail.is_empty() && !has_choices_and_prompt {
                if results[0].is_empty() {
                    let cleaned = clean_translated_text(strip_outer_quotes(raw));
                    let orig = blocks[0].combined_text.trim();
                    results[0] = cleaned.clone();
                    self.store_translation(
                        Engine::Google,
                        source_lang,
                        target_lang,
                        orig,
                        &cleaned,
                        Some(&scene_sig),
                        None,
                    );
                }
                return results;
            }

            let out_lines: Vec<&str> = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            if out_lines.len() == script_lines.len() {
                for (blk_opt, out_line) in line_to_block_idx.iter().zip(out_lines.iter()) {
                    let Some(blk_i) = blk_opt else {
                        continue;
                    };
                    if !results[*blk_i].is_empty() {
                        continue;
                    }
                    let stripped_prefix = CONTEXT_PREFIX_RE.replace(out_line, "");
                    let cleaned = clean_translated_text(strip_outer_quotes(stripped_prefix.as_ref()));
                    results[*blk_i] = cleaned.clone();
                    let orig = blocks[*blk_i].combined_text.trim();
                    self.store_translation(
                        Engine::Google,
                        source_lang,
                        target_lang,
                        orig,
                        &cleaned,
                        Some(&scene_sig),
                        None,
                    );
                    if metas.get(*blk_i).map(|m| m.role == "speaker").unwrap_or(false) {
                        self.store_speaker_translation(
                            Engine::Google,
                            source_lang,
                            target_lang,
                            orig,
                            &cleaned,
                        );
                    }
                }
                return results;
            }
        }

        let missing_idxs: Vec<usize> = results
            .iter()
            .enumerate()
            .filter(|(i, r)| r.is_empty() && !blocks[*i].combined_text.trim().is_empty())
            .map(|(i, _)| i)
            .collect();
        if !missing_idxs.is_empty() {
            let texts: Vec<String> = missing_idxs
                .iter()
                .map(|&i| blocks[i].combined_text.clone())
                .collect();
            let fallback = self.batch_translate_texts(&texts, source_lang, target_lang);
            for (idx, tr) in missing_idxs.into_iter().zip(fallback.into_iter()) {
                results[idx] = tr;
            }
        }
        results
    }
}

fn char_levenshtein_leq_one(a: &str, b: &str) -> bool {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (al, bl) = (ac.len(), bc.len());
    if al == 0 || bl == 0 {
        return false;
    }
    if ac == bc {
        return true;
    }
    if al.max(bl) < 2 || al.abs_diff(bl) > 1 {
        return false;
    }
    if al == bl {
        return ac.iter().zip(bc.iter()).filter(|(x, y)| x != y).count() <= 1;
    }
    let (short, long) = if al < bl { (&ac, &bc) } else { (&bc, &ac) };
    let (mut i, mut j, mut diffs) = (0usize, 0usize, 0usize);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
        } else {
            diffs += 1;
            if diffs > 1 {
                return false;
            }
            j += 1;
        }
    }
    true
}

fn match_speaker_card_name(
    source_jp: &str,
    pack: &ContextPack,
    min_fuzzy_chars: Option<usize>,
) -> Option<String> {
    let target = compact_jp(source_jp);
    if target.is_empty() {
        return None;
    }
    for card in &pack.speaker_cards {
        if card.romanized.trim().is_empty() {
            continue;
        }
        if compact_jp(&card.canonical_jp) == target
            || card.aliases.iter().any(|a| compact_jp(a) == target)
        {
            return Some(card.romanized.clone());
        }
    }
    let min_chars = min_fuzzy_chars?;
    if target.chars().count() < min_chars {
        return None;
    }
    for card in &pack.speaker_cards {
        if card.romanized.trim().is_empty() {
            continue;
        }
        let canon = compact_jp(&card.canonical_jp);
        if canon.chars().count() >= min_chars && char_levenshtein_leq_one(&canon, &target) {
            return Some(card.romanized.clone());
        }
        if card.aliases.iter().any(|a| {
            let alias = compact_jp(a);
            alias.chars().count() >= min_chars && char_levenshtein_leq_one(&alias, &target)
        }) {
            return Some(card.romanized.clone());
        }
    }
    None
}

fn strip_leaked_speaker_prefix(
    source_jp: &str,
    translation: &str,
    speaker_jp: &str,
    active_glossary: &HashMap<String, String>,
    context_pack: Option<&ContextPack>,
) -> String {
    let trimmed_speaker = speaker_jp.trim();
    if trimmed_speaker.is_empty() {
        return translation.to_string();
    }
    let compact_speaker = compact_jp(trimmed_speaker);
    if !compact_speaker.is_empty() && compact_jp(source_jp).contains(&compact_speaker) {
        return translation.to_string();
    }
    let mut candidates = Vec::new();
    if let Some(pack) = context_pack {
        if let Some(card_name) = match_speaker_card_name(trimmed_speaker, pack, Some(2)) {
            candidates.push(card_name);
        }
    }
    if let Some(gloss_name) =
        pure_glossary_translation(trimmed_speaker, "ja", "en", active_glossary)
    {
        if !candidates
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&gloss_name))
        {
            candidates.push(gloss_name);
        }
    }
    let trimmed = translation.trim();
    let lower = trimmed.to_ascii_lowercase();
    for name in candidates {
        let name_trimmed = name.trim();
        if name_trimmed.is_empty() {
            continue;
        }
        let name_lower = name_trimmed.to_ascii_lowercase();
        if !lower.starts_with(&name_lower) {
            continue;
        }
        let rest = &trimmed[name_trimmed.len()..];
        let stripped = if let Some(after) = rest
            .strip_prefix(':')
            .or_else(|| rest.strip_prefix('：'))
            .or_else(|| rest.strip_prefix('-'))
        {
            after.trim_start()
        } else if rest.starts_with(char::is_whitespace) {
            rest.trim_start()
        } else {
            continue;
        };
        if !stripped.is_empty() {
            return stripped.to_string();
        }
    }
    translation.to_string()
}

pub fn ground_proved_speaker_translation(
    source_jp: &str,
    candidate_tr: &str,
    pack: &ContextPack,
) -> String {
    if let Some(card_name) = match_speaker_card_name(source_jp, pack, Some(2)) {
        return card_name;
    }
    let trimmed = candidate_tr.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let cand_lower = trimmed.to_ascii_lowercase();
    let is_known_character = pack
        .speaker_cards
        .iter()
        .any(|c| !c.romanized.trim().is_empty() && c.romanized.trim().to_ascii_lowercase() == cand_lower);
    if is_known_character {
        return trimmed.to_string();
    }
    if pack
        .term_locks
        .iter()
        .any(|(_, tgt)| tgt.trim().to_ascii_lowercase() == cand_lower)
    {
        return String::new();
    }
    if cand_lower.len() >= 4 {
        let from_recent_topic = pack
            .current_scene_turns
            .iter()
            .chain(pack.cross_scene_turns.iter())
            .any(|t| {
                let is_turn_speaker = t
                    .speaker
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase() == cand_lower)
                    .unwrap_or(false);
                !is_turn_speaker && t.translation.to_ascii_lowercase().contains(&cand_lower)
            });
        if from_recent_topic {
            return String::new();
        }
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    struct MockLlmServer {
        url: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockLlmServer {
        fn start(responses: Vec<String>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock llm");
            listener
                .set_nonblocking(true)
                .expect("set mock llm listener nonblocking");
            let url = format!(
                "http://{}/v1/chat/completions",
                listener.local_addr().expect("mock llm addr")
            );
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let requests_thread = Arc::clone(&requests);
            let stop_thread = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                let mut served = 0usize;
                while !stop_thread.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut raw = Vec::new();
                            let mut buf = [0u8; 4096];
                            let mut header_end = None;
                            let mut content_len = 0usize;
                            loop {
                                let n = match stream.read(&mut buf) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => n,
                                };
                                raw.extend_from_slice(&buf[..n]);
                                if header_end.is_none() {
                                    if let Some(pos) =
                                        raw.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_end = Some(pos + 4);
                                        let headers = String::from_utf8_lossy(&raw[..pos]);
                                        for line in headers.lines() {
                                            if let Some((k, v)) = line.split_once(':') {
                                                if k.trim()
                                                    .eq_ignore_ascii_case("content-length")
                                                {
                                                    content_len =
                                                        v.trim().parse().unwrap_or(0);
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(he) = header_end {
                                    if raw.len() >= he + content_len {
                                        break;
                                    }
                                }
                            }
                            let req_text = String::from_utf8_lossy(&raw).into_owned();
                            let body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
                            let user_msg = serde_json::from_str::<Value>(body)
                                .ok()
                                .and_then(|v| {
                                    v.get("messages")
                                        .and_then(|m| m.as_array())
                                        .and_then(|arr| arr.last())
                                        .and_then(|m| m.get("content"))
                                        .and_then(|c| c.as_str())
                                        .map(str::to_string)
                                })
                                .unwrap_or_else(|| body.to_string());
                            requests_thread.lock().unwrap().push(user_msg);
                            let content = responses
                                .get(served)
                                .cloned()
                                .unwrap_or_else(|| "[]".to_string());
                            served += 1;
                            let payload = serde_json::json!({
                                "choices": [{ "message": { "content": content } }]
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                payload.len(),
                                payload
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url,
                requests,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockLlmServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn test_block(text: &str, top: i32) -> DialogueBlock {
        DialogueBlock {
            lines: Vec::new(),
            left: 85,
            top,
            right: 760,
            bottom: top + 50,
            combined_text: text.to_string(),
            avg_line_height: 50,
        }
    }

    fn test_meta(index: usize, text: &str) -> BlockMeta {
        BlockMeta {
            index,
            text: text.to_string(),
            role: "dialogue",
            speaker: String::new(),
        }
    }

    #[test]
    fn partial_cache_hit_sends_only_uncached_lines_to_llm() {
        let cached_a = "これはキャッシュ済みの最初の長い台詞です";
        let cached_b = "これはキャッシュ済みの二番目の長い台詞です";
        let fresh = "これはまだキャッシュされていない新しい台詞です";
        let server = MockLlmServer::start(vec![
            r#"{"translations":["Fresh third line"]}"#.to_string(),
        ]);
        let svc = TranslatorService::new(
            Engine::OpenAi,
            Some(server.url.clone()),
            Some("mock-model".to_string()),
            None,
        );
        let scene_sig = format!("{}|{}|{}", cached_a, cached_b, fresh);
        svc.store_translation(
            Engine::OpenAi,
            "ja",
            "en",
            cached_a,
            "Cached first line",
            Some(&scene_sig),
            None,
        );
        svc.store_translation(
            Engine::OpenAi,
            "ja",
            "en",
            cached_b,
            "Cached second line",
            Some(&scene_sig),
            None,
        );

        let blocks = vec![
            test_block(cached_a, 700),
            test_block(cached_b, 760),
            test_block(fresh, 820),
        ];
        let out = svc.translate_contextual_blocks(&blocks, 1080, &[], "ja", "en");
        assert_eq!(
            out,
            vec!["Cached first line", "Cached second line", "Fresh third line"]
        );
        let prompts = server.requests.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("Lines to translate (1):"));
        assert!(prompts[0].contains(fresh));
        assert!(!prompts[0].contains(cached_a));
        assert!(!prompts[0].contains(cached_b));
    }

    #[test]
    fn per_line_cjk_leak_falls_back_only_for_invalid_line_in_batch() {
        let line1 = "これは最初の正常な台詞です";
        let line2 = "これは二番目の台詞で文字化けします";
        let line3 = "これは三番目の正常な台詞です";
        let leaked = ["First line is fine", "こんにちは世界", "Third line is fine"];
        let server = MockLlmServer::start(vec![serde_json::json!(leaked).to_string()]);
        let svc = TranslatorService::new(
            Engine::OpenAi,
            Some(server.url.clone()),
            Some("mock-model".to_string()),
            None,
        );
        svc.store_translation(
            Engine::Google,
            "ja",
            "en",
            line2,
            "Second line recovered fallback",
            None,
            None,
        );
        let metas = vec![
            test_meta(0, line1),
            test_meta(1, line2),
            test_meta(2, line3),
        ];
        let out = svc
            .translate_blocks_llm(&metas, &[], "ja", "en")
            .expect("llm batch translation");
        assert_eq!(
            out,
            vec![
                "First line is fine",
                "Second line recovered fallback",
                "Third line is fine"
            ]
        );
        let prompts = server.requests.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("Lines to translate (3):"));
    }

    #[test]
    fn context_pack_prompt_sections_include_term_locks_and_story_summary() {
        let pack = ContextPack {
            glossary_version: 3,
            speaker_cards: Vec::new(),
            term_locks: vec![("マヨナカテレビ".to_string(), "Mayonaka TV".to_string())],
            current_scene_turns: Vec::new(),
            cross_scene_turns: Vec::new(),
            summary: Some("Yosuke and Chie investigate the Midnight Channel.".to_string()),
        };
        let metas = vec![test_meta(0, "マヨナカテレビを見てみようか")];
        let (_, user) = build_llm_prompts_with_context(
            &metas,
            &[],
            &GlossaryData::default(),
            Some(&pack),
            "ja",
            "en",
        );
        assert!(user.contains("Term Locks:\n- マヨナカテレビ => Mayonaka TV\n"));
        assert!(user.contains(
            "Story Summary:\nYosuke and Chie investigate the Midnight Channel.\n\n"
        ));
        assert!(user.contains("Lines to translate (1):"));
    }

    #[test]
    fn drifted_locked_name_triggers_single_retry_in_translator() {
        let server = MockLlmServer::start(vec![
            r#"{"translations":["Yousuke Hanamura is here."]}"#.to_string(),
            r#"{"translations":["Yosuke Hanamura is standing right there."]}"#.to_string(),
            r#"{"translations":["SHOULD NOT BE REQUESTED"]}"#.to_string(),
        ]);
        let svc = TranslatorService::new(
            Engine::OpenAi,
            Some(server.url.clone()),
            Some("mock-model".to_string()),
            None,
        );
        let pack = ContextPack {
            glossary_version: 1,
            speaker_cards: vec![crate::context::CharacterCard {
                id: crate::context::CharacterId(1),
                canonical_jp: "花村陽介".to_string(),
                aliases: Vec::new(),
                romanized: "Yosuke Hanamura".to_string(),
                pronouns: None,
                note: None,
                lines_spoken: 1,
            }],
            term_locks: Vec::new(),
            current_scene_turns: Vec::new(),
            cross_scene_turns: Vec::new(),
            summary: None,
        };
        let block = test_block("彼はここにいる。", 700);
        let out = svc.translate_contextual_blocks_with_context(
            &[block],
            None,
            Some(&pack),
            1080,
            "ja",
            "en",
        );
        assert_eq!(out, vec!["Yosuke Hanamura is standing right there."]);
        let prompts = server.requests.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains("Locked Context:"));
        assert!(prompts[1].contains("Yosuke Hanamura"));
    }

    #[test]
    fn proved_speaker_slot_grounding_blocks_context_topic_hallucination_and_prefers_ed1_card() {
        use crate::context::{CharacterCard, CharacterId, Role, TurnRecord};

        let pack = ContextPack {
            glossary_version: 1,
            speaker_cards: vec![CharacterCard {
                id: CharacterId(1),
                canonical_jp: "陽介".to_string(),
                aliases: vec!["花村陽介".to_string()],
                romanized: "Yosuke".to_string(),
                pronouns: Some("he/him".to_string()),
                note: None,
                lines_spoken: 12,
            }],
            term_locks: vec![("マヨナカテレビ".to_string(), "Mayonaka TV".to_string())],
            current_scene_turns: vec![TurnRecord {
                scene_gen: 1,
                speaker: Some("Yosuke".to_string()),
                role: Role::Dialogue,
                source: "マヨナカテレビの話、聞いたか？".to_string(),
                translation: "Did you hear about the Mayonaka TV rumor?".to_string(),
            }],
            cross_scene_turns: Vec::new(),
            summary: None,
        };

        assert_eq!(
            ground_proved_speaker_translation("ノイズ", "Mayonaka TV", &pack),
            ""
        );
        assert_eq!(
            ground_proved_speaker_translation("陽个", "Mayonaka TV", &pack),
            "Yosuke"
        );
        assert_eq!(
            ground_proved_speaker_translation("謎の男", "Mysterious Man", &pack),
            "Mysterious Man"
        );
    }

    #[test]
    fn parses_llm_json_variants() {
        assert_eq!(
            parse_llm_json_array(r#"["Hello", "World"]"#, 2).unwrap(),
            vec!["Hello", "World"]
        );
        assert_eq!(
            parse_llm_json_array("```json\n[\"He left.\", \"Did she?\"]\n```", 2).unwrap(),
            vec!["He left.", "Did she?"]
        );
        assert_eq!(
            parse_llm_json_array(r#"{"translations": ["One"]}"#, 1).unwrap(),
            vec!["One"]
        );
        assert!(parse_llm_json_array(r#"["Only one"]"#, 2).is_none());
    }

    #[test]
    fn detects_speaker_and_attaches_to_dialogue() {
        let blocks = vec![
            DialogueBlock {
                lines: Vec::new(),
                left: 80,
                top: 700,
                right: 280,
                bottom: 745,
                combined_text: "花村陽介".into(),
                avg_line_height: 45,
            },
            DialogueBlock {
                lines: Vec::new(),
                left: 85,
                top: 770,
                right: 680,
                bottom: 825,
                combined_text: "明日、ジュネスに来いよ".into(),
                avg_line_height: 55,
            },
        ];
        let metas = detect_block_roles_and_speakers(&blocks, 1080);
        assert_eq!(metas[0].role, "speaker");
        assert_eq!(metas[1].speaker, "花村陽介");
    }

    #[test]
    fn hesitant_question_and_glossary() {
        let mut glossary = HashMap::new();
        glossary.insert("マヨナカテレビ".into(), "the Midnight Channel".into());
        let p = prepare_source_text_with_glossary("マヨナカテレビを見てみようか・・・", "ja", &glossary);
        assert_eq!(p, "the Midnight Channelを見てみようか？...");
        assert_eq!(
            clean_translated_text("Shall we watch the the Midnight Channel? ..."),
            "Shall we watch the Midnight Channel?..."
        );
    }

    #[test]
    fn loads_glossary_profile_without_hardcoded_terms() {
        let bare = prepare_source_text("マヨナカテレビ", "ja", "en");
        assert_eq!(bare, "マヨナカテレビ");

        let dir = std::env::temp_dir().join(format!("waytrans-profile-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let base_path = dir.join("glossary.json");
        let profile_path = dir.join("p4g.json");
        fs::write(&base_path, r#"{"terms":{"ジュネス":"Junes"}}"#).unwrap();
        fs::write(
            &profile_path,
            r#"{"characters":{"花村陽介":"Yosuke Hanamura"},"terms":{"マヨナカテレビ":"the Midnight Channel"}}"#,
        )
        .unwrap();

        let combined = load_combined_glossary(Some(&base_path), Some("p4g"), Some(&dir));
        assert_eq!(combined.get("ジュネス").map(String::as_str), Some("Junes"));
        assert_eq!(
            combined.get("花村陽介").map(String::as_str),
            Some("Yosuke Hanamura")
        );
        assert_eq!(
            combined.get("マヨナカテレビ").map(String::as_str),
            Some("the Midnight Channel")
        );
        assert!(load_glossary_profile("../escape", Some(&dir)).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_leaked_metadata_and_untranslated_cjk_echoes() {
        let mut leaked = vec!["items=[['role','dialogue','text','マヨナカテレビ']]".to_string()];
        assert!(!validate_llm_translations(&mut leaked, "ja", "en"));

        let mut cjk_echo = vec!["マヨナカテレビを見てみようか".to_string()];
        assert!(!validate_llm_translations(&mut cjk_echo, "ja", "en"));

        let mut ok = vec!["1. [Yosuke] \"Should we watch the Midnight Channel?...\"".to_string()];
        assert!(validate_llm_translations(&mut ok, "ja", "en"));
        assert_eq!(ok[0], "Should we watch the Midnight Channel?...");
    }

    #[test]
    fn loads_structured_character_pronouns_and_matches_window_profile() {
        let dir = std::env::temp_dir().join(format!("waytrans-winprof-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("persona4.json"),
            r#"{
              "window_match": ["Persona 4 Golden", "steam_app_1113000"],
              "characters": {
                "花村陽介": {"name": "Yosuke Hanamura", "pronouns": "he/him"},
                "天城": {"name": "Yukiko Amagi", "pronouns": "she/her", "note": "female classmate"}
              }
            }"#,
        )
        .unwrap();

        assert_eq!(
            find_profile_for_window("Persona 4 Golden", "steam_app_1113000", Some(&dir)).as_deref(),
            Some("persona4")
        );
        assert!(find_profile_for_window("Firefox", "firefox", Some(&dir)).is_none());

        let data = load_glossary_profile_data("persona4", Some(&dir));
        let metas = vec![BlockMeta {
            index: 0,
            text: "天城だよな！".into(),
            role: "dialogue",
            speaker: "花村陽介".into(),
        }];
        let (sys, usr) = build_llm_prompts(&metas, &[], &data, "ja", "en");
        assert!(sys.contains("listed pronouns strictly"));
        assert!(usr.contains("天城 = Yukiko Amagi (pronouns: she/her; female classmate)"));
        assert!(usr.contains("花村陽介 = Yosuke Hanamura (pronouns: he/him)"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_matches_p4g_builtin_profile_resolves_names_and_guards_ittai_idiom() {
        let empty_dir = std::env::temp_dir().join(format!(
            "waytrans-empty-prof-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&empty_dir);

        assert_eq!(
            find_profile_for_window(
                "ペルソナ4 ザ・ゴールデン [REV: 4519]  61fps, (1.00)",
                "steam_app_1113000",
                Some(&empty_dir)
            )
            .as_deref(),
            Some("persona4")
        );
        let windows = vec![
            ("Google Gemini — Mozilla Firefox".into(), "firefox".into()),
            (
                "ペルソナ4 ザ・ゴールデン [REV: 4519]".into(),
                "steam_app_1113000".into(),
            ),
        ];
        assert_eq!(
            find_profile_for_windows(&windows, Some(&empty_dir)).as_deref(),
            Some("persona4")
        );

        let data = load_glossary_profile_data("persona4", Some(&empty_dir));
        let flat = data.to_flat_map();
        assert_eq!(
            pure_glossary_translation("花村 陽介", "ja", "en", &flat).as_deref(),
            Some("Yosuke Hanamura")
        );
        assert!(apply_glossary("雪子に連絡を", &flat).contains("Yukiko"));
        assert!(apply_glossary("千枝に連絡を", &flat).contains("Chie"));
        assert!(apply_glossary("菜々子だけだ。", &flat).contains("Nanako"));

        let metas = vec![
            BlockMeta {
                index: 0,
                text: "雪子に連絡を".into(),
                role: "choice".into(),
                speaker: String::new(),
            },
            BlockMeta {
                index: 1,
                text: "千枝に連絡を".into(),
                role: "choice".into(),
                speaker: String::new(),
            },
            BlockMeta {
                index: 2,
                text: "菜々子だけだ。".into(),
                role: "dialogue".into(),
                speaker: String::new(),
            },
            BlockMeta {
                index: 3,
                text: "どうなってんだ一体…？".into(),
                role: "dialogue".into(),
                speaker: "花村 陽介".into(),
            },
        ];
        let (sys, usr) = build_llm_prompts(&metas, &[], &data, "ja", "en");
        assert!(sys.contains("一体"), "system prompt must guard 一体 idiom");
        assert!(
            sys.contains("never substitute or invent an unrelated name"),
            "system prompt must forbid name hallucination across dialogue/choices"
        );
        assert!(usr.contains("雪子 = Yukiko (pronouns: she/her)"));
        assert!(usr.contains("千枝 = Chie (pronouns: she/her)"));
        assert!(usr.contains("菜々子 = Nanako (pronouns: she/her; young cousin)"));
        assert!(usr.contains("花村陽介 = Yosuke Hanamura (pronouns: he/him)"));

        let _ = fs::remove_dir_all(&empty_dir);
    }

    #[test]
    fn picks_best_installed_ollama_model() {
        let installed = vec!["qwen2.5:3b".to_string(), "qwen2.5:7b".to_string()];
        assert_eq!(
            pick_best_ollama_model(&installed, None).as_deref(),
            Some("qwen2.5:7b")
        );
        assert_eq!(
            pick_best_ollama_model(&installed, Some("qwen2.5:3b")).as_deref(),
            Some("qwen2.5:3b")
        );
        assert!(pick_best_ollama_model(&[], None).is_none());
    }

    #[test]
    fn recognizes_local_ollama_urls() {
        assert!(is_local_ollama_url(None));
        assert!(is_local_ollama_url(Some(
            "http://127.0.0.1:11434/v1/chat/completions"
        )));
        assert!(is_local_ollama_url(Some(
            "http://localhost:11434/v1/chat/completions"
        )));
        assert!(!is_local_ollama_url(Some(
            "https://api.openai.com/v1/chat/completions"
        )));
    }

    #[test]
    fn local_ollama_payload_sets_keep_alive_while_hosted_openai_omits_it() {
        let local = build_openai_chat_payload(
            "http://127.0.0.1:11434/v1/chat/completions",
            "qwen2.5:7b",
            "sys",
            "user",
        );
        assert_eq!(
            local.get("keep_alive").and_then(|v| v.as_i64()),
            Some(OLLAMA_SESSION_KEEP_ALIVE)
        );

        let localhost = build_openai_chat_payload(
            "http://localhost:11434/v1/chat/completions",
            "qwen2.5:7b",
            "sys",
            "user",
        );
        assert_eq!(
            localhost.get("keep_alive").and_then(|v| v.as_i64()),
            Some(OLLAMA_SESSION_KEEP_ALIVE)
        );

        let hosted = build_openai_chat_payload(
            "https://api.openai.com/v1/chat/completions",
            "gpt-4o-mini",
            "sys",
            "user",
        );
        assert!(hosted.get("keep_alive").is_none());
    }

    #[test]
    fn mock_ollama_stays_loaded_across_idle_gap_and_unloads_on_exit() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ollama");
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let mut recorded_keep_alives = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&buf[..n]);
                            if let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let hdrs = String::from_utf8_lossy(&raw[..hdr_end]).to_ascii_lowercase();
                                let cl = hdrs
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                                if raw.len() >= hdr_end + 4 + cl {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                let req = String::from_utf8_lossy(&raw);
                if let Some(idx) = req.find("\r\n\r\n") {
                    if let Ok(json) = serde_json::from_str::<Value>(&req[idx + 4..]) {
                        recorded_keep_alives.push(json.get("keep_alive").and_then(|v| v.as_i64()));
                    }
                }
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                let _ = stream.write_all(resp.as_bytes());
            }
            recorded_keep_alives
        });

        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(500))
            .timeout_read(Duration::from_millis(1000))
            .build();
        let chat_payload = build_openai_chat_payload(
            "http://127.0.0.1:11434/v1/chat/completions",
            "qwen2.5:7b",
            "sys",
            "user",
        );
        let _ = agent
            .post(&format!("http://{addr}/v1/chat/completions"))
            .send_json(chat_payload);
        // Simulate exit unload path
        unload_local_ollama_model_at(&format!("http://{addr}/api/generate"), "qwen2.5:7b");

        let keep_alives = server.join().expect("mock ollama thread");
        assert_eq!(
            keep_alives,
            vec![Some(OLLAMA_SESSION_KEEP_ALIVE), Some(0)],
            "session request must keep model loaded (-1) and exit path must unload (0)"
        );
    }

    #[test]
    fn matches_spaced_and_unspaced_cjk_glossary_and_bypasses_pure_name_mt() {
        let mut glossary = HashMap::new();
        glossary.insert("花村 陽介".into(), "Yosuke Hanamura".into());
        assert_eq!(apply_glossary("花村陽介", &glossary), "Yosuke Hanamura");
        assert_eq!(
            pure_glossary_translation("花村陽介", "ja", "en", &glossary).as_deref(),
            Some("Yosuke Hanamura")
        );

        let mut compact_glossary = HashMap::new();
        compact_glossary.insert("花村陽介".into(), "Yosuke Hanamura".into());
        assert_eq!(
            apply_glossary("花村 陽介", &compact_glossary),
            "Yosuke Hanamura"
        );
        assert_eq!(
            normalize_ja_for_mt("顔本人だったし、つーか名乗ってたぜ！"),
            "顔本人だったし、っていうか名乗ってたぜ！"
        );
    }

    #[test]
    fn llm_prompt_tags_speaker_names_and_joins_multiline_cjk_cleanly() {
        let mut data = GlossaryData::default();
        data.characters.insert(
            "花村 陽介".into(),
            CharacterEntry {
                name: "Yosuke Hanamura".into(),
                pronouns: Some("he/him".into()),
                note: None,
            },
        );
        let metas = vec![
            BlockMeta {
                index: 0,
                text: "花村陽介".into(),
                role: "speaker",
                speaker: String::new(),
            },
            BlockMeta {
                index: 1,
                text: "天城だよな！\n顔本人だったし、つーか名乗ってたぜ！".into(),
                role: "dialogue",
                speaker: "花村陽介".into(),
            },
        ];
        let (sys, usr) = build_llm_prompts(&metas, &[], &data, "ja", "en");
        assert!(sys.contains("[speaker name]"));
        assert!(usr.contains("花村 陽介 = Yosuke Hanamura (pronouns: he/him)"));
        assert!(usr.contains("1. [speaker name] 花村陽介"));
        assert!(usr.contains("2. [花村陽介] 天城だよな！顔本人だったし、つーか名乗ってたぜ！"));
    }

    #[test]
    fn google_fallback_cache_does_not_pollute_openai_namespace() {
        let svc = TranslatorService::new(Engine::OpenAi, None, Some("qwen2.5:7b".into()), None);
        let src = "これは長い日本語のテスト文章ですのでキャッシュされます";
        svc.store_translation(
            Engine::Google,
            "ja",
            "en",
            src,
            "Google fallback translation",
            Some("scene-1"),
            None,
        );
        assert!(!svc.is_translation_cached(src, "ja", "en"));
        assert_eq!(
            svc.lookup_cached(Engine::OpenAi, src, "ja", "en", Some("scene-1"), None),
            None
        );
        assert_eq!(
            svc.lookup_cached(Engine::Google, src, "ja", "en", Some("scene-1"), None)
                .as_deref(),
            Some("Google fallback translation")
        );
    }

    #[test]
    fn sanitizes_leaked_prefixes_unmatched_quotes_and_rejects_mixed_cjk_leaks() {
        assert_eq!(
            sanitize_and_validate_translation(
                "'Will something appear on the TV?",
                "ja",
                "en"
            )
            .as_deref(),
            Some("Will something appear on the TV?")
        );
        assert_eq!(
            sanitize_and_validate_translation(".choice, still not back", "ja", "en").as_deref(),
            Some("still not back")
        );
        assert_eq!(
            sanitize_and_validate_translation("choice: person", "ja", "en").as_deref(),
            Some("person")
        );
        assert_eq!(
            sanitize_and_validate_translation(", still not back", "ja", "en").as_deref(),
            Some("still not back")
        );
        assert_eq!(
            sanitize_and_validate_translation("I'm ready.", "ja", "en").as_deref(),
            Some("I'm ready.")
        );
        assert_eq!(
            sanitize_and_validate_translation("...maybe.", "ja", "en").as_deref(),
            Some("...maybe.")
        );
        assert!(sanitize_and_validate_translation(
            "It also includes violent scenes and粗鲁的语言.",
            "ja",
            "en"
        )
        .is_none());
        assert!(sanitize_and_validate_translation(
            "items=[['role','dialogue','speaker','','text','マヨナカテレビ']]",
            "ja",
            "en"
        )
        .is_none());
        assert!(sanitize_and_validate_translation("台詞2：堂島宅夜", "ja", "en").is_none());
    }

    #[test]
    fn load_persistent_cache_purges_poisoned_entries_and_persists_speaker_consistency() {
        let path = std::env::temp_dir().join(format!(
            "waytrans-cache-heal-{}.json",
            std::process::id()
        ));
        let poisoned = serde_json::json!({
            "openai:ja:en:ctx:foo:マヨナカテレビを見てみようか": "items=[['role','dialogue','text','マヨナカテレビ']]",
            "openai:ja:en:および暴力描写": "It also includes violent scenes and粗鲁的语言.",
            "openai:ja:en:ctx:bar:、まだ戻らない": ".choice, still not back",
            "openai:ja:en:ctx:baz:おはよう": "Good morning"
        });
        fs::write(&path, poisoned.to_string()).unwrap();

        let mut svc = TranslatorService::new(Engine::OpenAi, None, Some("qwen2.5:7b".into()), None);
        svc.cache_path = path.clone();
        let loaded = svc.load_persistent_cache();
        assert_eq!(loaded, 2, "poisoned prompt/CJK entries must be dropped on load");
        assert!(svc
            .lookup_cached(
                Engine::OpenAi,
                "マヨナカテレビを見てみようか",
                "ja",
                "en",
                Some("foo"),
                None
            )
            .is_none());
        assert_eq!(
            svc.lookup_cached(Engine::OpenAi, "、まだ戻らない", "ja", "en", Some("bar"), None)
                .as_deref(),
            Some("still not back")
        );
        assert_eq!(
            svc.lookup_cached(Engine::OpenAi, "おはよう", "ja", "en", Some("baz"), None)
                .as_deref(),
            Some("Good morning")
        );

        let rewritten = fs::read_to_string(&path).unwrap();
        assert!(
            !rewritten.contains("items="),
            "disk cache must self-heal when poisoned entries are dropped"
        );

        svc.store_speaker_translation(Engine::OpenAi, "ja", "en", "花村 陽介", "Yosuke Hanamura");
        assert_eq!(
            svc.lookup_speaker_cached(Engine::OpenAi, "花村陽介", "ja", "en")
                .as_deref(),
            Some("Yosuke Hanamura")
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn sanitizer_preserves_valid_english_compounds_quotes_and_rejects_auto_cjk() {
        assert_eq!(
            sanitize_and_validate_translation("History, as we know it, is over.", "ja", "en")
                .as_deref(),
            Some("History, as we know it, is over.")
        );
        assert_eq!(
            sanitize_and_validate_translation("Line-up complete", "ja", "en").as_deref(),
            Some("Line-up complete")
        );
        assert_eq!(
            sanitize_and_validate_translation("Text-based RPG", "ja", "en").as_deref(),
            Some("Text-based RPG")
        );
        assert_eq!(
            sanitize_and_validate_translation("Option: Fullscreen", "ja", "en").as_deref(),
            Some("Option: Fullscreen")
        );
        assert_eq!(
            sanitize_and_validate_translation("\"Yes,\" she said, \"I will.\"", "ja", "en")
                .as_deref(),
            Some("\"Yes,\" she said, \"I will.\"")
        );
        assert_eq!(
            sanitize_and_validate_translation("'Cause I said so", "ja", "en").as_deref(),
            Some("'Cause I said so")
        );
        assert_eq!(
            sanitize_and_validate_translation("Height: 5'11\"", "ja", "en").as_deref(),
            Some("Height: 5'11\"")
        );
        assert_eq!(
            sanitize_and_validate_translation("Open the \"glossary\" menu.", "ja", "en").as_deref(),
            Some("Open the \"glossary\" menu.")
        );
        assert_eq!(
            sanitize_and_validate_translation("He played the 'role' of a villain.", "ja", "en")
                .as_deref(),
            Some("He played the 'role' of a villain.")
        );
        assert_eq!(
            sanitize_and_validate_translation("The kanji 武士 means warrior.", "ja", "en")
                .as_deref(),
            Some("The kanji 武士 means warrior.")
        );
        assert!(
            sanitize_and_validate_translation("こんにちは世界", "auto", "en").is_none(),
            "auto->en must reject untranslated CJK"
        );
    }

    #[test]
    fn is_translation_cached_recognizes_speaker_cache_and_concurrent_saves_do_not_corrupt() {
        let path = std::env::temp_dir().join(format!(
            "waytrans-concurrent-save-{}.json",
            std::process::id()
        ));
        let mut svc = TranslatorService::new(Engine::OpenAi, None, Some("qwen2.5:7b".into()), None);
        svc.cache_path = path.clone();

        svc.store_speaker_translation(Engine::OpenAi, "ja", "en", "花村 陽介", "Yosuke Hanamura");
        assert!(
            svc.is_translation_cached("花村陽介", "ja", "en"),
            "is_translation_cached must recognize speaker cache hits"
        );

        let svc = std::sync::Arc::new(svc);
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let s = svc.clone();
                std::thread::spawn(move || {
                    for j in 0..15 {
                        s.store_speaker_translation(
                            Engine::OpenAi,
                            "ja",
                            "en",
                            &format!("話者{i}_{j}"),
                            &format!("Speaker {i}-{j}"),
                        );
                        s.save_persistent_cache();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        svc.flush_persistent_cache();
        let raw = fs::read_to_string(&path).unwrap();
        let parsed: HashMap<String, String> =
            serde_json::from_str(&raw).expect("concurrent saves must leave valid JSON");
        assert!(parsed.len() >= 10);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn mixed_llm_batch_preserves_cached_dialogue_and_google_fallback_preserves_speaker() {
        let svc = TranslatorService::new(Engine::Gemini, None, Some("gemini-2.0-flash".into()), None);
        let cached_src = "これはキャッシュ済みの長い台詞なので上書きされてはいけない";
        let glossary_src = "花村陽介";
        let miss_src = "これはまだキャッシュされていない新しい台詞です";

        svc.store_translation(
            Engine::Gemini,
            "ja",
            "en",
            cached_src,
            "Original cached line A",
            Some("scene-1"),
            Some("|"),
        );

        let mut glossary = HashMap::new();
        glossary.insert("花村陽介".into(), "Yosuke Hanamura".into());

        let metas = vec![
            BlockMeta {
                index: 0,
                text: cached_src.into(),
                role: "dialogue",
                speaker: String::new(),
            },
            BlockMeta {
                index: 1,
                text: glossary_src.into(),
                role: "speaker",
                speaker: String::new(),
            },
            BlockMeta {
                index: 2,
                text: miss_src.into(),
                role: "dialogue",
                speaker: String::new(),
            },
        ];
        let mut llm_results = vec![
            "Original cached line A".into(),
            "Yosuke Hanamura".into(),
            String::new(),
        ];
        let hit_glossary = vec![false, true, false];
        let hit_cache = vec![true, false, false];

        svc.merge_llm_batch_results(
            &metas,
            vec![
                "NEW_OVERWRITE_A".into(),
                "Wrong Speaker".into(),
                "Fresh line C".into(),
            ],
            &mut llm_results,
            &hit_glossary,
            &hit_cache,
            &glossary,
            "ja",
            "en",
            "scene-1",
            "",
            None,
            false,
        );

        assert_eq!(llm_results[0], "Original cached line A");
        assert_eq!(llm_results[1], "Yosuke Hanamura");
        assert_eq!(llm_results[2], "Fresh line C");
        assert_eq!(
            svc.lookup_cached(Engine::Gemini, cached_src, "ja", "en", Some("scene-1"), Some("|"))
                .as_deref(),
            Some("Original cached line A"),
            "mixed hit/miss LLM batch must not overwrite cached dialogue"
        );
        assert_eq!(
            svc.lookup_speaker_cached(Engine::Gemini, glossary_src, "ja", "en"),
            None,
            "pure glossary hit must not be persisted into cache"
        );

        // Verify Google fallback preserves already-cached LLM speaker hits with zero network.
        svc.store_speaker_translation(Engine::Gemini, "ja", "en", "鳴上 悠", "Yu Narukami");
        let cached_dialogue = "これはGoogleキャッシュ済みの台詞です";
        let speaker_blocks = vec![
            DialogueBlock {
                lines: Vec::new(),
                left: 80,
                top: 700,
                right: 260,
                bottom: 745,
                combined_text: "鳴上悠".into(),
                avg_line_height: 45,
            },
            DialogueBlock {
                lines: Vec::new(),
                left: 85,
                top: 770,
                right: 760,
                bottom: 820,
                combined_text: cached_dialogue.into(),
                avg_line_height: 45,
            },
        ];
        svc.store_translation(
            Engine::Google,
            "ja",
            "en",
            cached_dialogue,
            "Google cached dialogue",
            None,
            None,
        );
        let fallback_out =
            svc.translate_contextual_blocks(&speaker_blocks, 1080, &[], "ja", "en");
        assert_eq!(
            fallback_out[0], "Yu Narukami",
            "Google fallback must preserve already-resolved speaker cache hit"
        );
        assert_eq!(fallback_out[1], "Google cached dialogue");
    }

    #[test]
    fn profiled_cache_keys_do_not_reuse_stale_unprofiled_entries() {
        assert_eq!(
            parse_cache_key_langs("p:persona4:openai:ja:en:ctx:foo:bar"),
            ("ja", "en")
        );
        assert_eq!(
            parse_cache_key_langs("p:persona4:ja:en:norm:baz"),
            ("ja", "en")
        );

        let unprofiled = TranslatorService::new(Engine::OpenAi, None, None, None);
        unprofiled.store_translation(
            Engine::OpenAi,
            "ja",
            "en",
            "マヨナカテレビを見てみようか",
            "Shall we check out Mayonaka TV?",
            Some("sig"),
            None,
        );
        let shared_snapshot = unprofiled.cache.snapshot();

        let profiled = TranslatorService::new(Engine::OpenAi, None, None, None)
            .with_profile(Some("persona4".into()));
        for (k, v) in shared_snapshot {
            profiled.cache.set(k, v);
        }
        assert_eq!(
            profiled.lookup_cached(
                Engine::OpenAi,
                "マヨナカテレビを見てみようか",
                "ja",
                "en",
                Some("sig"),
                None,
            ),
            None,
            "profiled lookup must not return stale unprofiled Mayonaka TV entry"
        );
        profiled.store_translation(
            Engine::OpenAi,
            "ja",
            "en",
            "マヨナカテレビを見てみようか",
            "Should I watch the Midnight Channel?",
            Some("sig"),
            None,
        );
        assert_eq!(
            profiled.lookup_cached(
                Engine::OpenAi,
                "マヨナカテレビを見てみようか",
                "ja",
                "en",
                Some("sig"),
                None,
            ),
            Some("Should I watch the Midnight Channel?".to_string())
        );
    }

    #[test]
    fn persona3_profile_matches_p3r_and_anchors_names_and_tartarus_badge() {
        let profile = find_profile_for_windows(&[("P3R".to_string(), "P3R".to_string())], None);
        assert_eq!(
            profile.as_deref(),
            Some("persona3"),
            "builtin profiles must detect Persona 3 Reload window title"
        );
        let svc = TranslatorService::new(Engine::OpenAi, None, None, None)
            .with_profile(profile);
        let glossary = svc.active_glossary();
        assert_eq!(
            pure_glossary_translation("真田 明彦", "ja", "en", &glossary).as_deref(),
            Some("Akihiko Sanada")
        );
        assert_eq!(
            pure_glossary_translation("タルタロス・エントランス", "ja", "en", &glossary).as_deref(),
            Some("Tartarus Entrance")
        );
    }

    fn translate_single_block_with_role(
        svc: &TranslatorService,
        pack: &ContextPack,
        text: &str,
        role: crate::vn_layout::BlockRole,
        proved_speaker_slot: bool,
    ) -> String {
        let block = DialogueBlock {
            left: 100,
            top: 700,
            right: 360,
            bottom: 730,
            combined_text: text.to_string(),
            lines: Vec::new(),
            avg_line_height: 30,
        };
        let classified = vec![ClassifiedBlock {
            block: block.clone(),
            role,
            speaker: None,
        }];
        svc.translate_contextual_blocks_with_context_and_slots(
            &[block],
            Some(&classified),
            Some(pack),
            1080,
            "ja",
            "en",
            proved_speaker_slot,
        )
        .remove(0)
    }

    #[test]
    fn context_pack_speaker_cards_anchor_talk_prompt_names_even_with_ocr_glitch() {
        let store = crate::context::ContextStore::for_profile("persona3");
        let pack = store.assemble(
            &[
                "真田 明彦".to_string(),
                "真田 明音".to_string(),
                "ゆかり".to_string(),
            ],
            1,
            2000,
        );

        let svc = TranslatorService::new(
            Engine::OpenAi,
            Some("http://127.0.0.1:1/v1".to_string()),
            Some("offline-model".to_string()),
            None,
        );
        let speaker_out = translate_single_block_with_role(
            &svc,
            &pack,
            "真田 明音",
            crate::vn_layout::BlockRole::Speaker,
            false,
        );
        assert_eq!(
            speaker_out, "Akihiko Sanada",
            "known character card from ContextPack must anchor speaker block even with 1-char OCR misread and offline endpoint"
        );
        let prompt_out = translate_single_block_with_role(
            &svc,
            &pack,
            "真田 明彦",
            crate::vn_layout::BlockRole::Prompt,
            false,
        );
        assert_eq!(
            prompt_out, "Akihiko Sanada",
            "known character card from ContextPack must anchor exact TALK prompt name"
        );
        let fuzzy_prompt_out = translate_single_block_with_role(
            &svc,
            &pack,
            "ゆかり？",
            crate::vn_layout::BlockRole::Prompt,
            false,
        );
        assert_ne!(
            fuzzy_prompt_out, "Yukari",
            "prompt block ゆかり？ must not fuzzy-hijack to Yukari speaker card"
        );
    }

    #[test]
    fn short_dialogue_blocks_never_fuzzy_hijack_speaker_cards() {
        let store = crate::context::ContextStore::for_profile("persona3");
        let pack = store.assemble(&["真田".to_string(), "ゆかり".to_string()], 1, 2000);
        let svc = TranslatorService::new(
            Engine::OpenAi,
            Some("http://127.0.0.1:1/v1".to_string()),
            Some("offline-model".to_string()),
            None,
        );
        let truth = translate_single_block_with_role(
            &svc,
            &pack,
            "真実",
            crate::vn_layout::BlockRole::Dialogue,
            false,
        );
        assert_ne!(
            truth, "Sanada",
            "short dialogue 真実 must not be hijacked to Sanada speaker card"
        );
        let yukari = translate_single_block_with_role(
            &svc,
            &pack,
            "ゆかり？",
            crate::vn_layout::BlockRole::Dialogue,
            false,
        );
        assert_ne!(
            yukari, "Yukari",
            "short dialogue ゆかり？ must not be hijacked to Yukari speaker card"
        );
    }

    #[test]
    fn prompt_blocks_require_exact_speaker_card_match() {
        let store = crate::context::ContextStore::for_profile("persona3");
        let pack = store.assemble(
            &["真田 明彦".to_string(), "ゆかり".to_string()],
            1,
            2000,
        );
        let svc = TranslatorService::new(
            Engine::OpenAi,
            Some("http://127.0.0.1:1/v1".to_string()),
            Some("offline-model".to_string()),
            None,
        );
        let exact = translate_single_block_with_role(
            &svc,
            &pack,
            "真田 明彦",
            crate::vn_layout::BlockRole::Prompt,
            false,
        );
        assert_eq!(exact, "Akihiko Sanada");
        let fuzzy = translate_single_block_with_role(
            &svc,
            &pack,
            "ゆかり？",
            crate::vn_layout::BlockRole::Prompt,
            false,
        );
        assert_ne!(fuzzy, "Yukari");
    }

    #[test]
    fn speaker_blocks_allow_fuzzy_card_match_only_with_enough_characters() {
        let store = crate::context::ContextStore::for_profile("persona3");
        let pack = store.assemble(
            &["真田".to_string(), "真田 明彦".to_string()],
            1,
            2000,
        );
        let svc = TranslatorService::new(
            Engine::OpenAi,
            Some("http://127.0.0.1:1/v1".to_string()),
            Some("offline-model".to_string()),
            None,
        );
        let ocr_glitch = translate_single_block_with_role(
            &svc,
            &pack,
            "真田 明音",
            crate::vn_layout::BlockRole::Speaker,
            false,
        );
        assert_eq!(
            ocr_glitch, "Akihiko Sanada",
            "unproved speaker block with 4 chars and 1-char OCR misread must anchor to Akihiko Sanada"
        );
        let short_speaker = translate_single_block_with_role(
            &svc,
            &pack,
            "真実",
            crate::vn_layout::BlockRole::Speaker,
            false,
        );
        assert_ne!(
            short_speaker, "Sanada",
            "unproved speaker block with 2 chars must not fuzzy-hijack to Sanada"
        );
    }

    #[test]
    fn merge_llm_batch_results_strips_leaked_speaker_name_prefix_from_dialogue() {
        let store = crate::context::ContextStore::for_profile("persona3");
        let pack = store.assemble(&["真田明彦".to_string()], 1, 2000);
        let svc = TranslatorService::new(Engine::OpenAi, None, None, None)
            .with_profile(Some("persona3".to_string()));
        let active_glossary = svc.active_glossary();
        let metas = vec![
            BlockMeta {
                index: 0,
                text: "よし、じゃあ行くか。".to_string(),
                role: "dialogue",
                speaker: "真田明彦".to_string(),
            },
            BlockMeta {
                index: 1,
                text: "真田明彦だ。".to_string(),
                role: "dialogue",
                speaker: "真田明彦".to_string(),
            },
        ];
        let mut llm_results = vec![String::new(); 2];
        svc.merge_llm_batch_results(
            &metas,
            vec![
                "Akihiko Sanada Alright, then let's go.".to_string(),
                "Akihiko Sanada here.".to_string(),
            ],
            &mut llm_results,
            &[false, false],
            &[false, false],
            &active_glossary,
            "ja",
            "en",
            "test-scene",
            "",
            Some(&pack),
            false,
        );
        assert_eq!(
            llm_results[0], "Alright, then let's go.",
            "leaked speaker name prefix must be stripped when source dialogue does not contain speaker name"
        );
        assert_eq!(
            llm_results[1], "Akihiko Sanada here.",
            "dialogue that genuinely contains speaker name in Japanese must keep the name"
        );
    }
}
