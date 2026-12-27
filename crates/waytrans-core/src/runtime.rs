use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::warn;

use crate::context::{
    ContextPack, ContextStore, Role, TurnRecord, DEFAULT_CONTEXT_BUDGET_CHARS,
};
use crate::diff::{
    compute_image_signature, has_significant_change, sample_background_patch,
    sample_text_block_style,
};
use crate::engine::{
    EngineConfig, EngineEffect, EngineEvent, SceneEngine, SlotTranslationRequest,
};
use crate::layout::compute_smart_placement;
use crate::ocr::read_blocks_from_frame;
use crate::scene::{
    Epoch, Fence, ObservedBlock, PresentationStyle, SlotContent,
};
use crate::trace::{TraceEventKind, TraceLogger};
use crate::types::{
    boxes_overlap, DialogueBlock, Frame, MaskMode, OcclusionMode, OcrEngine, OverlayPresenter,
    Rect, ScreenCapture,
};
use crate::vn_layout::{
    classify_block_roles, BlockRole, ClassifiedBlock, StaticHudFilter, VnLayoutProfile,
    VnLayoutTracker,
};

const TRANSLATION_WORKER_THREADS: usize = 3;

#[derive(Debug, Clone)]
pub struct TranslationJob {
    pub fence: Fence,
    pub block: DialogueBlock,
    pub role: BlockRole,
    pub context_blocks: Vec<DialogueBlock>,
    pub classified_blocks: Vec<ClassifiedBlock>,
    pub context_pack: Option<Arc<ContextPack>>,
    pub viewport_height: i32,
    pub source_lang: String,
    pub target_lang: String,
    pub proved_speaker_slot: bool,
}

