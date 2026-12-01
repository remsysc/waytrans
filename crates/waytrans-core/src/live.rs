use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::translator::TranslatorService;
use crate::types::{DialogueBlock, DialogueTurn, OverlayStyle};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivePhase {
    Paused,
    Idle,
    Stabilizing,
    Translating { scene_gen: u64 },
    Displaying,
}

#[derive(Debug, Clone)]
pub struct LiveLoopState {
    pub phase: LivePhase,
    pub scene_gen: u64,
    pub active_style: OverlayStyle,
    pub captures_own_overlay: bool,
    pub last_img_sig: Option<Vec<u8>>,
    pub last_text_hash: String,
    pub pending_scan: bool,
    pub needs_followup_scan: bool,
    pub next_retry_at: Option<Instant>,
    pub next_inplace_peek_at: Instant,
    pub inplace_peek_backoff_secs: f64,
    pub last_intrusion_sig: String,
    pub in_flight_key: Option<(u64, String)>,
}

impl LiveLoopState {
    pub fn new(style: OverlayStyle, now: Instant) -> Self {
        Self {
            phase: LivePhase::Idle,
            scene_gen: 0,
            active_style: style,
            captures_own_overlay: true,
            last_img_sig: None,
            last_text_hash: String::new(),
            pending_scan: false,
            needs_followup_scan: false,
            next_retry_at: None,
            next_inplace_peek_at: now,
            inplace_peek_backoff_secs: 0.0,
            last_intrusion_sig: String::new(),
            in_flight_key: None,
        }
    }

    pub fn with_captures_own_overlay(mut self, captures_own_overlay: bool) -> Self {
        self.captures_own_overlay = captures_own_overlay;
        self
    }

    pub fn should_mask_overlay(&self) -> bool {
        self.captures_own_overlay
    }

    pub fn should_peek_inplace(&self, has_subtitles: bool, now: Instant) -> bool {
        self.captures_own_overlay
            && self.active_style == OverlayStyle::Inplace
            && has_subtitles
            && now >= self.next_inplace_peek_at
    }

    pub fn post_render_settle_delay(&self) -> Option<Duration> {
        if self.captures_own_overlay {
            Some(Duration::from_millis(85))
        } else {
            None
        }
    }

    pub fn is_paused(&self) -> bool {
        self.phase == LivePhase::Paused
    }

    pub fn pause(&mut self) -> bool {
        if self.phase == LivePhase::Paused {
            return false;
        }
        self.phase = LivePhase::Paused;
        self.scene_gen = self.scene_gen.wrapping_add(1);
        self.in_flight_key = None;
        true
    }

    pub fn resume(&mut self) -> bool {
        if self.phase != LivePhase::Paused {
            return false;
        }
        self.phase = LivePhase::Idle;
        self.last_img_sig = None;
        self.last_text_hash.clear();
        self.in_flight_key = None;
        true
    }

    pub fn set_style(&mut self, style: OverlayStyle) -> bool {
        if self.active_style == style {
            return false;
        }
        self.active_style = style;
        self.scene_gen = self.scene_gen.wrapping_add(1);
        if self.phase != LivePhase::Paused {
            self.phase = LivePhase::Idle;
        }
        self.last_img_sig = None;
        self.last_text_hash.clear();
        self.in_flight_key = None;
        self.pending_scan = false;
        self.needs_followup_scan = false;
        self.next_retry_at = None;
        self.last_intrusion_sig.clear();
        true
    }

    pub fn must_scan(&self, now: Instant) -> bool {
        self.pending_scan
            || self.needs_followup_scan
            || self.next_retry_at.map(|t| now >= t).unwrap_or(false)
    }

    pub fn on_scene_cleared(&mut self) {
        self.scene_gen = self.scene_gen.wrapping_add(1);
        self.in_flight_key = None;
        if self.phase != LivePhase::Paused {
            self.phase = if self.pending_scan {
                LivePhase::Stabilizing
            } else {
                LivePhase::Idle
            };
        }
    }

