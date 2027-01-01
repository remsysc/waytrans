use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::warn;

use crate::context::{
    default_context_cache_path, summarize_turns_locally, ContextPack, ContextStore, Role,
    TurnRecord, DEFAULT_CONTEXT_BUDGET_CHARS,
};
use crate::diff::{
    compute_image_signature, has_significant_change, patch_changed_only_by_inverted_luma_transform,
    patch_changed_only_by_luma_transform, region_patch_signature, sample_background_patch,
    sample_text_block_style,
};
use crate::engine::{
    EngineConfig, EngineEffect, EngineEvent, SceneEngine, SlotTranslationRequest,
};
use crate::layout::{compute_smart_placement, is_cjk_char};
use crate::ocr::read_blocks_from_frame;
use crate::scene::{
    Epoch, Fence, ObservedBlock, PresentationStyle, SlotContent, SlotId,
};
use crate::settle::{
    compute_dirty_rect_excluding, has_change_outside_rects, union_rect, PixelSettleGate,
    SettleDecision,
};
use crate::trace::{TraceEventKind, TraceLogger};
use crate::types::{
    boxes_overlap, BackgroundPatch, DialogueBlock, Frame, MaskMode, OcclusionMode, OcrEngine,
    OverlayPresenter, Rect, ScreenCapture, TextBlockStyle,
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
pub struct BatchSlotTarget {
    pub fence: Fence,
    pub block: DialogueBlock,
    pub role: BlockRole,
    pub target_idx: usize,
}

#[derive(Debug, Clone)]
pub struct TranslationBatchJob {
    pub context_blocks: Vec<DialogueBlock>,
    pub classified_blocks: Vec<ClassifiedBlock>,
    pub context_pack: Option<Arc<ContextPack>>,
    pub viewport_height: i32,
    pub source_lang: String,
    pub target_lang: String,
    pub proved_speaker_slot: bool,
    pub targets: Vec<BatchSlotTarget>,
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

type BatchTranslateFn = Arc<
    dyn Fn(&TranslationBatchJob) -> std::result::Result<Vec<TranslationOutput>, String>
        + Send
        + Sync,
>;

#[derive(Clone)]
enum WorkerMode {
    PerTarget(TranslateFn),
    PerBatch(BatchTranslateFn),
}

struct WorkerQueue {
    jobs: VecDeque<TranslationBatchJob>,
    cancelled_fences: HashSet<Fence>,
    cancelled_epochs: HashSet<Epoch>,
    active_fences: HashSet<Fence>,
    active_epochs: HashSet<Epoch>,
    shutdown: bool,
}

impl WorkerQueue {
    fn fence_cancelled(&self, fence: Fence) -> bool {
        self.cancelled_fences.contains(&fence) || self.cancelled_epochs.contains(&fence.epoch)
    }

    fn activate(&mut self, fences: &[Fence]) {
        for fence in fences {
            self.active_fences.insert(*fence);
            self.active_epochs.insert(fence.epoch);
        }
    }

    fn deactivate(&mut self, fences: &[Fence]) {
        for fence in fences {
            self.active_fences.remove(fence);
            if !self
                .active_fences
                .iter()
                .any(|active| active.epoch == fence.epoch)
            {
                self.active_epochs.remove(&fence.epoch);
            }
        }
        self.prune_cancelled();
    }

    fn prune_cancelled(&mut self) {
        let queued_fences: HashSet<Fence> = self
            .jobs
            .iter()
            .flat_map(|job| job.targets.iter().map(|target| target.fence))
            .collect();
        let queued_epochs: HashSet<Epoch> = self
            .jobs
            .iter()
            .flat_map(|job| job.targets.iter().map(|target| target.fence.epoch))
            .collect();
        self.cancelled_fences
            .retain(|fence| self.active_fences.contains(fence) || queued_fences.contains(fence));
        self.cancelled_epochs
            .retain(|epoch| self.active_epochs.contains(epoch) || queued_epochs.contains(epoch));
    }
}

pub struct TranslationWorker {
    shared: Arc<(Mutex<WorkerQueue>, Condvar)>,
    response_rx: Receiver<TranslationResult>,
    handles: Vec<JoinHandle<()>>,
}

fn completed_result(fence: Fence, output: TranslationOutput) -> TranslationResult {
    if output.translation.trim().is_empty() {
        TranslationResult {
            fence,
            translation: None,
            speaker: None,
            error: Some("empty translation".to_string()),
        }
    } else {
        TranslationResult {
            fence,
            translation: Some(output.translation),
            speaker: output.speaker,
            error: None,
        }
    }
}

fn error_results(fences: &[Fence], error: String) -> Vec<TranslationResult> {
    fences
        .iter()
        .map(|fence| TranslationResult {
            fence: *fence,
            translation: None,
            speaker: None,
            error: Some(error.clone()),
        })
        .collect()
}

fn send_results(
    shared: &Arc<(Mutex<WorkerQueue>, Condvar)>,
    tx: &mpsc::Sender<TranslationResult>,
    active_fences: &[Fence],
    results: Vec<TranslationResult>,
) -> bool {
    let (lock, _) = &**shared;
    let mut queue = lock.lock().unwrap();
    let mut failed = false;
    for result in results {
        if queue.fence_cancelled(result.fence) {
            continue;
        }
        if tx.send(result).is_err() {
            failed = true;
            break;
        }
    }
    queue.deactivate(active_fences);
    failed
}

fn worker_loop(
    shared: Arc<(Mutex<WorkerQueue>, Condvar)>,
    tx: mpsc::Sender<TranslationResult>,
    mode: WorkerMode,
) {
    match mode {
        WorkerMode::PerTarget(func) => loop {
            let (batch, target) = {
                let (lock, cvar) = &*shared;
                let mut queue = lock.lock().unwrap();
                loop {
                    let mut picked = None;
                    while let Some(mut job) = queue.jobs.pop_front() {
                        job.targets
                            .retain(|target| !queue.fence_cancelled(target.fence));
                        if job.targets.is_empty() {
                            continue;
                        }
                        let target = job.targets.remove(0);
                        if !job.targets.is_empty() {
                            queue.jobs.push_front(job.clone());
                            cvar.notify_one();
                        }
                        queue.activate(&[target.fence]);
                        picked = Some((job, target));
                        break;
                    }
                    if let Some(picked) = picked {
                        break picked;
                    }
                    if queue.shutdown {
                        return;
                    }
                    queue = cvar.wait(queue).unwrap();
                }
            };
            let job = TranslationJob {
                fence: target.fence,
                block: target.block,
                role: target.role,
                context_blocks: batch.context_blocks,
                classified_blocks: batch.classified_blocks,
                context_pack: batch.context_pack,
                viewport_height: batch.viewport_height,
                source_lang: batch.source_lang,
                target_lang: batch.target_lang,
                proved_speaker_slot: batch.proved_speaker_slot,
            };
            let result = match func(&job) {
                Ok(output) => completed_result(job.fence, output),
                Err(error) => TranslationResult {
                    fence: job.fence,
                    translation: None,
                    speaker: None,
                    error: Some(error),
                },
            };
            if send_results(&shared, &tx, &[job.fence], vec![result]) {
                return;
            }
        },
        WorkerMode::PerBatch(func) => loop {
            let (batch, fences) = {
                let (lock, cvar) = &*shared;
                let mut queue = lock.lock().unwrap();
                loop {
                    let mut picked = None;
                    while let Some(mut job) = queue.jobs.pop_front() {
                        job.targets
                            .retain(|target| !queue.fence_cancelled(target.fence));
                        if job.targets.is_empty() {
                            continue;
                        }
                        let fences: Vec<Fence> = job.targets.iter().map(|t| t.fence).collect();
                        queue.activate(&fences);
                        picked = Some((job, fences));
                        break;
                    }
                    if let Some(picked) = picked {
                        break picked;
                    }
                    if queue.shutdown {
                        return;
                    }
                    queue = cvar.wait(queue).unwrap();
                }
            };
            let results = match func(&batch) {
                Ok(outputs) => batch
                    .targets
                    .iter()
                    .enumerate()
                    .map(|(idx, target)| match outputs.get(idx) {
                        Some(output) => completed_result(target.fence, output.clone()),
                        None => TranslationResult {
                            fence: target.fence,
                            translation: None,
                            speaker: None,
                            error: Some("missing batch output".to_string()),
                        },
                    })
                    .collect(),
                Err(error) => error_results(&fences, error),
            };
            if send_results(&shared, &tx, &fences, results) {
                return;
            }
        },
    }
}

impl TranslationWorker {
    pub fn spawn(translator: Arc<crate::translator::TranslatorService>) -> Self {
        Self::spawn_batch_with_fn(move |batch| {
            let context_blocks = &batch.context_blocks;
            let classified_opt = if batch.classified_blocks.len() == context_blocks.len() {
                Some(batch.classified_blocks.as_slice())
            } else {
                None
            };
            let translations = translator.translate_contextual_blocks_with_context_and_slots(
                context_blocks,
                classified_opt,
                batch.context_pack.as_deref(),
                batch.viewport_height,
                &batch.source_lang,
                &batch.target_lang,
                batch.proved_speaker_slot,
            );
            if !translations.iter().any(|t| t.trim().is_empty()) {
                translator.save_persistent_cache();
            }
            let mut outputs = Vec::with_capacity(batch.targets.len());
            for target in &batch.targets {
                let idx = target.target_idx;
                let translation = translations
                    .get(idx)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let speaker = if batch.classified_blocks.len() == context_blocks.len() {
                    batch
                        .classified_blocks
                        .get(idx)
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
                outputs.push(TranslationOutput {
                    translation,
                    speaker,
                });
            }
            Ok(outputs)
        })
    }

    pub fn spawn_batch_with_fn<F>(batch_fn: F) -> Self
    where
        F: Fn(&TranslationBatchJob) -> std::result::Result<Vec<TranslationOutput>, String>
            + Send
            + Sync
            + 'static,
    {
        Self::spawn_mode(WorkerMode::PerBatch(Arc::new(batch_fn)))
    }

    pub fn spawn_with_fn<F>(translate_fn: F) -> Self
    where
        F: Fn(&TranslationJob) -> std::result::Result<TranslationOutput, String>
            + Send
            + Sync
            + 'static,
    {
        Self::spawn_mode(WorkerMode::PerTarget(Arc::new(translate_fn)))
    }

    fn spawn_mode(mode: WorkerMode) -> Self {
        let shared = Arc::new((
            Mutex::new(WorkerQueue {
                jobs: VecDeque::new(),
                cancelled_fences: HashSet::new(),
                cancelled_epochs: HashSet::new(),
                active_fences: HashSet::new(),
                active_epochs: HashSet::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (response_tx, response_rx) = mpsc::channel();
        let mut handles = Vec::with_capacity(TRANSLATION_WORKER_THREADS);
        for _ in 0..TRANSLATION_WORKER_THREADS {
            let thread_shared = Arc::clone(&shared);
            let tx = response_tx.clone();
            let thread_mode = mode.clone();
            let handle = thread::spawn(move || worker_loop(thread_shared, tx, thread_mode));
            handles.push(handle);
        }
        Self {
            shared,
            response_rx,
            handles,
        }
    }

    pub fn submit(&self, job: TranslationJob) {
        let mut context_blocks = job.context_blocks;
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
        self.submit_batch(TranslationBatchJob {
            context_blocks,
            classified_blocks: job.classified_blocks,
            context_pack: job.context_pack,
            viewport_height: job.viewport_height,
            source_lang: job.source_lang,
            target_lang: job.target_lang,
            proved_speaker_slot: job.proved_speaker_slot,
            targets: vec![BatchSlotTarget {
                fence: job.fence,
                block: job.block,
                role: job.role,
                target_idx,
            }],
        });
    }

    pub fn submit_batch(&self, mut batch: TranslationBatchJob) {
        let (lock, cvar) = &*self.shared;
        let mut queue = lock.lock().unwrap();
        if queue.shutdown {
            return;
        }
        batch
            .targets
            .retain(|target| !queue.fence_cancelled(target.fence));
        if batch.targets.is_empty() {
            return;
        }
        queue.jobs.push_back(batch);
        cvar.notify_all();
    }

    pub fn cancel_fence(&self, fence: Fence) {
        let (lock, cvar) = &*self.shared;
        let mut queue = lock.lock().unwrap();
        queue.cancelled_fences.insert(fence);
        for job in &mut queue.jobs {
            job.targets.retain(|target| target.fence != fence);
        }
        queue.jobs.retain(|job| !job.targets.is_empty());
        queue.prune_cancelled();
        cvar.notify_all();
    }

    pub fn cancel_epoch(&self, epoch: Epoch) {
        let (lock, cvar) = &*self.shared;
        let mut queue = lock.lock().unwrap();
        queue.cancelled_epochs.insert(epoch);
        for job in &mut queue.jobs {
            job.targets
                .retain(|target| target.fence.epoch != epoch);
        }
        queue.jobs.retain(|job| !job.targets.is_empty());
        queue.prune_cancelled();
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
    context_cache_path: Option<PathBuf>,
    context_save_dirty: bool,
    last_context_save: Option<Instant>,
    glossary_terms: Vec<(String, String)>,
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
    last_frame_seq: Option<u64>,
    last_scan_at: Option<Instant>,
    next_capture_at: Option<Instant>,
    last_background_probe_at: Option<Instant>,
    pending_outside_dirty: Option<Rect>,
    empty_forced_ocr_streak: u32,
    settle_gate: PixelSettleGate,
    capture_lost: bool,
    consecutive_capture_errors: u32,
    absence_followups: u32,
    last_slot_patches: HashMap<SlotId, Vec<u8>>,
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
        let context_cache_path =
            (!profile.trim().is_empty()).then(|| default_context_cache_path(&profile));
        let context_store = match context_cache_path.as_ref() {
            Some(path) => ContextStore::load_from_path(path)
                .unwrap_or_else(|_| ContextStore::for_profile(&profile)),
            None => ContextStore::for_profile(&profile),
        };
        let glossary_data = crate::translator::load_combined_glossary_data(
            None,
            (!profile.trim().is_empty()).then_some(profile.as_str()),
            None,
        );
        let mut glossary_terms: Vec<(String, String)> = glossary_data.terms.into_iter().collect();
        glossary_terms.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        let vn_layout = layout_profile_key
            .as_deref()
            .and_then(|key| VnLayoutProfile::load_from_path(&VnLayoutProfile::default_path(key)).ok())
            .map(|p| VnLayoutTracker::from_profile(p, 12))
            .unwrap_or_default();
        let settle_frames = config.pixel_settle_frames.max(1);
        let settle_gate = PixelSettleGate::new(settle_frames, 12, 8, 24);
        Self {
            capture,
            ocr,
            overlay,
            worker,
            config,
            engine,
            context_store,
            context_cache_path,
            context_save_dirty: false,
            last_context_save: None,
            glossary_terms,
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
            last_frame_seq: None,
            last_scan_at: None,
            next_capture_at: None,
            last_background_probe_at: None,
            pending_outside_dirty: None,
            empty_forced_ocr_streak: 0,
            settle_gate,
            capture_lost: false,
            consecutive_capture_errors: 0,
            absence_followups: 0,
            last_slot_patches: HashMap::new(),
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

    pub fn is_capture_lost(&self) -> bool {
        self.capture_lost
    }

    pub fn trigger_manual_scan(&mut self) {
        self.reset_scan_state();
    }

    pub fn is_idle(&self) -> bool {
        let pending = self
            .engine
            .slots()
            .iter()
            .any(|slot| slot.content.pending().is_some());
        let failed = self
            .engine
            .slots()
            .iter()
            .any(|slot| matches!(slot.content, SlotContent::Failed { .. }));
        let settling =
            self.config.pixel_settle_frames > 0 && self.settle_gate.is_mutating();
        !pending && !failed && !settling
    }

    pub fn set_paused(&mut self, paused: bool) -> bool {
        if self.paused == paused {
            return false;
        }
        self.paused = paused;
        self.reset_scan_state();
        let effects = self.step_engine(EngineEvent::PausedChanged { paused }, Instant::now());
        self.apply_effects(effects);
        true
    }

    fn reset_scan_state(&mut self) {
        self.last_frame_sig = None;
        self.last_frame_seq = None;
        self.last_scan_at = None;
        self.next_capture_at = None;
        self.last_background_probe_at = None;
        self.pending_outside_dirty = None;
        self.empty_forced_ocr_streak = 0;
        self.settle_gate.reset();
        self.absence_followups = 0;
        self.last_slot_patches.clear();
    }

    fn has_pending_translations(&self) -> bool {
        self.engine
            .slots()
            .iter()
            .any(|slot| slot.content.pending().is_some())
    }

    fn capture_interval(&self) -> Duration {
        if self.config.pixel_settle_frames > 0
            && self.settle_gate.is_mutating()
            && self.empty_forced_ocr_streak == 0
        {
            return self
                .config
                .base_interval
                .min(Duration::from_millis(16));
        }
        self.config.base_interval
    }

    fn active_text_rois(&self, frame_w: u32, frame_h: u32) -> Vec<Rect> {
        let mut rois = Vec::with_capacity(self.engine.slots().len());
        let fw = frame_w as i32;
        let fh = frame_h as i32;
        for slot in self.engine.slots() {
            let left = (slot.rect.left - 32).max(0);
            let top = (slot.rect.top - 24).max(0);
            let right = (slot.rect.right + 32).min(fw);
            let bottom = (slot.rect.bottom + 24).min(fh);
            if right > left && bottom > top {
                rois.push(Rect {
                    left,
                    top,
                    right,
                    bottom,
                });
            }
        }
        rois
    }

    fn probe_dirty_rect_has_text(
        &self,
        frame: &Frame,
        ocr_masks: &[Rect],
        active_rois: &[Rect],
        dirty: Rect,
    ) -> bool {
        let Some(crop) = crop_frame(frame, dirty) else {
            return false;
        };
        let mut shifted_masks = Vec::new();
        for mask in ocr_masks.iter().chain(active_rois.iter()) {
            let left = (mask.left - dirty.left).max(0);
            let top = (mask.top - dirty.top).max(0);
            let right = (mask.right - dirty.left).min(crop.width as i32);
            let bottom = (mask.bottom - dirty.top).min(crop.height as i32);
            if right > left && bottom > top {
                shifted_masks.push(Rect {
                    left,
                    top,
                    right,
                    bottom,
                });
            }
        }
        let lines = match self.ocr.read_lines(
            &crop,
            &shifted_masks,
            &self.config.source_lang,
            self.config.psm,
            self.config.min_confidence,
            self.config.min_line_confidence,
        ) {
            Ok(lines) => lines,
            Err(_) => return false,
        };
        let cw = crop.width as i32;
        let ch = crop.height as i32;
        lines.iter().any(|line| {
            if line.text.trim().is_empty()
                || line.left < 0
                || line.top < 0
                || line.left >= cw
                || line.top >= ch
            {
                return false;
            }
            let frame_line = Rect::from_xywh(
                dirty.left + line.left,
                dirty.top + line.top,
                line.width.max(1),
                line.height.max(1),
            );
            !active_rois
                .iter()
                .any(|roi| boxes_overlap(frame_line, *roi, 0))
        })
    }

    pub fn step_once(&mut self, now: Instant) -> Duration {
        if self.paused {
            return Duration::from_millis(100);
        }

        let events = self.capture.drain_capture_events();
        let mut saw_lost = false;
        let mut saw_resized = false;
        for event in events {
            match event {
                crate::types::CaptureEvent::Lost(reason) => {
                    warn!("Capture lost: {reason}");
                    saw_lost = true;
                }
                crate::types::CaptureEvent::Resized { .. } => {
                    saw_resized = true;
                }
            }
        }
        if saw_lost {
            self.reset_scan_state();
            self.capture_lost = true;
            self.consecutive_capture_errors = 0;
            let effects = self.step_engine(EngineEvent::CaptureLost, now);
            self.apply_effects(effects);
            return Duration::from_millis(250);
        }
        if saw_resized {
            self.reset_scan_state();
        }

        self.drain_translations(now);
        self.sync_geometry(now);
        self.sync_occlusion(now);

        if self.has_pending_translations()
            && self.next_capture_at.is_some_and(|due| now < due)
        {
            let effects = self.step_engine(EngineEvent::Tick, now);
            self.apply_effects(effects);
            return self.next_delay(now);
        }

        if !self.capture_lost
            && !self.engine.has_pending_absence_confirmation()
            && self.pending_outside_dirty.is_none()
            && !(self.config.pixel_settle_frames > 0 && self.settle_gate.is_mutating())
        {
            if let (Some(current_seq), Some(last_seq)) =
                (self.capture.frame_sequence(), self.last_frame_seq)
            {
                if current_seq == last_seq {
                    let effects = self.step_engine(EngineEvent::Tick, now);
                    self.apply_effects(effects);
                    self.next_capture_at = Some(now + self.capture_interval());
                    return self.next_delay(now);
                }
            }
        }

        let frame = match self.capture.capture() {
            Ok(frame) => {
                self.capture_lost = false;
                self.consecutive_capture_errors = 0;
                frame
            }
            Err(err) => {
                warn!("Capture failed: {err}");
                self.consecutive_capture_errors =
                    self.consecutive_capture_errors.saturating_add(1);
                let effects = self.step_engine(EngineEvent::Tick, now);
                self.apply_effects(effects);
                return self.next_delay(now);
            }
        };

        let masks = self.ocr_masks();
        let img_sig = compute_image_signature(&frame, &masks);
        let frame_seq = self.capture.frame_sequence();

        let style_bypass = self.config.pixel_settle_frames > 0
            && self.is_style_only_bypass(&frame, &img_sig);
        let mut scan_now = false;
        let mut scan_due_to_absence = false;
        let mut forced_settle_scan = false;
        if style_bypass {
            scan_now = true;
            self.empty_forced_ocr_streak = 0;
        } else if self.config.pixel_settle_frames > 0 {
            let active_rois = self.active_text_rois(frame.width, frame.height);
            let prev_frame_sig = self.last_frame_sig.clone();
            match self.settle_gate.observe_in_rois(
                img_sig.clone(),
                frame.width,
                frame.height,
                &active_rois,
            ) {
                SettleDecision::RunOcr { dirty_rect, forced } => {
                    forced_settle_scan = forced;
                    if active_rois.is_empty() && forced && is_localized_dirty_rect(dirty_rect, &frame) {
                        if self.probe_dirty_rect_has_text(&frame, &masks, &active_rois, dirty_rect) {
                            scan_now = true;
                            self.empty_forced_ocr_streak = 0;
                        } else {
                            self.empty_forced_ocr_streak =
                                self.empty_forced_ocr_streak.saturating_add(1);
                            self.last_frame_sig = Some(img_sig.clone());
                            self.last_frame_seq = frame_seq;
                            self.settle_gate.sync_idle(img_sig.clone());
                        }
                    } else {
                        scan_now = true;
                    }
                }
                SettleDecision::Mutating { .. } => {
                    self.last_frame_sig = Some(img_sig.clone());
                }
                SettleDecision::Idle => {
                    if !active_rois.is_empty() {
                        if self.absence_scan_due(now) {
                            self.last_frame_sig = Some(img_sig.clone());
                            scan_now = true;
                            scan_due_to_absence = true;
                        } else {
                            let outside_dirty = prev_frame_sig.as_deref().and_then(|prev| {
                                compute_dirty_rect_excluding(
                                    prev,
                                    &img_sig,
                                    frame.width,
                                    frame.height,
                                    &active_rois,
                                    12,
                                    8,
                                    24,
                                )
                            });
                            self.last_frame_sig = Some(img_sig.clone());
                            if let Some(bg_dirty) = outside_dirty {
                                self.pending_outside_dirty = Some(match self.pending_outside_dirty {
                                    Some(existing) => union_rect(existing, bg_dirty),
                                    None => bg_dirty,
                                });
                                let probe_interval = (self.config.base_interval * 4)
                                    .max(Duration::from_millis(600));
                                let last_probe = self.last_background_probe_at.or(self.last_scan_at);
                                let probe_due = last_probe.map_or(true, |t| {
                                    now.checked_duration_since(t)
                                        .unwrap_or(Duration::ZERO)
                                        >= probe_interval
                                });
                                if probe_due {
                                    let probe_rect =
                                        self.pending_outside_dirty.take().unwrap_or(bg_dirty);
                                    self.last_background_probe_at = Some(now);
                                    if is_localized_dirty_rect(probe_rect, &frame) {
                                        if self
                                            .probe_dirty_rect_has_text(&frame, &masks, &active_rois, probe_rect)
                                        {
                                            scan_now = true;
                                        } else {
                                            self.last_frame_seq = frame_seq;
                                        }
                                    } else {
                                        scan_now = true;
                                    }
                                } else {
                                    self.last_frame_seq = frame_seq;
                                }
                            } else if let Some(settled_rect) = self.pending_outside_dirty.take() {
                                self.last_background_probe_at = Some(now);
                                if is_localized_dirty_rect(settled_rect, &frame) {
                                    if self.probe_dirty_rect_has_text(
                                        &frame,
                                        &masks,
                                        &active_rois,
                                        settled_rect,
                                    ) {
                                        scan_now = true;
                                    } else {
                                        self.last_frame_seq = frame_seq;
                                    }
                                } else {
                                    scan_now = true;
                                }
                            }
                        }
                    } else {
                        self.empty_forced_ocr_streak = 0;
                        self.last_frame_sig = Some(img_sig.clone());
                        if self.absence_scan_due(now) {
                            scan_now = true;
                            scan_due_to_absence = true;
                        }
                    }
                }
            }
        } else {
            let changed = match self.last_frame_sig.as_ref() {
                Some(prev) => has_significant_change(prev, &img_sig, 450, 12, 8),
                None => true,
            };
            if changed {
                scan_now = true;
            } else if self.absence_scan_due(now) {
                scan_now = true;
                scan_due_to_absence = true;
            }
        }

        if scan_now {
            if scan_due_to_absence {
                self.absence_followups = self.absence_followups.saturating_add(1);
            } else {
                self.absence_followups = 0;
            }
            if self.scan_frame(&frame, &masks, &img_sig, frame_seq, now) {
                if forced_settle_scan && self.engine.slots().is_empty() {
                    self.empty_forced_ocr_streak =
                        self.empty_forced_ocr_streak.saturating_add(1);
                } else {
                    self.empty_forced_ocr_streak = 0;
                }
                if !self.engine.has_pending_absence_confirmation() {
                    self.absence_followups = 0;
                }
            } else {
                let effects = self.step_engine(EngineEvent::Tick, now);
                self.apply_effects(effects);
            }
        } else {
            let effects = self.step_engine(EngineEvent::Tick, now);
            self.apply_effects(effects);
        }
        self.next_capture_at = Some(now + self.capture_interval());
        self.next_delay(now)
    }

    fn absence_scan_due(&self, now: Instant) -> bool {
        if !self.engine.has_pending_absence_confirmation() {
            return false;
        }
        if self.engine.slots().is_empty() {
            return false;
        }
        let max_followups = self
            .engine
            .config()
            .absence_threshold
            .max(self.engine.config().choice_absence_threshold)
            .max(1);
        if self.absence_followups >= max_followups {
            return false;
        }
        if self.config.pixel_settle_frames > 0 && self.settle_gate.is_mutating() {
            return false;
        }
        match self.last_scan_at {
            Some(last) => {
                now.checked_duration_since(last).unwrap_or(Duration::ZERO)
                    >= self.config.base_interval
            }
            None => true,
        }
    }

    fn is_style_only_bypass(&self, frame: &Frame, img_sig: &[u8]) -> bool {
        let displayed: Vec<_> = self
            .engine
            .slots()
            .iter()
            .filter(|slot| slot.content.displayed().is_some())
            .collect();
        if displayed.is_empty() {
            return false;
        }
        let mut any_changed = false;
        let mut excluded = Vec::with_capacity(displayed.len());
        for slot in &displayed {
            let rect = slot.rect;
            excluded.push(Rect {
                left: (rect.left - 96).max(0),
                top: (rect.top - 32).max(0),
                right: (rect.right + 96).min(frame.width as i32),
                bottom: (rect.bottom + 32).min(frame.height as i32),
            });
            if let Some(prev) = self.last_slot_patches.get(&slot.id) {
                if let Some(curr) = region_patch_signature(frame, rect) {
                    if has_significant_change(prev, &curr, 180, 12, 8) {
                        any_changed = true;
                    }
                }
            }
        }
        if !any_changed {
            return false;
        }
        let Some(prev_img) = self.last_frame_sig.as_ref() else {
            return false;
        };
        let outside_changed = has_change_outside_rects(
            prev_img,
            img_sig,
            frame.width,
            frame.height,
            &excluded,
            12,
            8,
        );
        if !outside_changed {
            return true;
        }
        patch_changed_only_by_luma_transform(prev_img, img_sig)
            || patch_changed_only_by_inverted_luma_transform(prev_img, img_sig)
    }

    fn scan_frame(
        &mut self,
        frame: &Frame,
        masks: &[Rect],
        img_sig: &[u8],
        frame_seq: Option<u64>,
        now: Instant,
    ) -> bool {
        let blocks = match self.read_observed_blocks(frame, masks) {
            Ok(blocks) => blocks,
            Err(err) => {
                warn!("OCR failed: {err}");
                self.settle_gate.reset();
                return false;
            }
        };
        let event = EngineEvent::OcrObserved {
            epoch: self.engine.epoch(),
            blocks,
            viewport_w: frame.width as i32,
            viewport_h: frame.height as i32,
        };
        let effects = self.step_engine_with_frame(event, Some(frame), now);
        self.apply_effects(effects);
        self.last_frame_sig = Some(img_sig.to_vec());
        self.last_frame_seq = frame_seq;
        self.last_scan_at = Some(now);
        self.pending_outside_dirty = None;
        self.settle_gate.sync_idle(img_sig.to_vec());
        self.snapshot_slot_patches(frame);
        true
    }

    fn snapshot_slot_patches(&mut self, frame: &Frame) {
        let mut next = HashMap::new();
        for slot in self.engine.slots() {
            if let Some(sig) = region_patch_signature(frame, slot.rect) {
                next.insert(slot.id, sig);
            }
        }
        self.last_slot_patches = next;
    }

    fn drain_translations(&mut self, now: Instant) {
        let results = self.worker.drain();
        if results.is_empty() {
            return;
        }
        let has_pending = self
            .engine
            .slots()
            .iter()
            .any(|slot| slot.content.pending().is_some());
        let live_frame = if has_pending {
            self.capture.capture().ok()
        } else {
            None
        };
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
            let effects = self.step_engine_with_frame(event, live_frame.as_ref(), now);
            self.apply_effects(effects);
        }
    }

    fn step_engine(&mut self, event: EngineEvent, now: Instant) -> Vec<EngineEffect> {
        self.step_engine_with_frame(event, None, now)
    }

    fn step_engine_with_frame(
        &mut self,
        event: EngineEvent,
        frame: Option<&Frame>,
        now: Instant,
    ) -> Vec<EngineEffect> {
        let effects = self.engine.step_with_frame(event, frame, now);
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

    fn record_turn(
        &mut self,
        speaker: Option<String>,
        source: String,
        translation: String,
    ) {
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
        let grounded = self.translation_is_grounded(&source, &translation);
        if role == Role::Speaker
            && grounded
            && !source.trim().is_empty()
            && !translation.trim().is_empty()
        {
            self.context_store.record_glossary_alias(&source, &translation);
        }
        if grounded && !source.trim().is_empty() && !translation.trim().is_empty() {
            let terms: Vec<(String, String)> = self
                .glossary_terms
                .iter()
                .filter(|(src_term, _)| {
                    !src_term.trim().is_empty() && source.contains(src_term.as_str())
                })
                .cloned()
                .collect();
            for (src_term, tgt_term) in terms {
                self.context_store.lock_term(&src_term, &tgt_term);
            }
        }
        self.context_store.observe(vec![TurnRecord {
            scene_gen,
            speaker,
            role,
            source,
            translation,
        }]);
        if let Some(batch) = self.context_store.take_pending_summary_batch() {
            let summary = summarize_turns_locally(&batch);
            self.context_store.apply_summary(summary);
        }
        self.persist_context_store(false);
    }

    fn translation_is_grounded(&self, source: &str, translation: &str) -> bool {
        let tr = translation.trim();
        if tr.is_empty() || tr.chars().any(is_cjk_char) {
            return false;
        }
        let Some(id) = self.context_store.find_speaker_id(source) else {
            return true;
        };
        let Some(card) = self.context_store.character(id) else {
            return true;
        };
        let canonical = card.romanized.trim();
        if canonical.is_empty() || canonical.eq_ignore_ascii_case(tr) {
            return true;
        }
        for canon_word in canonical.split_whitespace() {
            let canon_clean = canon_word.trim_matches(|c: char| !c.is_ascii_alphabetic());
            if canon_clean.len() < 5 {
                continue;
            }
            let cw_lower = canon_clean.to_ascii_lowercase();
            for tok in tr.split(|c: char| !c.is_ascii_alphabetic()) {
                if tok.len() < 5 || !tok.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                    continue;
                }
                let tl = tok.to_ascii_lowercase();
                if tl != cw_lower
                    && crate::context::edit_distance(&tl, &cw_lower) == 1
                {
                    return false;
                }
            }
        }
        true
    }

    fn apply_effects(&mut self, effects: Vec<EngineEffect>) {
        let mut requests = Vec::new();
        for effect in effects {
            match effect {
                EngineEffect::RequestTranslation(req) => {
                    requests.push(req);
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
                    self.record_turn(speaker, source, translation);
                }
            }
        }
        if requests.is_empty() {
            return;
        }
        let mut groups: Vec<Vec<SlotTranslationRequest>> = Vec::new();
        for req in requests {
            if let Some(group) = groups.iter_mut().find(|group| {
                let first = &group[0];
                first.fence.epoch == req.fence.epoch
                    && first.viewport_height == req.viewport_height
                    && first.context_blocks == req.context_blocks
                    && first.classified_blocks == req.classified_blocks
            }) {
                group.push(req);
            } else {
                groups.push(vec![req]);
            }
        }
        for group in groups {
            let present_speakers: Vec<String> =
                present_speakers_from_classified(&group[0].classified_blocks);
            let epoch = group[0].fence.epoch;
            let context_pack = self.context_store.assemble(
                &present_speakers,
                epoch.0,
                DEFAULT_CONTEXT_BUDGET_CHARS,
            );
            let context_blocks = group[0].context_blocks.clone();
            let classified_blocks = group[0].classified_blocks.clone();
            let viewport_height = group[0].viewport_height;
            let proved_speaker_slot = self.vn_layout.has_proved_speaker_slot();
            let mut batch_context_blocks = context_blocks;
            let mut targets = Vec::with_capacity(group.len());
            for req in group {
                let target_idx = batch_context_blocks
                    .iter()
                    .position(|b| {
                        b.combined_text == req.block.combined_text
                            && b.top == req.block.top
                            && b.left == req.block.left
                    })
                    .or_else(|| {
                        batch_context_blocks
                            .iter()
                            .position(|b| b.combined_text == req.block.combined_text)
                    })
                    .unwrap_or_else(|| {
                        batch_context_blocks.push(req.block.clone());
                        batch_context_blocks.len() - 1
                    });
                targets.push(BatchSlotTarget {
                    fence: req.fence,
                    block: req.block,
                    role: req.role,
                    target_idx,
                });
            }
            self.worker.submit_batch(TranslationBatchJob {
                context_blocks: batch_context_blocks,
                classified_blocks,
                context_pack: Some(context_pack),
                viewport_height,
                source_lang: self.config.source_lang.clone(),
                target_lang: self.config.target_lang.clone(),
                proved_speaker_slot,
                targets,
            });
        }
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
            self.reset_scan_state();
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

    fn reusable_bg_patch(
        &self,
        block: &DialogueBlock,
        mask_mode: MaskMode,
        sampled_style: Option<&TextBlockStyle>,
    ) -> Option<Arc<BackgroundPatch>> {
        let Some(sampled) = sampled_style else {
            return None;
        };
        let text = block.combined_text.trim();
        let rect = block.rect();
        for slot in self.engine.slots() {
            let (source, style) = match &slot.content {
                SlotContent::Stable(displayed) => {
                    (Some(&displayed.source), Some(&displayed.style))
                }
                SlotContent::Replacing {
                    displayed,
                    incoming,
                } => {
                    let style = if incoming.source.raw_text.trim() == text {
                        Some(&incoming.style)
                    } else {
                        Some(&displayed.style)
                    };
                    (Some(&displayed.source), style)
                }
                SlotContent::Empty {
                    pending: Some(pending),
                } => (Some(&pending.source), Some(&pending.style)),
                SlotContent::Failed { source, .. } => (Some(source), None),
                SlotContent::Empty { pending: None } => (None, None),
            };
            let (Some(source), Some(style)) = (source, style) else {
                continue;
            };
            if source.raw_text.trim() != text {
                continue;
            }
            if style.mask_mode != mask_mode {
                continue;
            }
            let sr = source.rect;
            if (sr.left - rect.left).abs() > 4
                || (sr.top - rect.top).abs() > 4
                || (sr.right - rect.right).abs() > 4
                || (sr.bottom - rect.bottom).abs() > 4
            {
                continue;
            }
            let Some(old_bg) = style.bg_rgba else {
                continue;
            };
            let new_bg = sampled.bg_rgba;
            if (0..4).any(|i| old_bg[i].abs_diff(new_bg[i]) > 8) {
                continue;
            }
            let old_fg = style.text_style.as_ref().and_then(|s| s.fg_rgb);
            let new_fg = sampled.fg_rgb;
            match (old_fg, new_fg) {
                (Some(a), Some(b)) => {
                    if (0..3).any(|i| a[i].abs_diff(b[i]) > 8) {
                        continue;
                    }
                }
                (None, None) => {}
                _ => continue,
            }
            return style.bg_patch.clone();
        }
        None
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
        let mut observed = Vec::with_capacity(classified.len());
        for cb in classified {
            let mask_mode = MaskMode::from_role(cb.role.as_str());
            let sampled_style = sample_text_block_style(frame, cb.block.rect());
            let bg_patch = if mask_mode == MaskMode::InkPatch {
                self.reusable_bg_patch(&cb.block, mask_mode, sampled_style.as_ref())
                    .or_else(|| {
                        sample_background_patch(frame, cb.block.rect()).map(Arc::new)
                    })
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
            observed.push(ObservedBlock {
                block: cb.block,
                role: cb.role,
                style,
                speaker: cb.speaker,
            });
        }
        Ok(observed)
    }

    fn next_delay(&self, now: Instant) -> Duration {
        if self.capture_lost {
            return Duration::from_millis(250);
        }
        if self.consecutive_capture_errors > 0 {
            let base_ms = (self.config.base_interval.as_millis() as u64).max(50);
            let exponent = self
                .consecutive_capture_errors
                .saturating_sub(1)
                .min(4);
            let delay_ms = base_ms
                .saturating_mul(1u64 << exponent)
                .min(500);
            return Duration::from_millis(delay_ms);
        }
        let interval = self.capture_interval();
        if self.has_pending_translations() {
            let until_capture = self
                .next_capture_at
                .map(|due| {
                    due.saturating_duration_since(now)
                        .max(Duration::from_millis(1))
                        .min(interval)
                })
                .unwrap_or(interval);
            return until_capture.min(Duration::from_millis(8));
        }
        interval
    }

    pub fn shutdown(&mut self) {
        self.flush_context_store();
        self.worker.signal_shutdown();
        self.overlay.shutdown();
    }
}

impl<C, O, P> LiveSession<C, O, P> {
    fn persist_context_store(&mut self, force: bool) {
        let Some(path) = self.context_cache_path.clone() else {
            return;
        };
        let now = Instant::now();
        if !force {
            if let Some(last) = self.last_context_save {
                if now.duration_since(last) < Duration::from_secs(2) {
                    self.context_save_dirty = true;
                    return;
                }
            }
        }
        if self.context_store.save_to_path(&path).is_ok() {
            self.context_save_dirty = false;
            self.last_context_save = Some(now);
        }
    }

    fn flush_context_store(&mut self) {
        if self.context_save_dirty {
            self.persist_context_store(true);
        }
    }
}

impl<C, O, P> Drop for LiveSession<C, O, P> {
    fn drop(&mut self) {
        self.flush_context_store();
    }
}

fn is_localized_dirty_rect(dirty: Rect, frame: &Frame) -> bool {
    let fw = frame.width as i64;
    let fh = frame.height as i64;
    if fw <= 0 || fh <= 0 {
        return false;
    }
    let dw = dirty.width().max(0) as i64;
    let dh = dirty.height().max(0) as i64;
    if dw <= 0 || dh <= 0 {
        return false;
    }
    dw * dh * 100 < fw * fh * 75
}

fn crop_frame(frame: &Frame, rect: Rect) -> Option<Frame> {
    let x0 = rect.left.max(0).min(frame.width as i32) as u32;
    let y0 = rect.top.max(0).min(frame.height as i32) as u32;
    let x1 = rect.right.max(0).min(frame.width as i32) as u32;
    let y1 = rect.bottom.max(0).min(frame.height as i32) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let cw = x1 - x0;
    let ch = y1 - y0;
    let mut rgb = Vec::with_capacity((cw * ch * 3) as usize);
    let stride = frame.width as usize * 3;
    let row_start = x0 as usize * 3;
    let row_bytes = cw as usize * 3;
    for y in y0..y1 {
        let base = y as usize * stride + row_start;
        rgb.extend_from_slice(&frame.rgb[base..base + row_bytes]);
    }
    Some(Frame::new(cw, ch, rgb))
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use crate::scene::{ContentRev, SlotId};

    #[test]
    fn cancelled_fences_and_epochs_are_pruned_when_not_queued_or_active() {
        let worker = TranslationWorker::spawn_batch_with_fn(|_| Ok(Vec::new()));
        let fence = Fence {
            epoch: Epoch(1),
            slot_id: SlotId(1),
            content_rev: ContentRev(1),
        };
        worker.cancel_fence(fence);
        worker.cancel_epoch(Epoch(2));
        {
            let (lock, _) = &*worker.shared;
            let queue = lock.lock().unwrap();
            assert!(queue.cancelled_fences.is_empty());
            assert!(queue.cancelled_epochs.is_empty());
        }
        worker.shutdown_and_join();
    }
}

fn present_speakers_from_classified(classified: &[ClassifiedBlock]) -> Vec<String> {
    let mut speakers = Vec::new();
    for cb in classified {
        let trimmed = cb.block.combined_text.trim();
        let short_name_candidate = cb.role == BlockRole::Prompt
            && !trimmed.is_empty()
            && !trimmed.contains('\n')
            && trimmed.chars().count() <= 12;
        let candidate = if cb.role == BlockRole::Speaker || short_name_candidate {
            Some(trimmed)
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

#[cfg(test)]
mod present_speakers_tests {
    use super::*;

    #[test]
    fn present_speakers_include_speaker_and_short_prompt_but_not_dialogue() {
        let block = |text: &str| DialogueBlock {
            lines: Vec::new(),
            left: 0,
            top: 0,
            right: 120,
            bottom: 30,
            combined_text: text.to_string(),
            avg_line_height: 30,
        };
        let classified = vec![
            ClassifiedBlock {
                block: block("真田 明彦"),
                role: BlockRole::Speaker,
                speaker: None,
            },
            ClassifiedBlock {
                block: block("ゆかり？"),
                role: BlockRole::Prompt,
                speaker: None,
            },
            ClassifiedBlock {
                block: block("真実"),
                role: BlockRole::Dialogue,
                speaker: None,
            },
            ClassifiedBlock {
                block: block("ゆかり"),
                role: BlockRole::Dialogue,
                speaker: Some("岳羽ゆかり".to_string()),
            },
        ];
        assert_eq!(
            present_speakers_from_classified(&classified),
            vec![
                "真田 明彦".to_string(),
                "ゆかり？".to_string(),
                "岳羽ゆかり".to_string()
            ]
        );
    }
}
