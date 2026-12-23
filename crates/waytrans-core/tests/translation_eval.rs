use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use serde::Deserialize;
use waytrans_core::translator::TranslatorService;
use waytrans_core::{DialogueBlock, DialogueTurn, Engine};

#[derive(Debug, Deserialize)]
struct EvalCorpus {
    schema_version: u32,
    cases: Vec<EvalCase>,
}

#[derive(Debug, Clone, Deserialize)]
struct EvalCase {
    id: String,
    category: String,
    profile: String,
    role: String,
    #[serde(default)]
    speaker: Option<String>,
    #[serde(default)]
    history: Vec<DialogueTurn>,
    source: String,
    mock_response: String,
    must_include: Vec<String>,
    must_exclude: Vec<String>,
    #[serde(default)]
    term_group: Option<String>,
    #[serde(default)]
    canonical_term: Option<String>,
}

#[derive(Debug)]
struct EvalReport {
    total: usize,
    passed: usize,
    name_exact_match: f64,
    term_consistency: f64,
    failures: Vec<String>,
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/translation_eval.json")
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<String> {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&raw[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse::<usize>().unwrap_or(0);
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
    if raw.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&raw).into_owned())
    }
}

fn spawn_deterministic_mock_server(
    responses: Arc<HashMap<String, String>>,
    captured_prompts: Arc<Mutex<Vec<String>>>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("mock addr");
    let url = format!("http://{}/v1/chat/completions", addr);

    let handle = thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let Some(req_text) = read_http_request(&mut stream) else {
                continue;
            };
            if req_text.contains("\"__stop__\"") {
                let body = r#"{"choices":[{"message":{"content":"[\"ok\"]"}}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                break;
            }

            let body_str = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
            captured_prompts.lock().unwrap().push(body_str.to_string());

            let mut out_items: Vec<String> = Vec::new();
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(body_str) {
                let user_msg = val
                    .get("messages")
                    .and_then(|m| m.as_array())
                    .and_then(|arr| arr.last())
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                    .unwrap_or_default();
                let mut pairs: Vec<(&String, &String)> = responses.iter().collect();
                pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
                if let Some(pos) = user_msg.find("Lines to translate (") {
                    for line in user_msg[pos..].lines().skip(1) {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                            let matched = pairs
                                .iter()
                                .find(|(src, _)| trimmed.contains(src.as_str()))
                                .map(|(_, r)| (*r).clone())
                                .unwrap_or_else(|| "UNMATCHED".into());
                            out_items.push(matched);
                        }
                    }
                }
                if out_items.is_empty() {
                    let matched = pairs
                        .iter()
                        .find(|(src, _)| user_msg.contains(src.as_str()))
                        .map(|(_, r)| (*r).clone())
                        .unwrap_or_else(|| "UNMATCHED".into());
                    out_items.push(matched);
                }
            } else {
                out_items.push("UNMATCHED".into());
            }

            let content = serde_json::to_string(&out_items).unwrap();
            let payload = serde_json::json!({
                "choices": [{
                    "message": { "content": content }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    (url, handle)
}

fn build_block(case: &EvalCase) -> DialogueBlock {
    let (left, top, right, bottom) = match case.role.as_str() {
        "speaker" => (140, 480, 310, 512),
        "choice" => (380, 260, 760, 304),
        _ => (140, 540, 1080, 620),
    };
    DialogueBlock {
        lines: Vec::new(),
        left,
        top,
        right,
        bottom,
        combined_text: case.source.clone(),
        avg_line_height: bottom - top,
    }
}

fn run_eval(cases: &[EvalCase]) -> (EvalReport, Vec<String>) {
    let mut response_map = HashMap::new();
    for c in cases {
        response_map.insert(c.source.clone(), c.mock_response.clone());
    }
    let captured_prompts = Arc::new(Mutex::new(Vec::new()));
    let (url, handle) =
        spawn_deterministic_mock_server(Arc::new(response_map), Arc::clone(&captured_prompts));

    let mut passed = 0usize;
    let mut failures = Vec::new();
    let mut name_total = 0usize;
    let mut name_exact = 0usize;
    let mut term_groups: HashMap<String, Vec<bool>> = HashMap::new();

    for case in cases {
        let svc = TranslatorService::new(
            Engine::OpenAi,
            Some(url.clone()),
            Some("deterministic-eval-mock".into()),
            None,
        )
        .with_profile(Some(case.profile.clone()));

        let mut blocks = Vec::new();
        if let Some(ref sp) = case.speaker {
            blocks.push(DialogueBlock {
                lines: Vec::new(),
                left: 140,
                top: 480,
                right: 300,
                bottom: 512,
                combined_text: sp.clone(),
                avg_line_height: 32,
            });
        }
        blocks.push(build_block(case));

        let outputs = svc.translate_contextual_blocks(&blocks, 720, &case.history, "ja", "en");
        let output = outputs.last().cloned().unwrap_or_default();

        let mut ok = true;
        for req in &case.must_include {
            if !output.contains(req) {
                ok = false;
                failures.push(format!(
                    "{}: expected {:?} to include {:?}",
                    case.id, output, req
                ));
            }
        }
        let words_lower: Vec<String> = output
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_lowercase())
            .collect();
        for bad in &case.must_exclude {
            let bad_lower = bad.to_lowercase();
            let hit = if bad_lower.contains(' ') {
                output.to_lowercase().contains(&bad_lower)
            } else {
                words_lower.iter().any(|w| w == &bad_lower)
            };
            if hit {
                ok = false;
                failures.push(format!(
                    "{}: expected {:?} NOT to include {:?}",
                    case.id, output, bad
                ));
            }
        }
        if ok {
            passed += 1;
        }
        if case.category == "name_trap" {
            name_total += 1;
            if ok {
                name_exact += 1;
            }
        }
        if let (Some(group), Some(canon)) = (&case.term_group, &case.canonical_term) {
            term_groups
                .entry(group.clone())
                .or_default()
                .push(output.contains(canon));
        }
    }

    // Stop mock server cleanly.
    let _ = ureq::post(&url)
        .set("Content-Type", "application/json")
        .send_string(r#"{"model":"__stop__"}"#);
    let _ = handle.join();

    let name_exact_match = if name_total == 0 {
        1.0
    } else {
        name_exact as f64 / name_total as f64
    };
    let consistent_groups = term_groups
        .values()
        .filter(|hits| !hits.is_empty() && hits.iter().all(|&h| h))
        .count();
    let term_consistency = if term_groups.is_empty() {
        1.0
    } else {
        consistent_groups as f64 / term_groups.len() as f64
    };

    let prompts = captured_prompts.lock().unwrap().clone();
    (
        EvalReport {
            total: cases.len(),
            passed,
            name_exact_match,
            term_consistency,
            failures,
        },
        prompts,
    )
}

#[test]
fn deterministic_translation_eval_set_passes_and_reports_metrics() {
    let raw = std::fs::read_to_string(fixture_path()).expect("read translation_eval.json");
    let corpus: EvalCorpus = serde_json::from_str(&raw).expect("parse translation_eval.json");
    assert_eq!(corpus.schema_version, 1);

    // Ensure all five problem sentences from docs/prd/translation-quality.md are covered.
    for required in [
        "花村 陽介",
        "菜々子",
        "雪子に連絡を",
        "千枝に連絡を",
        "どうなってんだ一体…？",
    ] {
        assert!(
            corpus.cases.iter().any(|c| c.source == required),
            "eval corpus must include required sentence: {}",
            required
        );
    }
    for cat in ["name_trap", "idiom_trap", "pronoun_trap"] {
        assert!(
            corpus.cases.iter().any(|c| c.category == cat),
            "eval corpus must include category: {}",
            cat
        );
    }

    let (report, prompts) = run_eval(&corpus.cases);
    println!(
        "translation_eval: passed={}/{} name_exact_match={:.3} term_consistency={:.3}",
        report.passed, report.total, report.name_exact_match, report.term_consistency
    );
    assert!(
        report.failures.is_empty(),
        "translation eval failed: {:?}",
        report.failures
    );
    assert_eq!(report.passed, report.total);
    assert!((report.name_exact_match - 1.0).abs() < f64::EPSILON);
    assert!((report.term_consistency - 1.0).abs() < f64::EPSILON);
    assert!(
        !prompts.is_empty() && prompts.iter().any(|p| p.contains("Glossary:")),
        "outgoing LLM prompts must include active profile glossary context"
    );
}

#[test]
fn broken_eval_expectation_fails_evaluation() {
    let raw = std::fs::read_to_string(fixture_path()).expect("read translation_eval.json");
    let mut corpus: EvalCorpus = serde_json::from_str(&raw).expect("parse translation_eval.json");
    let chie_case = corpus
        .cases
        .iter_mut()
        .find(|c| c.source == "千枝に連絡を")
        .expect("chie case present");
    chie_case.mock_response = "Contact Ryuji".into();

    let (report, _) = run_eval(&corpus.cases);
    assert!(
        !report.failures.is_empty(),
        "mutated mistranslation must fail eval"
    );
    assert!(report.name_exact_match < 1.0);
    assert!(report.term_consistency < 1.0);
}