    pub fn begin_translation(&mut self, request_sig: String) -> Option<u64> {
        if let Some((_, ref active_sig)) = self.in_flight_key {
            if active_sig == &request_sig {
                return None;
            }
        }
        self.scene_gen = self.scene_gen.wrapping_add(1);
        let gen = self.scene_gen;
        self.in_flight_key = Some((gen, request_sig));
        if self.phase != LivePhase::Paused {
            self.phase = LivePhase::Translating { scene_gen: gen };
        }
        Some(gen)
    }

    pub fn accept_translation(
        &mut self,
        response_gen: u64,
        any_failed: bool,
        has_subtitles: bool,
        now: Instant,
    ) -> bool {
        if response_gen != self.scene_gen {
            return false;
        }
        self.in_flight_key = None;
        if any_failed {
            self.next_retry_at = Some(now + Duration::from_millis(750));
            self.needs_followup_scan = true;
        } else {
            self.next_retry_at = None;
        }
        if self.phase != LivePhase::Paused {
            self.phase = if has_subtitles {
                LivePhase::Displaying
            } else if self.pending_scan {
                LivePhase::Stabilizing
            } else {
                LivePhase::Idle
            };
        }
        true
    }

    pub fn update_after_reconcile(
        &mut self,
        pending_scan: bool,
        needs_followup_scan: bool,
        has_subtitles: bool,
    ) {
        self.pending_scan = pending_scan;
        self.needs_followup_scan = needs_followup_scan;
        if self.phase == LivePhase::Paused {
            return;
        }
        if let Some((gen, _)) = self.in_flight_key {
            self.phase = LivePhase::Translating { scene_gen: gen };
        } else if pending_scan {
            self.phase = LivePhase::Stabilizing;
        } else if has_subtitles {
            self.phase = LivePhase::Displaying;
        } else {
            self.phase = LivePhase::Idle;
        }
    }

    pub fn next_poll_delay(&self, base_interval: Duration) -> Duration {
        let fast = matches!(self.phase, LivePhase::Translating { .. })
            || self.pending_scan
            || self.needs_followup_scan;
        if fast {
            base_interval.min(Duration::from_millis(30))
        } else {
            base_interval
        }
    }

    pub fn record_peek_backoff(&mut self, now: Instant) {
        self.inplace_peek_backoff_secs = (self.inplace_peek_backoff_secs * 2.0).max(1.2).min(6.0);
        self.next_inplace_peek_at =
            now + Duration::from_secs_f64(self.inplace_peek_backoff_secs);
    }

    pub fn record_render_committed(&mut self, now: Instant, has_subtitles: bool) {
        self.inplace_peek_backoff_secs = 0.0;
        self.last_intrusion_sig.clear();
        self.next_inplace_peek_at =
            if self.active_style == OverlayStyle::Inplace && has_subtitles {
                now + Duration::from_millis(400)
            } else {
                now
            };
    }
}

#[derive(Debug, Clone)]
pub struct PendingTranslationBlock {
    pub block: DialogueBlock,
    pub patch_sig: Option<Vec<u8>>,
    pub border_sig: Option<Vec<u8>>,
    pub bg_rgba: Option<[u8; 4]>,
}

#[derive(Debug, Clone)]
pub struct TranslationRequest {
    pub scene_gen: u64,
    pub context_blocks: Vec<DialogueBlock>,
    pub new_blocks: Vec<PendingTranslationBlock>,
    pub viewport_height: i32,
    pub dialogue_history: Vec<DialogueTurn>,
    pub source_lang: String,
    pub target_lang: String,
    pub style: OverlayStyle,
}

#[derive(Debug, Clone)]
pub struct TranslationResponse {
    pub scene_gen: u64,
    pub context_blocks: Vec<DialogueBlock>,
    pub new_blocks: Vec<PendingTranslationBlock>,
    pub translations: Vec<String>,
    pub viewport_height: i32,
    pub style: OverlayStyle,
}

struct WorkerSlot {
    pending: Option<TranslationRequest>,
    shutdown: bool,
}

pub struct TranslationWorker {
    shared: Arc<(Mutex<WorkerSlot>, Condvar)>,
    latest_gen: Arc<AtomicU64>,
    response_rx: mpsc::Receiver<TranslationResponse>,
    handle: Option<JoinHandle<()>>,
}

