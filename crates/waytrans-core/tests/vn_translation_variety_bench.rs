use std::collections::HashMap;

use waytrans_core::text_pipe::{TextPipeEvent, TextPipeNormalizer};
use waytrans_core::translator::{
    apply_glossary, build_llm_prompts, clean_translated_text, detect_block_roles_and_speakers,
    normalize_ja_for_mt, parse_llm_json_array, pure_glossary_translation,
    sanitize_and_validate_translation, CharacterEntry, GlossaryData,
};
use waytrans_core::{DialogueBlock, DialogueTurn, OcrLine};

fn make_block(text: &str, left: i32, top: i32, width: i32, height: i32) -> DialogueBlock {
    let line = OcrLine {
        text: text.to_string(),
        left,
        top,
        width,
        height,
        conf: 95.0,
    };
    DialogueBlock {
        lines: vec![line],
        combined_text: text.to_string(),
        left,
        top,
        right: left + width,
        bottom: top + height,
        avg_line_height: height,
    }
}

struct CheckResult {
    vn_game: &'static str,
    case: &'static str,
    passed: bool,
    detail: String,
}

fn evaluate_vn_translation_suite() -> Vec<CheckResult> {
    let mut results = Vec::new();
    let mut record = |vn_game: &'static str, case: &'static str, passed: bool, detail: String| {
        results.push(CheckResult {
            vn_game,
            case,
            passed,
            detail,
        });
    };

    // 1. Persona 4 Golden: Speaker above bottom_threshold + dialogue below must NOT be misclassified as choice/prompt
    {
        let blocks = vec![
            make_block("花村陽介", 90, 560, 210, 48),
            make_block("明日は日曜だし、朝イチでジュネスに集合な！", 90, 720, 760, 52),
        ];
        let metas = detect_block_roles_and_speakers(&blocks, 1080);
        let ok = metas[0].role == "speaker"
            && metas[1].role == "dialogue"
            && metas[1].speaker == "花村陽介";
        record(
            "Persona 4 Golden",
            "speaker_above_bottom_threshold_stays_speaker",
            ok,
            format!("roles=({}, {}), speaker={:?}", metas[0].role, metas[1].role, metas[1].speaker),
        );
    }

    // 2. Steins;Gate: Bracketed speaker nameplate【岡部倫太郎】recognized as speaker & pure glossary match
    {
        let blocks = vec![
            make_block("【岡部倫太郎】", 100, 680, 260, 44),
            make_block("機関の陰謀だ……電話レンジ(仮)を起動しろ！", 100, 740, 820, 50),
        ];
        let metas = detect_block_roles_and_speakers(&blocks, 1080);
        let mut glossary = HashMap::new();
        glossary.insert("岡部倫太郎".to_string(), "Rintaro Okabe".to_string());
        glossary.insert("電話レンジ(仮)".to_string(), "PhoneWave (name subject to change)".to_string());
        let name_hit = pure_glossary_translation(&blocks[0].combined_text, "ja", "en", &glossary);
        let ok = metas[0].role == "speaker"
            && metas[1].speaker == "【岡部倫太郎】"
            && name_hit.as_deref() == Some("Rintaro Okabe");
        record(
            "Steins;Gate",
            "bracketed_speaker_and_pure_glossary",
            ok,
            format!("role={}, name_hit={name_hit:?}", metas[0].role),
        );
    }

    // 3. Ace Attorney: Mystery speaker "？？？" recognized as speaker
    {
        let blocks = vec![
            make_block("？？？", 110, 690, 140, 42),
            make_block("異議ありっ！その証言には明確な矛盾がある！", 110, 750, 800, 52),
        ];
        let metas = detect_block_roles_and_speakers(&blocks, 1080);
        let ok = metas[0].role == "speaker" && metas[1].speaker == "？？？";
        record(
            "Ace Attorney",
            "mystery_question_mark_speaker",
            ok,
            format!("roles=({}, {}), speaker={:?}", metas[0].role, metas[1].role, metas[1].speaker),
        );
    }

    // 4. Danganronpa: Overlapping speaker nameplate tab (gap = -8px) recognized as speaker
    {
        let blocks = vec![
            make_block("霧切響子", 120, 700, 190, 48), // bottom = 748
            make_block("……落ち着いて。まだ結論を急ぐ段階じゃないわ。", 120, 740, 840, 54), // top = 740 (gap = -8)
        ];
        let metas = detect_block_roles_and_speakers(&blocks, 1080);
        let ok = metas[0].role == "speaker" && metas[1].speaker == "霧切響子";
        record(
            "Danganronpa",
            "overlapping_speaker_tab_detected",
            ok,
            format!("roles=({}, {}), speaker={:?}", metas[0].role, metas[1].role, metas[1].speaker),
        );
    }

    // 5. Tsukihime / Fantasy VN: Long Katakana character name (16 chars) recognized as speaker
    {
        let blocks = vec![
            make_block("アルクェイド・ブリュンスタッド", 90, 670, 380, 42),
            make_block("ねえ志貴、今夜こそ責任を取ってもらうからね。", 90, 730, 820, 50),
        ];
        let metas = detect_block_roles_and_speakers(&blocks, 1080);
        let ok = metas[0].role == "speaker"
            && metas[1].speaker == "アルクェイド・ブリュンスタッド";
        record(
            "Tsukihime",
            "long_katakana_speaker_name_detected",
            ok,
            format!("roles=({}, {}), speaker={:?}", metas[0].role, metas[1].role, metas[1].speaker),
        );
    }

    // 6. Clannad / Slice-of-Life: Spoken Japanese contractions normalized for Google MT
    {
        let cases = [
            ("うるせーな、わかんねーよ！", "うるさい", "わからない"),
            ("めんどくせーからできねーって", "めんどくさい", "できない"),
            ("てめー、ちげーよ！", "てめえ", "ちがう"),
            ("すまねー、しらねーんだ", "すまない", "しらない"),
        ];
        let mut all_ok = true;
        let mut failed_detail = String::new();
        for (src, want1, want2) in cases {
            let norm = normalize_ja_for_mt(src);
            if !norm.contains(want1) || !norm.contains(want2) {
                all_ok = false;
                failed_detail = format!("{src:?} -> {norm:?} (wanted {want1:?} & {want2:?})");
                break;
            }
        }
        record(
            "Clannad / Slice-of-Life",
            "spoken_slang_normalization_for_mt",
            all_ok,
            if all_ok { "all 4 slang pairs normalized".into() } else { failed_detail },
        );
    }

    // 7. Ace Attorney / Higurashi: Trailing glottal stops & repeated ellipses normalized for MT
    {
        let norm1 = normalize_ja_for_mt("異議ありっ！……嘘だッ！！");
        let ok = !norm1.contains("っ！")
            && !norm1.contains("ッ！")
            && !norm1.contains("……")
            && norm1.contains('…');
        record(
            "Higurashi / Ace Attorney",
            "glottal_stop_and_ellipsis_normalization",
            ok,
            format!("normalized={norm1:?}"),
        );
    }

    // 8. Fate / NVL: Inner monologue prompt tagging & strict glossary prompt instructions
    {
        let blocks = vec![make_block("（……これは、夢じゃない）", 120, 740, 700, 50)];
        let metas = detect_block_roles_and_speakers(&blocks, 1080);
        let mut glossary = GlossaryData::default();
        glossary.characters.insert(
            "遠坂凛".to_string(),
            CharacterEntry {
                name: "Rin Tohsaka".to_string(),
                pronouns: Some("she/her".to_string()),
                note: Some("sharp, composed".to_string()),
            },
        );
        let hist = vec![DialogueTurn {
            speaker: "遠坂凛".to_string(),
            source: "目を覚ましなさい、衛宮くん。".to_string(),
            translation: "Wake up, Emiya.".to_string(),
        }];
        let hist_refs: Vec<&DialogueTurn> = hist.iter().collect();
        let (sys, usr) = build_llm_prompts(&metas, &hist_refs, &glossary, "ja", "en");
        let ok = usr.contains("[thought]")
            && sys.to_ascii_lowercase().contains("inner thought")
            && usr.contains("Rin Tohsaka (pronouns: she/her; sharp, composed)");
        record(
            "Fate/stay night (NVL)",
            "inner_thought_and_pronoun_prompt_grounding",
            ok,
            format!("has_thought={}, sys_len={}", usr.contains("[thought]"), sys.len()),
        );
    }

    // 9. Persona 4 / Choice Menu: LLM prompt tags [prompt] and [choice] explicitly for concise parallel choices
    {
        let blocks = vec![
            make_block("部屋で見てみる", 120, 480, 320, 46),
            make_block("まだ戻らない", 120, 560, 290, 46),
            make_block("マヨナカテレビを見てみようか…", 120, 820, 760, 50),
        ];
        let metas = detect_block_roles_and_speakers(&blocks, 1080);
        let (sys, usr) = build_llm_prompts(&metas, &[], &GlossaryData::default(), "ja", "en");
        let ok = usr.contains("[choice]")
            && usr.contains("[prompt]")
            && sys.to_ascii_lowercase().contains("concise");
        record(
            "Persona 4 Choice Menu",
            "choice_and_prompt_tags_for_concise_pills",
            ok,
            format!("has_choice={}, has_prompt={}", usr.contains("[choice]"), usr.contains("[prompt]")),
        );
    }

    // 10. LLM JSON parser resilience: handles {"items": [...]}, {"lines": [...]}, and [Note] preamble brackets
    {
        let r1 = parse_llm_json_array(r#"{"items": ["Watch in my room", "Not going back yet"]}"#, 2);
        let r2 = parse_llm_json_array(
            "[Note] Here is the JSON:\n```json\n{\"translations\": [\"Hold it!\", \"Objection!\"]}\n```",
            2,
        );
        let ok = r1 == Some(vec!["Watch in my room".into(), "Not going back yet".into()])
            && r2 == Some(vec!["Hold it!".into(), "Objection!".into()]);
        record(
            "Multi-VN LLM Runtime",
            "json_parser_items_and_preamble_brackets",
            ok,
            format!("r1={r1:?}, r2={r2:?}"),
        );
    }

    // 11. Translation Sanitizer: catches 1-3 char CJK leaks in English output (e.g. "Wait, 陽介!")
    {
        let leaked_2_kanji = sanitize_and_validate_translation("Wait, 陽介!", "ja", "en");
        let leaked_kana = sanitize_and_validate_translation("No way だよ!", "ja", "en");
        let ok = leaked_2_kanji.is_none() && leaked_kana.is_none();
        record(
            "Multi-VN Sanitizer",
            "rejects_short_1_to_3_char_cjk_leaks",
            ok,
            format!("leaked_2_kanji={leaked_2_kanji:?}, leaked_kana={leaked_kana:?}"),
        );
    }

    // 12. Translation Cleaner: strips stray JP brackets, fixes space-before-punct & broken ellipses & Narration/Thought leaks
    {
        let c1 = sanitize_and_validate_translation("Narration: 「Wait ! What . . . ?」", "ja", "en");
        let c2 = sanitize_and_validate_translation("Thought: (That can't be true....)", "ja", "en");
        let c3 = clean_translated_text("Hold on ,  wait  !");
        let ok = c1.as_deref() == Some("Wait! What...?")
            && c2.as_deref() == Some("(That can't be true...)")
            && c3 == "Hold on, wait!";
        record(
            "Multi-VN Cleaner",
            "strips_jp_brackets_fixes_punct_and_narration_tags",
            ok,
            format!("c1={c1:?}, c2={c2:?}, c3={c3:?}"),
        );
    }

    // 13. Ren'Py / Text-Pipe Hooker: normalizes JSON payload and applies glossary cleanly
    {
        let mut pipe = TextPipeNormalizer::default();
        let ev = pipe.ingest(r#"{"speaker":"【牧瀬紅莉栖】","sentence":"岡部、電話レンジ(仮)の実験を始めるわよ。▼"}"#);
        let mut glossary = HashMap::new();
        glossary.insert("牧瀬紅莉栖".to_string(), "Kurisu Makise".to_string());
        glossary.insert("電話レンジ(仮)".to_string(), "PhoneWave".to_string());
        let ok = match ev {
            TextPipeEvent::Dialogue(d) => {
                let sp_clean = d
                    .speaker
                    .as_deref()
                    .and_then(|s| pure_glossary_translation(s, "ja", "en", &glossary));
                let body_glossed = apply_glossary(&d.text, &glossary);
                sp_clean.as_deref() == Some("Kurisu Makise")
                    && body_glossed.contains("PhoneWave")
                    && !d.text.contains('▼')
            }
            _ => false,
        };
        record(
            "Ren'Py Text-Pipe",
            "hook_json_bracketed_speaker_and_glossary",
            ok,
            "checked JSON hook normalization + bracketed speaker glossary".into(),
        );
    }

    results
}

#[test]
fn multi_vn_translation_variety_scorecard() {
    let results = evaluate_vn_translation_suite();
    let total = results.len();
    let passed = results.iter().filter(|r| r.passed).count();
    let failed = total - passed;

    eprintln!("\n=== MULTI-VN TRANSLATION VARIETY SCORECARD ===");
    for r in &results {
        let tag = if r.passed { "PASS" } else { "FAIL" };
        eprintln!("[{tag}] {:<25} | {:<45} | {}", r.vn_game, r.case, r.detail);
    }
    eprintln!(
        "SUMMARY: {passed}/{total} passed, {failed} failed (defect rate: {:.1}%)\n",
        (failed as f64 / total as f64) * 100.0
    );

    assert_eq!(
        failed, 0,
        "Multi-VN translation variety suite had {failed}/{total} failing checks"
    );
}