#[derive(Debug, Clone)]
pub struct TranslationOutput {
    pub translation: String,
    pub speaker: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TranslationResult {
    pub fence: Fence,
    pub translation: Option<String>,
    pub speaker: Option<String>,
    pub error: Option<String>,
}

type TranslateFn =
    Arc<dyn Fn(&TranslationJob) -> std::result::Result<TranslationOutput, String> + Send + Sync>;

struct WorkerQueue {
    jobs: VecDeque<TranslationJob>,
    cancelled_fences: HashSet<Fence>,
    cancelled_epochs: HashSet<Epoch>,
    shutdown: bool,
}

pub struct TranslationWorker {
    shared: Arc<(Mutex<WorkerQueue>, Condvar)>,
    response_rx: Receiver<TranslationResult>,
    handles: Vec<JoinHandle<()>>,
}

impl TranslationWorker {
    pub fn spawn(translator: Arc<crate::translator::TranslatorService>) -> Self {
        Self::spawn_with_fn(move |job| {
            let mut context_blocks = job.context_blocks.clone();
            let target_idx = context_blocks
                .iter()
                .position(|b| {
                    b.combined_text == job.block.combined_text
                        && b.top == job.block.top
                        && b.left == job.block.left
                })
                .or_else(|| {
                    context_blocks
                        .iter()
                        .position(|b| b.combined_text == job.block.combined_text)
                })
                .unwrap_or_else(|| {
                    context_blocks.push(job.block.clone());
                    context_blocks.len() - 1
                });
            let classified_opt = if job.classified_blocks.len() == context_blocks.len() {
                Some(job.classified_blocks.as_slice())
            } else {
                None
            };
            let translations = translator.translate_contextual_blocks_with_context_and_slots(
                &context_blocks,
                classified_opt,
                job.context_pack.as_deref(),
                job.viewport_height,
                &job.source_lang,
                &job.target_lang,
                job.proved_speaker_slot,
            );
            let translation = translations
                .get(target_idx)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if translation.is_empty() {
                return Err("empty translation".to_string());
            }
            if !translations.iter().any(|t| t.trim().is_empty()) {
                translator.save_persistent_cache();
            }
            let speaker = if job.classified_blocks.len() == context_blocks.len() {
                job.classified_blocks
                    .get(target_idx)
                    .and_then(|cb| {
                        cb.speaker.clone().or_else(|| {
                            if cb.role == BlockRole::Speaker {
                                Some(cb.block.combined_text.trim().to_string())
                            } else {
                                None
                            }
                        })
                    })
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            Ok(TranslationOutput {
                translation,
                speaker,
            })
        })
    }

    pub fn spawn_with_fn<F>(translate_fn: F) -> Self
    where
        F: Fn(&TranslationJob) -> std::result::Result<TranslationOutput, String>
            + Send
            + Sync
            + 'static,
    {
        let shared = Arc::new((
            Mutex::new(WorkerQueue {
                jobs: VecDeque::new(),
                cancelled_fences: HashSet::new(),
                cancelled_epochs: HashSet::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let func: TranslateFn = Arc::new(translate_fn);
        let (response_tx, response_rx) = mpsc::channel();
        let mut handles = Vec::with_capacity(TRANSLATION_WORKER_THREADS);
        for _ in 0..TRANSLATION_WORKER_THREADS {
            let thread_shared = Arc::clone(&shared);
            let tx = response_tx.clone();
            let func = Arc::clone(&func);
            let handle = thread::spawn(move || loop {
                let job = {
                    let (lock, cvar) = &*thread_shared;
                    let mut guard = lock.lock().unwrap();
                    loop {
                        let mut picked = None;
                        while let Some(job) = guard.jobs.pop_front() {
                            if guard.cancelled_fences.contains(&job.fence)
                                || guard.cancelled_epochs.contains(&job.fence.epoch)
                            {
                                continue;
                            }
                            picked = Some(job);
                            break;
                        }
                        if let Some(job) = picked {
                            break job;
                        }
                        if guard.shutdown {
                            return;
                        }
                        guard = cvar.wait(guard).unwrap();
                    }
                };
                let cancelled = {
                    let (lock, _) = &*thread_shared;
                    let guard = lock.lock().unwrap();
                    guard.cancelled_fences.contains(&job.fence)
                        || guard.cancelled_epochs.contains(&job.fence.epoch)
                };
                if cancelled {
                    continue;
                }
                let result = match func(&job) {
                    Ok(output) => TranslationResult {
                        fence: job.fence,
                        translation: Some(output.translation),
                        speaker: output.speaker,
                        error: None,
                    },
                    Err(error) => TranslationResult {
                        fence: job.fence,
                        translation: None,
                        speaker: None,
                        error: Some(error),
                    },
                };
                let cancelled = {
                    let (lock, _) = &*thread_shared;
                    let guard = lock.lock().unwrap();
                    guard.cancelled_fences.contains(&result.fence)
                        || guard.cancelled_epochs.contains(&result.fence.epoch)
                };
                if cancelled {
                    continue;
                }
                if tx.send(result).is_err() {
                    return;
                }
            });
            handles.push(handle);
        }
        Self {
            shared,
            response_rx,
            handles,
        }
    }

    pub fn submit(&self, job: TranslationJob) {
        let (lock, cvar) = &*self.shared;
        let mut queue = lock.lock().unwrap();
        let fence = job.fence;
        let epoch = job.fence.epoch;
        if queue.cancelled_fences.contains(&fence) || queue.cancelled_epochs.contains(&epoch) {
            return;
        }
        queue.jobs.push_back(job);
        cvar.notify_one();
    }

    pub fn cancel_fence(&self, fence: Fence) {
        let (lock, cvar) = &*self.shared;
        let mut queue = lock.lock().unwrap();
        queue.cancelled_fences.insert(fence);
        queue.jobs.retain(|job| job.fence != fence);
        cvar.notify_all();
    }

    pub fn cancel_epoch(&self, epoch: Epoch) {
        let (lock, cvar) = &*self.shared;
        let mut queue = lock.lock().unwrap();
        queue.cancelled_epochs.insert(epoch);
        queue.jobs.retain(|job| job.fence.epoch != epoch);
        cvar.notify_all();
    }

    pub fn try_recv(&self) -> Option<TranslationResult> {
        self.response_rx.try_recv().ok()
    }

    pub fn drain(&self) -> Vec<TranslationResult> {
        let mut results = Vec::new();
        while let Ok(result) = self.response_rx.try_recv() {
            results.push(result);
        }
        results
    }

    pub fn signal_shutdown(&self) {
        let (lock, cvar) = &*self.shared;
        let mut queue = lock.lock().unwrap();
        queue.shutdown = true;
        queue.jobs.clear();
        cvar.notify_all();
    }

    pub fn shutdown_and_join(mut self) {
        self.signal_shutdown();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for TranslationWorker {
    fn drop(&mut self) {
        self.signal_shutdown();
    }
}

#[derive(Debug, Clone)]
pub struct LiveSessionConfig {
    pub source_lang: String,
    pub target_lang: String,
    pub psm: i32,
    pub base_interval: Duration,
    pub min_confidence: f32,
    pub min_line_confidence: f32,
    pub pixel_settle_frames: u32,
    pub enable_static_hud_filter: bool,
    pub enable_vn_archetype_layout: bool,
    pub occlusion_mode: OcclusionMode,
}

impl LiveSessionConfig {
    pub fn new(
        source_lang: impl Into<String>,
        target_lang: impl Into<String>,
        psm: i32,
        base_interval: Duration,
    ) -> Self {
        Self {
            source_lang: source_lang.into(),
            target_lang: target_lang.into(),
            psm,
            base_interval,
            min_confidence: 30.0,
            min_line_confidence: 62.0,
            pixel_settle_frames: 0,
            enable_static_hud_filter: true,
            enable_vn_archetype_layout: false,
            occlusion_mode: OcclusionMode::Clip,
        }
    }

    pub fn with_smart_vn_pipeline(mut self, settle_frames: u32) -> Self {
        self.pixel_settle_frames = settle_frames;
        self.enable_static_hud_filter = true;
        self.enable_vn_archetype_layout = true;
        self
    }

    pub fn with_occlusion_mode(mut self, mode: OcclusionMode) -> Self {
        self.occlusion_mode = mode;
        self
    }
}

pub struct LiveSession<C, O, P> {
    capture: C,
    ocr: O,
    overlay: P,
    worker: TranslationWorker,
    config: LiveSessionConfig,
    engine: SceneEngine,
    context_store: ContextStore,
    hud_filter: StaticHudFilter,
    vn_layout: VnLayoutTracker,
    layout_profile_key: Option<String>,
    scan_w: u32,
    scan_h: u32,
    mon_w: u32,
    mon_h: u32,
    scan_offset: (i32, i32),
    last_occluding_rects: Vec<Rect>,
    last_frame_sig: Option<Vec<u8>>,
    paused: bool,
    trace: Option<TraceLogger>,
}

impl<C, O, P> LiveSession<C, O, P>
where
    C: ScreenCapture,
    O: OcrEngine,
    P: OverlayPresenter,
{
    pub fn new(
        capture: C,
        ocr: O,
        overlay: P,
        translator: Arc<crate::translator::TranslatorService>,
        config: LiveSessionConfig,
        now: Instant,
    ) -> Self {
        let worker = TranslationWorker::spawn(Arc::clone(&translator));
        Self::with_worker(capture, ocr, overlay, worker, Some(translator), config, now)
    }

    pub fn with_worker(
        capture: C,
        ocr: O,
        overlay: P,
        worker: TranslationWorker,
        translator: Option<Arc<crate::translator::TranslatorService>>,
        config: LiveSessionConfig,
        _now: Instant,
    ) -> Self {
        let (scan_x, scan_y, scan_w, scan_h) = capture.scan_geometry();
        let (mon_x, mon_y, mon_w, mon_h) = capture.monitor_geometry();
        let scan_offset = (scan_x - mon_x, scan_y - mon_y);
        let engine_config = EngineConfig {
            source_lang: config.source_lang.clone(),
            target_lang: config.target_lang.clone(),
            occlusion_mode: config.occlusion_mode,
            absence_threshold: 2,
            choice_absence_threshold: 2,
            retry_backoff: Duration::from_millis(750),
            scan_offset,
            scan_w,
            scan_h,
            mon_w,
            mon_h,
        };
        let trace = TraceLogger::from_env();
        let mut engine = SceneEngine::new(engine_config);
        engine.set_trace_enabled(trace.is_some());
        let profile = translator
            .as_ref()
            .and_then(|t| t.profile.clone())
            .unwrap_or_default();
        let layout_profile_key = (!profile.is_empty()).then(|| profile.clone());
        let vn_layout = layout_profile_key
            .as_deref()
            .and_then(|key| VnLayoutProfile::load_from_path(&VnLayoutProfile::default_path(key)).ok())
            .map(|p| VnLayoutTracker::from_profile(p, 12))
            .unwrap_or_default();
        Self {
            capture,
            ocr,
            overlay,
            worker,
            config,
            engine,
            context_store: ContextStore::for_profile(profile),
            hud_filter: StaticHudFilter::default(),
            vn_layout,
            layout_profile_key,
            scan_w,
            scan_h,
            mon_w,
            mon_h,
            scan_offset,
            last_occluding_rects: Vec::new(),
            last_frame_sig: None,
            paused: false,
            trace,
        }
    }

    pub fn with_trace_logger(mut self, trace: Option<TraceLogger>) -> Self {
        self.engine.set_trace_enabled(trace.is_some());
        self.trace = trace;
        self
    }

    pub fn engine(&self) -> &SceneEngine {
        &self.engine
    }

    pub fn context_store(&self) -> &ContextStore {
        &self.context_store
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn is_idle(&self) -> bool {
        !self
            .engine
            .slots()
            .iter()
            .any(|slot| slot.content.pending().is_some())
    }

    pub fn set_paused(&mut self, paused: bool) -> bool {
        if self.paused == paused {
            return false;
        }
        self.paused = paused;
        let effects = self.step_engine(EngineEvent::PausedChanged { paused }, Instant::now());
        self.apply_effects(effects);
        true
    }

    pub fn step_once(&mut self, now: Instant) -> Duration {
        if self.paused {
            return Duration::from_millis(100);
        }
        self.drain_translations(now);
        self.sync_geometry(now);
        self.sync_occlusion(now);

        let frame = match self.capture.capture() {
            Ok(frame) => frame,
            Err(err) => {
                warn!("Capture failed: {err}");
                let effects = self.step_engine(EngineEvent::Tick, now);
                self.apply_effects(effects);
                return self.next_delay();
            }
        };
        let img_sig = compute_image_signature(&frame, &[]);
        let frame_changed = self
            .last_frame_sig
            .as_ref()
            .map(|prev| has_significant_change(prev, &img_sig, 450, 12, 8))
            .unwrap_or(true);
        if frame_changed {
            self.last_frame_sig = Some(img_sig);
            let masks = self.ocr_masks();
            match self.read_observed_blocks(&frame, &masks) {
                Ok(blocks) => {
                    let event = EngineEvent::OcrObserved {
                        epoch: self.engine.epoch(),
                        blocks,
                        viewport_w: frame.width as i32,
                        viewport_h: frame.height as i32,
                    };
                    let effects = self.step_engine(event, now);
                    self.apply_effects(effects);
                }
                Err(err) => {
                    warn!("OCR failed: {err}");
                }
            }
        } else {
            let effects = self.step_engine(EngineEvent::Tick, now);
            self.apply_effects(effects);
        }
        self.next_delay()
    }

    fn drain_translations(&mut self, now: Instant) {
        let results = self.worker.drain();
        for result in results {
            let event = if let Some(reason) = result.error {
                EngineEvent::TranslationFailed {
                    fence: result.fence,
                    reason,
                }
            } else {
                EngineEvent::TranslationCompleted {
                    fence: result.fence,
                    translation: result.translation.unwrap_or_default(),
                    speaker: result.speaker,
                }
            };
            let effects = self.step_engine(event, now);
            self.apply_effects(effects);
        }
    }

    fn step_engine(&mut self, event: EngineEvent, now: Instant) -> Vec<EngineEffect> {
        let effects = self.engine.step(event, now);
        self.flush_trace();
        effects
    }

    fn flush_trace(&mut self) {
        let events: Vec<TraceEventKind> = self.engine.drain_trace();
        if events.is_empty() {
            return;
        }
        if let Some(trace) = self.trace.as_ref() {
            for event in events {
                trace.record(event);
            }
        }
    }

    fn apply_effects(&mut self, effects: Vec<EngineEffect>) {
        for effect in effects {
            match effect {
                EngineEffect::RequestTranslation(req) => {
                    self.submit_request(req);
                }
                EngineEffect::CancelTranslation(fence) => {
                    self.worker.cancel_fence(fence);
                }
                EngineEffect::CancelEpoch(epoch) => {
                    self.worker.cancel_epoch(epoch);
                }
                EngineEffect::Present(plan) => {
                    let _ = self.overlay.present(plan);
                }
                EngineEffect::RecordTurn {
                    speaker,
                    source,
                    translation,
                } => {
                    let role = self
                        .engine
                        .slots()
                        .iter()
                        .find(|slot| {
                            slot.content
                                .displayed()
                                .map(|d| d.source.raw_text == source)
                                .unwrap_or(false)
                                || slot
                                    .content
                                    .pending()
                                    .map(|p| p.source.raw_text == source)
                                    .unwrap_or(false)
                        })
                        .map(|slot| Role::from_role_str(slot.role.as_str()))
                        .unwrap_or(Role::Dialogue);
                    let scene_gen = self.engine.epoch().0;
                    let speaker = speaker.filter(|s| !s.trim().is_empty());
                    self.context_store.observe(vec![TurnRecord {
                        scene_gen,
                        speaker,
                        role,
                        source,
                        translation,
                    }]);
                }
            }
        }
    }

    fn submit_request(&mut self, req: SlotTranslationRequest) {
        let present_speakers = present_speakers_from_classified(&req.classified_blocks);
        let context_pack = self.context_store.assemble(
            &present_speakers,
            req.fence.epoch.0,
            DEFAULT_CONTEXT_BUDGET_CHARS,
        );
        let job = TranslationJob {
            fence: req.fence,
            block: req.block,
            role: req.role,
            context_blocks: req.context_blocks,
            classified_blocks: req.classified_blocks,
            context_pack: Some(context_pack),
            viewport_height: req.viewport_height,
            source_lang: self.config.source_lang.clone(),
            target_lang: self.config.target_lang.clone(),
            proved_speaker_slot: self.vn_layout.has_proved_speaker_slot(),
        };
        self.worker.submit(job);
    }

    fn sync_geometry(&mut self, now: Instant) {
        let (scan_x, scan_y, scan_w, scan_h) = self.capture.scan_geometry();
        let (mon_x, mon_y, mon_w, mon_h) = self.capture.monitor_geometry();
        let scan_offset = (scan_x - mon_x, scan_y - mon_y);
        if scan_offset == self.scan_offset
            && scan_w == self.scan_w
            && scan_h == self.scan_h
            && mon_w == self.mon_w
            && mon_h == self.mon_h
        {
            return;
        }
        let resized = scan_w != self.scan_w
            || scan_h != self.scan_h
            || mon_w != self.mon_w
            || mon_h != self.mon_h;
        self.scan_w = scan_w;
        self.scan_h = scan_h;
        self.mon_w = mon_w;
        self.mon_h = mon_h;
        self.scan_offset = scan_offset;
        if resized {
            self.hud_filter.reset();
            self.vn_layout.reset();
            self.last_frame_sig = None;
            let event = EngineEvent::WindowResized {
                scan_offset,
                scan_w,
                scan_h,
                mon_w,
                mon_h,
            };
            let effects = self.step_engine(event, now);
            self.apply_effects(effects);
        } else {
            let event = EngineEvent::WindowMoved {
                scan_offset,
                mon_w,
                mon_h,
            };
            let effects = self.step_engine(event, now);
            self.apply_effects(effects);
        }
    }

    fn sync_occlusion(&mut self, now: Instant) {
        let (occluding_rects, target_focused) = match self.config.occlusion_mode {
            OcclusionMode::Off => (Vec::new(), true),
            OcclusionMode::Clip => (self.capture.occluding_rects(), true),
            OcclusionMode::Hide => (
                self.capture.occluding_rects(),
                self.capture.target_window_focused(),
            ),
        };
        self.last_occluding_rects = occluding_rects.clone();
        let effects = self.step_engine(
            EngineEvent::OcclusionChanged {
                occluding_rects,
                target_focused,
            },
            now,
        );
        self.apply_effects(effects);
    }

    fn ocr_masks(&self) -> Vec<Rect> {
        self.last_occluding_rects
            .iter()
            .map(|rect| rect.translated(-self.scan_offset.0, -self.scan_offset.1))
            .collect()
    }

    fn is_layout_occluded(
        &self,
        blocks: &[DialogueBlock],
        viewport_w: i32,
        viewport_h: i32,
    ) -> bool {
        if self.config.occlusion_mode == OcclusionMode::Off || self.last_occluding_rects.is_empty() {
            return false;
        }
        let scan_occ: Vec<Rect> = self
            .last_occluding_rects
            .iter()
            .map(|r| r.translated(-self.scan_offset.0, -self.scan_offset.1))
            .collect();
        if let Some(slot) = self.vn_layout.dialogue_slot() {
            let slot_rect = slot.rect.to_pixels(viewport_w, viewport_h);
            if scan_occ.iter().any(|&occ| boxes_overlap(slot_rect, occ, 0)) {
                return true;
            }
        }
        if let Some(slot) = self.vn_layout.speaker_slot() {
            let slot_rect = slot.rect.to_pixels(viewport_w, viewport_h);
            if scan_occ.iter().any(|&occ| boxes_overlap(slot_rect, occ, 0)) {
                return true;
            }
        }
        blocks
            .iter()
            .any(|b| scan_occ.iter().any(|&occ| boxes_overlap(b.rect(), occ, 0)))
    }

    fn read_observed_blocks(
        &mut self,
        frame: &Frame,
        ocr_masks: &[Rect],
    ) -> crate::types::Result<Vec<ObservedBlock>> {
        let raw = read_blocks_from_frame(
            &self.ocr,
            frame,
            &self.config.source_lang,
            self.config.psm,
            ocr_masks,
            self.config.min_confidence,
            self.config.min_line_confidence,
        )?;
        let mut blocks = raw;
        if self.config.enable_static_hud_filter {
            blocks = self.hud_filter.filter_scene(
                blocks,
                self.mon_w as i32,
                self.mon_h as i32,
                self.scan_offset,
            );
        }
        let frame_occluded = self.is_layout_occluded(
            &blocks,
            frame.width as i32,
            frame.height as i32,
        );
        let classified = if self.config.enable_vn_archetype_layout {
            let arch = self.vn_layout.classify_with_occlusion(
                blocks,
                frame.width as i32,
                frame.height as i32,
                frame_occluded,
            );
            if self.vn_layout.profile_dirty() {
                if let Some(ref key) = self.layout_profile_key {
                    let _ = self
                        .vn_layout
                        .to_profile(key)
                        .save_to_path(&VnLayoutProfile::default_path(key));
                }
                self.vn_layout.clear_profile_dirty();
            }
            arch.into_classified_blocks()
        } else {
            classify_block_roles(&blocks, frame.height as i32)
        };
        Ok(classified
            .into_iter()
            .map(|cb| {
                let mask_mode = MaskMode::from_role(cb.role.as_str());
                let sampled_style = sample_text_block_style(frame, cb.block.rect());
                let bg_patch = if mask_mode != MaskMode::Ignore {
                    sample_background_patch(frame, cb.block.rect()).map(Arc::new)
                } else {
                    None
                };
                let style = PresentationStyle {
                    bg_patch,
                    bg_rgba: sampled_style.map(|s| s.bg_rgba),
                    bg_gradient: sampled_style.and_then(|s| s.bg_gradient),
                    text_style: sampled_style,
                    mask_mode,
                };
                ObservedBlock {
                    block: cb.block,
                    role: cb.role,
                    style,
                }
            })
            .collect())
    }

    fn next_delay(&self) -> Duration {
        let pending = self
            .engine
            .slots()
            .iter()
            .any(|slot| slot.content.pending().is_some());
        let active = self
            .engine
            .slots()
            .iter()
            .any(|slot| slot.content.displayed().is_some());
        let failed = self
            .engine
            .slots()
            .iter()
            .any(|slot| matches!(slot.content, SlotContent::Failed { .. }));
        if pending {
            self.config
                .base_interval
                .min(Duration::from_millis(8))
        } else if active || failed {
            self.config
                .base_interval
                .min(Duration::from_millis(16))
        } else {
            self.config.base_interval
        }
    }

    pub fn shutdown(&mut self) {
        self.worker.signal_shutdown();
        self.overlay.shutdown();
    }
}

fn present_speakers_from_classified(classified: &[ClassifiedBlock]) -> Vec<String> {
    let mut speakers = Vec::new();
    for cb in classified {
        let candidate = if cb.role == BlockRole::Speaker {
            Some(cb.block.combined_text.trim())
        } else {
            cb.speaker.as_deref().map(str::trim)
        };
        if let Some(sp) = candidate {
            if !sp.is_empty() && !speakers.iter().any(|existing| existing == sp) {
                speakers.push(sp.to_string());
            }
        }
    }
    speakers
}

pub fn build_translation_request_context(
    request: &SlotTranslationRequest,
    context_store: &ContextStore,
    proved_speaker_slot: bool,
    source_lang: String,
    target_lang: String,
) -> TranslationJob {
    let present_speakers = present_speakers_from_classified(&request.classified_blocks);
    let context_pack = context_store.assemble(
        &present_speakers,
        request.fence.epoch.0,
        DEFAULT_CONTEXT_BUDGET_CHARS,
    );
    TranslationJob {
        fence: request.fence,
        block: request.block.clone(),
        role: request.role,
        context_blocks: request.context_blocks.clone(),
        classified_blocks: request.classified_blocks.clone(),
        context_pack: Some(context_pack),
        viewport_height: request.viewport_height,
        source_lang,
        target_lang,
        proved_speaker_slot,
    }
}

pub fn placement_for_block(
    block: &DialogueBlock,
    translation: &str,
    mon_w: u32,
    mon_h: u32,
    scan_offset: (i32, i32),
) -> (i32, i32, i32, i32, i32) {
    compute_smart_placement(
        block,
        translation,
        mon_w as i32,
        mon_h as i32,
        scan_offset,
    )
}