impl TranslationWorker {
    pub fn spawn(translator: Arc<TranslatorService>) -> Self {
        Self::spawn_with_fn(move |req| {
            translator.translate_contextual_blocks(
                &req.context_blocks,
                req.viewport_height,
                &req.dialogue_history,
                &req.source_lang,
                &req.target_lang,
            )
        })
    }

    pub fn spawn_with_fn<F>(translate_fn: F) -> Self
    where
        F: Fn(&TranslationRequest) -> Vec<String> + Send + 'static,
    {
        let shared = Arc::new((
            Mutex::new(WorkerSlot {
                pending: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let latest_gen = Arc::new(AtomicU64::new(0));
        let (response_tx, response_rx) = mpsc::channel();

        let thread_shared = Arc::clone(&shared);
        let thread_gen = Arc::clone(&latest_gen);
        let handle = thread::spawn(move || loop {
            let req = {
                let (lock, cvar) = &*thread_shared;
                let mut slot = lock.lock().unwrap();
                while slot.pending.is_none() && !slot.shutdown {
                    slot = cvar.wait(slot).unwrap();
                }
                if slot.shutdown {
                    return;
                }
                slot.pending.take().unwrap()
            };

            if req.scene_gen < thread_gen.load(Ordering::Acquire) {
                continue;
            }

            let translations = translate_fn(&req);
            if req.scene_gen != thread_gen.load(Ordering::Acquire) {
                continue;
            }

            let resp = TranslationResponse {
                scene_gen: req.scene_gen,
                context_blocks: req.context_blocks,
                new_blocks: req.new_blocks,
                translations,
                viewport_height: req.viewport_height,
                style: req.style,
            };
            if response_tx.send(resp).is_err() {
                return;
            }
        });

        Self {
            shared,
            latest_gen,
            response_rx,
            handle: Some(handle),
        }
    }

    pub fn submit(&self, req: TranslationRequest) {
        self.latest_gen.fetch_max(req.scene_gen, Ordering::Release);
        let (lock, cvar) = &*self.shared;
        let mut slot = lock.lock().unwrap();
        slot.pending = Some(req);
        cvar.notify_one();
    }

    pub fn cancel_below(&self, min_gen: u64) {
        self.latest_gen.fetch_max(min_gen, Ordering::Release);
        let (lock, _) = &*self.shared;
        let mut slot = lock.lock().unwrap();
        if let Some(ref req) = slot.pending {
            if req.scene_gen < min_gen {
                slot.pending = None;
            }
        }
    }

    pub fn try_recv_latest(&self) -> Option<TranslationResponse> {
        let mut latest = None;
        while let Ok(resp) = self.response_rx.try_recv() {
            latest = Some(resp);
        }
        latest
    }

    pub fn signal_shutdown(&self) {
        let (lock, cvar) = &*self.shared;
        let mut slot = lock.lock().unwrap();
        slot.shutdown = true;
        slot.pending = None;
        cvar.notify_all();
    }

    pub fn shutdown_and_join(mut self) {
        self.signal_shutdown();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TranslationWorker {
    fn drop(&mut self) {
        self.signal_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OcrLine;

    fn sample_block(text: &str) -> DialogueBlock {
        let line = OcrLine {
            text: text.to_string(),
            left: 100,
            top: 800,
            width: 300,
            height: 32,
            conf: 95.0,
        };
        DialogueBlock {
            lines: vec![line],
            left: 100,
            top: 800,
            right: 400,
            bottom: 832,
            combined_text: text.to_string(),
            avg_line_height: 32,
        }
    }

    fn sample_request(scene_gen: u64, text: &str) -> TranslationRequest {
        let blk = sample_block(text);
        TranslationRequest {
            scene_gen,
            context_blocks: vec![blk.clone()],
            new_blocks: vec![PendingTranslationBlock {
                block: blk,
                patch_sig: None,
                border_sig: None,
                bg_rgba: None,
            }],
            viewport_height: 1080,
            dialogue_history: Vec::new(),
            source_lang: "ja".to_string(),
            target_lang: "en".to_string(),
            style: OverlayStyle::Inplace,
        }
    }

    #[test]
    fn drops_stale_generation_translation_after_scene_clear() {
        let now = Instant::now();
        let mut state = LiveLoopState::new(OverlayStyle::Inplace, now);
        let gen1 = state.begin_translation("line-1".to_string()).unwrap();
        assert_eq!(gen1, 1);
        assert_eq!(state.phase, LivePhase::Translating { scene_gen: 1 });

        state.on_scene_cleared();
        assert_eq!(state.scene_gen, 2);
        assert_eq!(state.phase, LivePhase::Idle);
        assert!(state.in_flight_key.is_none());
        assert!(!state.accept_translation(gen1, false, true, now));

        let worker = TranslationWorker::spawn_with_fn(|req| {
            thread::sleep(Duration::from_millis(60));
            vec![format!("tx:{}", req.context_blocks[0].combined_text)]
        });
        worker.submit(sample_request(gen1, "おはよう"));
        thread::sleep(Duration::from_millis(15));
        worker.cancel_below(state.scene_gen);
        thread::sleep(Duration::from_millis(80));
        assert!(worker.try_recv_latest().is_none());
        worker.shutdown_and_join();
    }

    #[test]
    fn transitions_live_loop_state_without_stuck_flags() {
        let now = Instant::now();
        let mut state = LiveLoopState::new(OverlayStyle::Inplace, now);
        assert_eq!(state.phase, LivePhase::Idle);

        state.update_after_reconcile(true, false, false);
        assert_eq!(state.phase, LivePhase::Stabilizing);
        assert!(state.must_scan(now));

        let gen = state.begin_translation("sig-a".to_string()).unwrap();
        assert!(state.begin_translation("sig-a".to_string()).is_none());
        state.update_after_reconcile(false, false, false);
        assert_eq!(state.phase, LivePhase::Translating { scene_gen: gen });
        assert_eq!(
            state.next_poll_delay(Duration::from_millis(150)),
            Duration::from_millis(30)
        );

        assert!(state.accept_translation(gen, false, true, now));
        assert_eq!(state.phase, LivePhase::Displaying);
        assert!(state.in_flight_key.is_none());
        assert!(state.next_retry_at.is_none());

        assert!(state.pause());
        assert!(state.is_paused());
        assert!(!state.pause());
        assert!(state.resume());
        assert_eq!(state.phase, LivePhase::Idle);

        assert!(state.set_style(OverlayStyle::Above));
        assert_eq!(state.active_style, OverlayStyle::Above);
        assert!(!state.pending_scan);
        assert!(!state.needs_followup_scan);
        assert!(state.next_retry_at.is_none());
        assert!(state.in_flight_key.is_none());
    }

    #[test]
    fn worker_latest_wins_skips_superseded_requests() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);

        let worker = TranslationWorker::spawn_with_fn(move |req| {
            if req.scene_gen == 1 {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            vec![format!("gen-{}", req.scene_gen)]
        });

        worker.submit(sample_request(1, "first"));
        started_rx.recv().unwrap();

        worker.submit(sample_request(2, "second"));
        worker.submit(sample_request(3, "third"));
        release_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut received = Vec::new();
        while Instant::now() < deadline {
            if let Some(resp) = worker.try_recv_latest() {
                received.push(resp);
                if received.last().map(|r| r.scene_gen) == Some(3) {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(received.len(), 1);
        assert_eq!(received[0].scene_gen, 3);
        assert_eq!(received[0].translations, vec!["gen-3"]);
        worker.shutdown_and_join();
    }

    #[test]
    fn skips_masking_and_peek_when_capture_excludes_overlay() {
        let now = Instant::now();
        let state = LiveLoopState::new(OverlayStyle::Inplace, now).with_captures_own_overlay(false);
        assert!(!state.should_mask_overlay());
        assert!(!state.should_peek_inplace(true, now));
        assert!(state.post_render_settle_delay().is_none());

        let legacy = LiveLoopState::new(OverlayStyle::Inplace, now);
        assert!(legacy.should_mask_overlay());
        assert!(legacy.should_peek_inplace(true, now));
        assert_eq!(
            legacy.post_render_settle_delay(),
            Some(Duration::from_millis(85))
        );
    }
}
