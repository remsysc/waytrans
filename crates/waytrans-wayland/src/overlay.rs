use std::fs::File;
use std::os::unix::io::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::registry_handlers;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
};
use tiny_skia::{Pixmap, PremultipliedColorU8};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_output, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use waytrans_core::layout::{
    compute_inplace_wrap_width, inplace_bleed_x, inplace_bleed_y, resolve_subtitle_collisions,
};
use waytrans_core::trace::{hash_text, TraceEventKind, TraceItemSummary, TraceLogger};
use waytrans_core::{
    BackgroundGradient, MaskMode, OverlayAppearance, OverlayItem, OverlayPresenter, Rect,
    RenderPlan, Result, TextBlockStyle, WaytransError,
};

pub struct DoubleBufferRing {
    pub in_use: [bool; 2],
    next_start: usize,
}

impl DoubleBufferRing {
    pub fn new() -> Self {
        Self {
            in_use: [false; 2],
            next_start: 0,
        }
    }

    pub fn acquire(&mut self) -> Option<usize> {
        self.acquire_available([true, true])
    }

    pub fn acquire_available(&mut self, available: [bool; 2]) -> Option<usize> {
        let len = self.in_use.len();
        for offset in 0..len {
            let idx = (self.next_start + offset) % len;
            if !self.in_use[idx] && available.get(idx).copied().unwrap_or(false) {
                self.in_use[idx] = true;
                self.next_start = (idx + 1) % len;
                return Some(idx);
            }
        }
        None
    }

    pub fn release(&mut self, idx: usize) {
        if idx < self.in_use.len() {
            self.in_use[idx] = false;
        }
    }

    pub fn in_use(&self, idx: usize) -> bool {
        self.in_use.get(idx).copied().unwrap_or(false)
    }
}

impl Default for DoubleBufferRing {
    fn default() -> Self {
        Self::new()
    }
}

pub struct WakeFd {
    fd: OwnedFd,
}

impl WakeFd {
    pub fn new() -> std::io::Result<Self> {
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Self { fd })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn as_raw_fd(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    pub fn wake(&self) {
        let value: u64 = 1;
        let _ = unsafe {
            libc::write(
                self.as_raw_fd(),
                &value as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            )
        };
    }

    pub fn drain(&self) {
        let mut value: u64 = 0;
        loop {
            let n = unsafe {
                libc::read(
                    self.as_raw_fd(),
                    &mut value as *mut u64 as *mut libc::c_void,
                    std::mem::size_of::<u64>(),
                )
            };
            if n != std::mem::size_of::<u64>() as isize {
                break;
            }
        }
    }
}

pub struct LatestMailbox<T> {
    slot: Mutex<Option<T>>,
    wake: Condvar,
    wake_fd: WakeFd,
}

impl<T> LatestMailbox<T> {
    pub fn new() -> Self {
        Self::try_new().expect("eventfd wake creation failed")
    }

    pub fn try_new() -> std::io::Result<Self> {
        Ok(Self {
            slot: Mutex::new(None),
            wake: Condvar::new(),
            wake_fd: WakeFd::new()?,
        })
    }

    pub fn wake_raw_fd(&self) -> i32 {
        self.wake_fd.as_raw_fd()
    }

    pub fn drain_wake(&self) {
        self.wake_fd.drain();
    }

    pub fn try_send(&self, value: T) -> bool {
        let mut guard = self.slot.lock().unwrap();
        let replaced = guard.replace(value).is_some();
        self.wake_fd.wake();
        self.wake.notify_one();
        replaced
    }

    pub fn take(&self) -> Option<T> {
        self.slot.lock().unwrap().take()
    }

    pub fn has_pending(&self) -> bool {
        self.slot.lock().unwrap().is_some()
    }

    pub fn wait_for_plan(&self, timeout: Duration) {
        let guard = self.slot.lock().unwrap();
        if guard.is_none() {
            let _ = self.wake.wait_timeout(guard, timeout);
        }
    }

    pub fn wake(&self) {
        self.wake_fd.wake();
        self.wake.notify_all();
    }
}

impl<T> Default for LatestMailbox<T> {
    fn default() -> Self {
        Self::new()
    }
}

pub struct FramePacer {
    pub frame_callback_pending: bool,
    pub last_commit_at: Option<Instant>,
    pub pending_plan: Option<RenderPlan>,
}

impl FramePacer {
    pub const WATCHDOG: Duration = Duration::from_millis(100);

    pub fn new() -> Self {
        Self {
            frame_callback_pending: false,
            last_commit_at: None,
            pending_plan: None,
        }
    }

    pub fn offer(&mut self, plan: RenderPlan) {
        self.pending_plan = Some(plan);
    }

    pub fn on_frame(&mut self) {
        self.frame_callback_pending = false;
    }

    pub fn mark_committed(&mut self, now: Instant) {
        self.frame_callback_pending = true;
        self.last_commit_at = Some(now);
    }

    pub fn can_commit(&mut self, now: Instant) -> bool {
        if self.pending_plan.is_none() {
            return false;
        }
        if !self.frame_callback_pending {
            return true;
        }
        if let Some(last) = self.last_commit_at {
            if now.saturating_duration_since(last) >= Self::WATCHDOG {
                self.frame_callback_pending = false;
                return true;
            }
        }
        false
    }

    pub fn take_pending(&mut self) -> Option<RenderPlan> {
        self.pending_plan.take()
    }

    pub fn frame_callback_pending(&self) -> bool {
        self.frame_callback_pending
    }

    pub fn pending_plan(&self) -> Option<&RenderPlan> {
        self.pending_plan.as_ref()
    }

    pub fn reset_frame_wait(&mut self) {
        self.frame_callback_pending = false;
        self.last_commit_at = None;
    }
}

impl Default for FramePacer {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreparedDraw {
    pub bg_patch: Option<std::sync::Arc<waytrans_core::BackgroundPatch>>,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub font_size: f32,
    pub text: String,
    pub mask_mode: MaskMode,
    pub bg_rgba: Option<[u8; 4]>,
    pub bg_gradient: Option<BackgroundGradient>,
    pub text_style: Option<TextBlockStyle>,
}

struct ShmBuffer {
    ptr: usize,
    len: usize,
    _file: File,
    _pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self._pool.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

fn allocate_shm_buffer(
    wl_shm: &wl_shm::WlShm,
    qh: &QueueHandle<WaylandApp>,
    width: u32,
    height: u32,
    generation: u64,
    slot_idx: usize,
) -> Option<ShmBuffer> {
    if width == 0 || height == 0 {
        return None;
    }
    let len = width as usize * height as usize * 4;
    if len == 0 || len > i32::MAX as usize {
        return None;
    }
    let name = std::ffi::CString::new("waytrans-overlay").ok()?;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    if unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
        unsafe {
            libc::close(fd);
        }
        return None;
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        unsafe {
            libc::close(fd);
        }
        return None;
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let udata = generation as usize * 2 + slot_idx;
    let pool = wl_shm.create_pool(file.as_fd(), len as i32, qh, udata);
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        (width * 4) as i32,
        wl_shm::Format::Argb8888,
        qh,
        udata,
    );
    Some(ShmBuffer {
        ptr: ptr as usize,
        len,
        _file: file,
        _pool: pool,
        buffer,
    })
}

struct WaylandApp {
    registry_state: RegistryState,
    output_state: OutputState,
    _compositor_state: CompositorState,
    shm: Shm,
    _layer_shell: LayerShell,
    layer: Option<LayerSurface>,
    configured: bool,
    width: u32,
    height: u32,
    exit: bool,
    font_system: FontSystem,
    swash_cache: SwashCache,
    appearance: OverlayAppearance,
    ring: DoubleBufferRing,
    buffers: [Option<ShmBuffer>; 2],
    retired_buffers: Vec<(u64, usize, ShmBuffer)>,
    slot_generations: [u64; 2],
    buffer_generation: u64,
    buffer_size: (u32, u32),
    pixmap: Option<Pixmap>,
    last_pixmap_dirty: Option<Rect>,
    slot_dirty_rects: [Option<Rect>; 2],
    last_committed_plan: Option<RenderPlan>,
    committed_slots: Arc<Mutex<Vec<usize>>>,
    pacer: FramePacer,
    callback: Option<wl_callback::WlCallback>,
    callback_generation: u64,
    current_callback_generation: u64,
    trace: Option<TraceLogger>,
}

fn force_opaque_item(item: &mut OverlayItem) {
    if let Some(color) = &mut item.bg_rgba {
        color[3] = 255;
    }
    if let Some(style) = &mut item.text_style {
        style.bg_rgba[3] = 255;
    }
}

fn force_opaque_prepared(item: &mut PreparedDraw) {
    if let Some(color) = &mut item.bg_rgba {
        color[3] = 255;
    }
    if let Some(style) = &mut item.text_style {
        style.bg_rgba[3] = 255;
    }
}

fn clear_pixmap_rect(pixmap: &mut Pixmap, rect: Rect) {
    let w = pixmap.width() as i32;
    let h = pixmap.height() as i32;
    let x0 = rect.left.clamp(0, w) as usize;
    let y0 = rect.top.clamp(0, h) as usize;
    let x1 = rect.right.clamp(0, w) as usize;
    let y1 = rect.bottom.clamp(0, h) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = pixmap.width() as usize * 4;
    let data = pixmap.data_mut();
    for y in y0..y1 {
        let start = y * stride + x0 * 4;
        let end = y * stride + x1 * 4;
        if end <= data.len() {
            data[start..end].fill(0);
        }
    }
}

fn union_opt_rect(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (None, None) => None,
        (Some(rect), None) | (None, Some(rect)) => Some(rect),
        (Some(a), Some(b)) => Some(Rect {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        }),
    }
}

fn clamp_rect_to_bounds(rect: Rect, width: i32, height: i32) -> Option<Rect> {
    let left = rect.left.clamp(0, width);
    let top = rect.top.clamp(0, height);
    let right = rect.right.clamp(0, width);
    let bottom = rect.bottom.clamp(0, height);
    if left < right && top < bottom {
        Some(Rect {
            left,
            top,
            right,
            bottom,
        })
    } else {
        None
    }
}

fn prepared_item_dirty_bounds(
    item: &PreparedDraw,
    width: i32,
    height: i32,
) -> Option<Rect> {
    if item.mask_mode == MaskMode::Ignore {
        return None;
    }
    let margin = 16;
    let pad_x = 4;
    let pad_y = 2;
    let bleed_x = inplace_bleed_x(item.h.max(1));
    let bleed_y = inplace_bleed_y(item.h.max(1));
    let mut rect = Rect {
        left: item.x - bleed_x - pad_x,
        top: item.y - bleed_y - pad_y,
        right: item.x + item.w + bleed_x + pad_x,
        bottom: item.y + item.h + bleed_y + pad_y,
    };
    if let Some(patch) = &item.bg_patch {
        rect = union_opt_rect(Some(rect), Some(patch.rect()))?;
    }
    if let Some(style) = &item.text_style {
        if let Some(surface) = style.surface_rect {
            rect = union_opt_rect(Some(rect), Some(surface))?;
        }
        if let Some(ink) = style.ink_rect {
            rect = union_opt_rect(Some(rect), Some(ink))?;
        }
    }
    let padded = Rect {
        left: rect.left - margin,
        top: rect.top - margin,
        right: rect.right + margin,
        bottom: rect.bottom + margin,
    };
    clamp_rect_to_bounds(padded, width, height)
}

fn prepared_items_dirty_rect(items: &[PreparedDraw], width: i32, height: i32) -> Option<Rect> {
    let mut acc: Option<Rect> = None;
    for item in items {
        acc = union_opt_rect(acc, prepared_item_dirty_bounds(item, width, height));
    }
    acc
}

fn blit_rgba_to_bgra_rect(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    height: usize,
    rect: Rect,
) {
    let x0 = rect.left.clamp(0, width as i32) as usize;
    let y0 = rect.top.clamp(0, height as i32) as usize;
    let x1 = rect.right.clamp(0, width as i32) as usize;
    let y1 = rect.bottom.clamp(0, height as i32) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = width * 4;
    for y in y0..y1 {
        let row = y * stride;
        for x in x0..x1 {
            let si = row + x * 4;
            let di = row + x * 4;
            if si + 3 < src.len() && di + 3 < dst.len() {
                dst[di] = src[si + 2];
                dst[di + 1] = src[si + 1];
                dst[di + 2] = src[si];
                dst[di + 3] = src[si + 3];
            }
        }
    }
}

fn plan_content_eq(a: &RenderPlan, b: &RenderPlan) -> bool {
    a.visible == b.visible
        && a.items == b.items
        && a.source_obstacles == b.source_obstacles
        && a.scan_offset == b.scan_offset
        && a.occluding_rects == b.occluding_rects
}

fn restore_plan_if_empty(pacer: &mut FramePacer, plan: RenderPlan) {
    if pacer.pending_plan().is_none() {
        pacer.offer(plan);
    }
}

fn retire_in_use_buffers<T>(
    buffers: &mut [Option<T>; 2],
    in_use: [bool; 2],
    generation: u64,
) -> Vec<(u64, usize, T)> {
    let mut retired = Vec::new();
    for idx in 0..2 {
        if let Some(buffer) = buffers[idx].take() {
            if in_use[idx] {
                retired.push((generation, idx, buffer));
            }
        }
    }
    retired
}

fn take_retired_buffer<T>(
    retired: &mut Vec<(u64, usize, T)>,
    generation: u64,
    idx: usize,
) -> Option<T> {
    let pos = retired
        .iter()
        .position(|(entry_generation, entry_idx, _)| {
            *entry_generation == generation && *entry_idx == idx
        })?;
    Some(retired.swap_remove(pos).2)
}

fn record_overlay_commit(
    trace: Option<&TraceLogger>,
    plan: &RenderPlan,
    prepared: &[PreparedDraw],
    buffer_slot: usize,
) {
    if let Some(trace) = trace {
        let items = plan
            .items
            .iter()
            .filter(|item| item.mask_mode != MaskMode::Ignore && !item.trans.trim().is_empty())
            .zip(prepared.iter())
            .map(|(item, draw)| TraceItemSummary {
                rect: Rect {
                    left: draw.x,
                    top: draw.y,
                    right: draw.x + draw.w,
                    bottom: draw.y + draw.h,
                },
                translation_hash: hash_text(&item.trans),
            })
            .collect();
        trace.record(TraceEventKind::OverlayCommit {
            epoch: plan.epoch,
            visible: plan.visible,
            buffer_slot,
            occluding_count: plan.occluding_rects.len(),
            items,
        });
    }
}

fn source_rects_for_plan(plan: &RenderPlan) -> Vec<Rect> {
    let mut rects = Vec::with_capacity(plan.items.len());
    for item in &plan.items {
        let height = item.src_bottom_mon - item.src_top_mon;
        if item.src_w <= 0 || height <= 0 {
            continue;
        }
        rects.push(Rect {
            left: item.src_left_mon,
            top: item.src_top_mon,
            right: item.src_left_mon + item.src_w,
            bottom: item.src_bottom_mon,
        });
    }
    rects
}

impl WaylandApp {
    fn reallocate_buffers(&mut self, qh: &QueueHandle<Self>) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let old_generation = self.buffer_generation;
        let retired =
            retire_in_use_buffers(&mut self.buffers, self.ring.in_use, old_generation);
        self.retired_buffers.extend(retired);
        self.buffer_generation = old_generation.wrapping_add(1);
        let generation = self.buffer_generation;
        self.ring = DoubleBufferRing::new();
        self.slot_generations = [0, 0];
        self.buffer_size = (self.width, self.height);
        self.pixmap = None;
        self.last_pixmap_dirty = None;
        self.slot_dirty_rects = [None, None];
        self.last_committed_plan = None;
        let wl_shm = self.shm.wl_shm().clone();
        for idx in 0..2 {
            if let Some(buffer) = allocate_shm_buffer(
                &wl_shm,
                qh,
                self.width,
                self.height,
                generation,
                idx,
            ) {
                self.buffers[idx] = Some(buffer);
                self.slot_generations[idx] = generation;
            }
        }
        self.callback = None;
        self.pacer.reset_frame_wait();
    }

    fn on_buffer_release(&mut self, udata: usize) {
        let generation = (udata / 2) as u64;
        let idx = udata % 2;
        if let Some(buffer) = take_retired_buffer(&mut self.retired_buffers, generation, idx) {
            drop(buffer);
        }
        if idx < 2 && self.slot_generations[idx] == generation {
            self.ring.release(idx);
        }
    }

    fn drain_ready_plans(&mut self, qh: &QueueHandle<Self>, now: Instant) {
        loop {
            if !self.pacer.can_commit(now) {
                break;
            }
            let available = [self.buffers[0].is_some(), self.buffers[1].is_some()];
            let Some(idx) = self.ring.acquire_available(available) else {
                break;
            };
            let Some(plan) = self.pacer.take_pending() else {
                self.ring.release(idx);
                break;
            };
            if self
                .last_committed_plan
                .as_ref()
                .is_some_and(|last| plan_content_eq(last, &plan))
            {
                self.ring.release(idx);
                continue;
            }
            match self.draw_plan_into_slot(idx, plan, qh, now) {
                Ok(true) => {}
                Ok(false) => {
                    self.ring.release(idx);
                }
                Err(plan) => {
                    self.ring.release(idx);
                    restore_plan_if_empty(&mut self.pacer, plan);
                    break;
                }
            }
        }
    }

    fn draw_plan_into_slot(
        &mut self,
        idx: usize,
        plan: RenderPlan,
        qh: &QueueHandle<Self>,
        now: Instant,
    ) -> std::result::Result<bool, RenderPlan> {
        if !self.configured || self.width == 0 || self.height == 0 {
            return Err(plan);
        }
        let required_len = self.width as usize * self.height as usize * 4;
        let Some(buffer) = self.buffers[idx].as_ref() else {
            return Err(plan);
        };
        if buffer.len < required_len {
            return Err(plan);
        }
        if self.layer.is_none() {
            return Err(plan);
        }
        let needs_pixmap = match self.pixmap.as_ref() {
            Some(pixmap) => pixmap.width() != self.width || pixmap.height() != self.height,
            None => true,
        };
        if needs_pixmap {
            let Some(pixmap) = Pixmap::new(self.width, self.height) else {
                return Err(plan);
            };
            self.pixmap = Some(pixmap);
            self.last_pixmap_dirty = None;
        }
        if let Some(old_dirty) = self.last_pixmap_dirty {
            if let Some(pixmap) = self.pixmap.as_mut() {
                clear_pixmap_rect(pixmap, old_dirty);
            }
        }
        let mut curr_dirty: Option<Rect> = None;
        let mut prepared = Vec::new();
        if plan.visible {
            let mut items = plan.items.clone();
            for item in &mut items {
                force_opaque_item(item);
            }
            let (mut prepared_items, _masks) = prepare_draw_items(
                &mut items,
                &plan.source_obstacles,
                plan.scan_offset,
                self.width as i32,
                self.height as i32,
                &mut self.font_system,
                &self.appearance,
            );
            for item in &mut items {
                force_opaque_item(item);
            }
            for item in &mut prepared_items {
                force_opaque_prepared(item);
            }
            if let Some(pixmap) = self.pixmap.as_mut() {
                render_items_to_pixmap_clipped(
                    pixmap,
                    &mut self.font_system,
                    &mut self.swash_cache,
                    &prepared_items,
                    &self.appearance,
                    &plan.occluding_rects,
                );
            }
            curr_dirty =
                prepared_items_dirty_rect(&prepared_items, self.width as i32, self.height as i32);
            prepared = prepared_items;
        }
        let mut damage = union_opt_rect(self.slot_dirty_rects[idx], curr_dirty);
        if damage.is_none() {
            let previous_had_content = self
                .last_committed_plan
                .as_ref()
                .is_some_and(|previous| previous.visible && !previous.items.is_empty());
            if previous_had_content {
                damage = Some(Rect {
                    left: 0,
                    top: 0,
                    right: self.width as i32,
                    bottom: self.height as i32,
                });
            }
        }
        let Some(damage) = damage else {
            self.last_pixmap_dirty = curr_dirty;
            self.slot_dirty_rects[idx] = curr_dirty;
            self.last_committed_plan = Some(plan);
            return Ok(false);
        };
        let Some(pixmap) = self.pixmap.as_ref() else {
            return Err(plan);
        };
        let Some(buffer) = self.buffers[idx].as_mut() else {
            return Err(plan);
        };
        let dst = unsafe { std::slice::from_raw_parts_mut(buffer.ptr as *mut u8, buffer.len) };
        blit_rgba_to_bgra_rect(
            pixmap.data(),
            dst,
            self.width as usize,
            self.height as usize,
            damage,
        );
        let Some(layer) = self.layer.as_ref() else {
            return Err(plan);
        };
        let surf = layer.wl_surface().clone();
        let wl_buffer = self.buffers[idx].as_ref().unwrap().buffer.clone();
        self.callback_generation = self.callback_generation.wrapping_add(1);
        let callback_generation = self.callback_generation;
        self.current_callback_generation = callback_generation;
        self.callback = Some(surf.frame(qh, callback_generation));
        surf.attach(Some(&wl_buffer), 0, 0);
        let _ = surf.damage_buffer(damage.left, damage.top, damage.width(), damage.height());
        surf.commit();
        self.last_pixmap_dirty = curr_dirty;
        self.slot_dirty_rects[idx] = curr_dirty;
        record_overlay_commit(self.trace.as_ref(), &plan, &prepared, idx);
        self.pacer.mark_committed(now);
        self.last_committed_plan = Some(plan);
        if let Ok(mut slots) = self.committed_slots.lock() {
            slots.push(idx);
        }
        Ok(true)
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_inplace_patch(
    pixmap: &mut Pixmap,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    solid_rgb: [u8; 3],
    gradient: Option<BackgroundGradient>,
    alpha: u8,
    rounded_busy: bool,
    sharp_edges: bool,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(pw);
    let y1 = (y + h).min(ph);
    if x0 >= x1 || y0 >= y1 || w <= 0 || h <= 0 {
        return;
    }
    let feather = if rounded_busy {
        4.0f32
    } else if sharp_edges {
        0.0f32
    } else {
        2.0f32
    };
    let radius = if rounded_busy {
        6.0f32.min((w.min(h) as f32) / 2.0)
    } else {
        0.0
    };
    let pixels = pixmap.pixels_mut();
    for py in y0..y1 {
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let fy = py as f32 + 0.5;
            let lx = fx - x as f32;
            let ly = fy - y as f32;
            let dist = if rounded_busy {
                let qx = (lx - w as f32 / 2.0).abs() - (w as f32 / 2.0 - radius);
                let qy = (ly - h as f32 / 2.0).abs() - (h as f32 / 2.0 - radius);
                let outside = qx.max(0.0).hypot(qy.max(0.0));
                let inside = qx.max(qy).min(0.0);
                radius - outside - inside
            } else {
                lx.min(w as f32 - lx).min(ly).min(h as f32 - ly)
            };
            let cov = if dist <= 0.0 {
                0.0
            } else if dist >= feather {
                1.0
            } else {
                let t = dist / feather;
                t * t * (3.0 - 2.0 * t)
            };
            let a = (alpha as f32 * cov).round() as u8;
            if a == 0 {
                continue;
            }
            let rgb = gradient
                .map(|g| g.sample((fx - x as f32) / w as f32, (fy - y as f32) / h as f32))
                .unwrap_or(solid_rgb);
            let idx = (py as usize) * (pw as usize) + px as usize;
            blend_pixel_premul(&mut pixels[idx], rgb[0], rgb[1], rgb[2], a);
        }
    }
}

#[inline]
fn blend_pixel_premul(dst: &mut PremultipliedColorU8, sr: u8, sg: u8, sb: u8, sa: u8) {
    let sa_u32 = sa as u32;
    let inv_a = 255 - sa_u32;
    let src_r = (sr as u32 * sa_u32 + 127) / 255;
    let src_g = (sg as u32 * sa_u32 + 127) / 255;
    let src_b = (sb as u32 * sa_u32 + 127) / 255;

    let out_r = (src_r + (dst.red() as u32 * inv_a + 127) / 255).min(255) as u8;
    let out_g = (src_g + (dst.green() as u32 * inv_a + 127) / 255).min(255) as u8;
    let out_b = (src_b + (dst.blue() as u32 * inv_a + 127) / 255).min(255) as u8;
    let out_a = (sa_u32 + (dst.alpha() as u32 * inv_a + 127) / 255).min(255) as u8;

    if let Some(px) = PremultipliedColorU8::from_rgba(out_r, out_g, out_b, out_a) {
        *dst = px;
    }
}

fn blit_background_patch(
    pixmap: &mut Pixmap,
    patch: &waytrans_core::BackgroundPatch,
    max_alpha: u8,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let x0 = patch.left.max(0);
    let y0 = patch.top.max(0);
    let x1 = (patch.left + patch.width as i32).min(pw);
    let y1 = (patch.top + patch.height as i32).min(ph);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let pixels = pixmap.pixels_mut();
    for py in y0..y1 {
        for px in x0..x1 {
            let li = (py - patch.top) as usize * patch.width as usize + (px - patch.left) as usize;
            let m = patch.mask[li];
            if m == 0 {
                continue;
            }
            let a = ((m as u32 * max_alpha as u32 + 127) / 255) as u8;
            if a == 0 {
                continue;
            }
            blend_pixel_premul(
                &mut pixels[py as usize * pw as usize + px as usize],
                patch.rgb[li * 3],
                patch.rgb[li * 3 + 1],
                patch.rgb[li * 3 + 2],
                a,
            );
        }
    }
}

fn render_text_glyphs(
    pixmap: &mut Pixmap,
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    buf: &Buffer,
    origin_x: i32,
    origin_y: i32,
    color: TextColor,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let pixels = pixmap.pixels_mut();
    buf.draw(font_system, swash_cache, color, |gx, gy, gw, gh, c| {
        let a = c.a();
        if a == 0 || gw == 0 || gh == 0 {
            return;
        }
        let x0 = (origin_x + gx).max(0);
        let y0 = (origin_y + gy).max(0);
        let x1 = (origin_x + gx + gw as i32).min(pw);
        let y1 = (origin_y + gy + gh as i32).min(ph);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (r, g, b) = (c.r(), c.g(), c.b());
        let stride = pw as usize;
        for py in y0..y1 {
            let row = py as usize * stride;
            for px in x0..x1 {
                blend_pixel_premul(&mut pixels[row + px as usize], r, g, b, a);
            }
        }
    });
}

fn measure_text(
    font_system: &mut FontSystem,
    text: &str,
    font_size: f32,
    max_width: Option<f32>,
    font_family: Option<&str>,
) -> (Buffer, f32, f32, usize) {
    let line_h = (font_size * 1.22).ceil();
    let mut buf = Buffer::new(font_system, Metrics::new(font_size, line_h));
    buf.set_wrap(
        font_system,
        if max_width.is_some() {
            Wrap::WordOrGlyph
        } else {
            Wrap::None
        },
    );
    buf.set_size(font_system, max_width, None);
    let family = font_family
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Family::Name)
        .unwrap_or(Family::SansSerif);
    let attrs = Attrs::new().family(family).weight(Weight::SEMIBOLD);
    buf.set_text(font_system, text, attrs, Shaping::Advanced);
    buf.shape_until_scroll(font_system, false);

    let mut max_w = 0.0_f32;
    let mut total_h = 0.0_f32;
    let mut line_count = 0usize;
    for run in buf.layout_runs() {
        max_w = max_w.max(run.line_w);
        total_h = total_h.max(run.line_top + line_h);
        line_count += 1;
    }
    if line_count == 0 {
        total_h = line_h;
    }
    (buf, max_w.ceil(), total_h.ceil(), line_count)
}

fn balanced_wrap_text(
    font_system: &mut FontSystem,
    text: &str,
    font_size: f32,
    max_width: f32,
    font_family: Option<&str>,
) -> String {
    if text.contains('\n') || max_width < 8.0 {
        return text.to_string();
    }
    let (_, nat_w, _, _) = measure_text(font_system, text, font_size, None, font_family);
    if nat_w <= max_width {
        return text.to_string();
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() < 2 {
        return text.to_string();
    }
    let space_w = (measure_text(font_system, "a b", font_size, None, font_family).1
        - measure_text(font_system, "a", font_size, None, font_family).1
        - measure_text(font_system, "b", font_size, None, font_family).1)
        .max(1.0);
    let widths: Vec<f32> = words
        .iter()
        .map(|w| measure_text(font_system, w, font_size, None, font_family).1)
        .collect();
    let max_word = widths.iter().copied().fold(0.0_f32, f32::max);
    if max_word > max_width {
        return text.to_string();
    }
    let count_lines = |limit: f32| -> usize {
        let mut lines = 1usize;
        let mut cur = 0.0_f32;
        for &w in &widths {
            let add = if cur == 0.0 { w } else { space_w + w };
            if cur > 0.0 && cur + add > limit {
                lines += 1;
                cur = w;
            } else {
                cur += add;
            }
        }
        lines
    };
    let target = count_lines(max_width);
    if target <= 1 {
        return text.to_string();
    }
    let mut lo = max_word;
    let mut hi = max_width;
    for _ in 0..18 {
        let mid = (lo + hi) * 0.5;
        if count_lines(mid) <= target {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let limit = hi.min(max_width);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0.0_f32;
    for (word, &w) in words.iter().zip(widths.iter()) {
        let add = if cur.is_empty() { w } else { space_w + w };
        if !cur.is_empty() && cur_w + add > limit {
            lines.push(cur);
            cur = (*word).to_string();
            cur_w = w;
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(word);
            cur_w += add;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.len() != target {
        return text.to_string();
    }
    for line in &lines {
        let (_, lw, _, lc) = measure_text(font_system, line, font_size, None, font_family);
        if lw > max_width || lc > 1 {
            return text.to_string();
        }
    }
    lines.join("\n")
}

pub fn inplace_palette(bg_rgba: Option<[u8; 4]>) -> ([u8; 4], [u8; 3]) {
    OverlayAppearance::default().resolve_inplace_palette(bg_rgba)
}

pub fn render_item_to_pixmap(
    pixmap: &mut Pixmap,
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    item: &PreparedDraw,
    appearance: &OverlayAppearance,
) {
    if item.mask_mode == MaskMode::Ignore || item.text.trim().is_empty() {
        return;
    }
    let pad_x = 4.0;
    let resolved =
        appearance.resolve_inplace_style(item.bg_rgba, item.bg_gradient, item.text_style);
    let (fx, fy, fw, fh) = if item.mask_mode == MaskMode::InkPatch
        && appearance.contrast == waytrans_core::ContrastMode::Auto
    {
        if let Some(patch) = &item.bg_patch {
            blit_background_patch(pixmap, patch, resolved.bg_rgba[3]);
            (item.x, item.y, item.w, item.h)
        } else {
            let rect = if let Some(surf) = item.text_style.and_then(|s| s.surface_rect) {
                let x0 = item.x.max(surf.left + 1);
                let y0 = item.y.max(surf.top + 1);
                let x1 = (item.x + item.w).min(surf.right - 1).max(x0 + 1);
                let y1 = (item.y + item.h).min(surf.bottom - 1).max(y0 + 1);
                (x0, y0, x1 - x0, y1 - y0)
            } else {
                (item.x, item.y, item.w, item.h)
            };
            fill_inplace_patch(
                pixmap,
                rect.0,
                rect.1,
                rect.2,
                rect.3,
                [
                    resolved.bg_rgba[0],
                    resolved.bg_rgba[1],
                    resolved.bg_rgba[2],
                ],
                resolved.bg_gradient,
                resolved.bg_rgba[3],
                resolved.busy_background,
                false,
            );
            rect
        }
    } else {
        let mut is_tight_pill = false;
        let rect = if let Some(surf) = item.text_style.and_then(|s| s.surface_rect) {
            is_tight_pill = TextBlockStyle::is_tight_pill_surface(surf, item.h);
            if is_tight_pill {
                let x0 = item.x.max(surf.left + 2);
                let y0 = item.y.max(surf.top + 1);
                let x1 = (item.x + item.w).min(surf.right - 2).max(x0 + 1);
                let y1 = (item.y + item.h).min(surf.bottom - 1).max(y0 + 1);
                (x0, y0, x1 - x0, y1 - y0)
            } else {
                (item.x, item.y, item.w, item.h)
            }
        } else {
            (item.x, item.y, item.w, item.h)
        };
        let sharp_edges = item.mask_mode == MaskMode::OpaqueFill && is_tight_pill;
        fill_inplace_patch(
            pixmap,
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            [
                resolved.bg_rgba[0],
                resolved.bg_rgba[1],
                resolved.bg_rgba[2],
            ],
            resolved.bg_gradient,
            resolved.bg_rgba[3],
            resolved.busy_background,
            sharp_edges,
        );
        rect
    };

    let text_max_w = (fw as f32 - pad_x * 2.0).max(8.0);
    let (buf, _tw, th, _) = measure_text(
        font_system,
        &item.text,
        item.font_size,
        Some(text_max_w),
        appearance.font_family.as_deref(),
    );
    let centered = item
        .text_style
        .map(|s| s.centered_in_surface)
        .unwrap_or(false);
    let tw_i = _tw.ceil() as i32;
    let th_i = th.ceil() as i32;
    let desired_tx = if centered {
        fx + ((fw - tw_i) / 2).max(pad_x as i32)
    } else {
        fx + pad_x as i32
    };
    let text_x = desired_tx.clamp(fx, (fx + fw - tw_i).max(fx));
    let text_y = (fy + (fh - th_i).max(0) / 2).clamp(fy, (fy + fh - th_i).max(fy));
    if let Some([out_r, out_g, out_b, out_a]) = resolved.outline_rgba {
        if out_a > 0 {
            let outline = TextColor::rgba(out_r, out_g, out_b, out_a);
            for (ox, oy) in [
                (-1, 0),
                (1, 0),
                (0, -1),
                (0, 1),
                (-1, -1),
                (1, 1),
                (-1, 1),
                (1, -1),
            ] {
                render_text_glyphs(
                    pixmap,
                    font_system,
                    swash_cache,
                    &buf,
                    text_x + ox,
                    text_y + oy,
                    outline,
                );
            }
        }
    }
    render_text_glyphs(
        pixmap,
        font_system,
        swash_cache,
        &buf,
        text_x,
        text_y,
        TextColor::rgb(resolved.fg_rgb[0], resolved.fg_rgb[1], resolved.fg_rgb[2]),
    );
}

pub fn render_items_to_pixmap_clipped(
    pixmap: &mut Pixmap,
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    items: &[PreparedDraw],
    appearance: &OverlayAppearance,
    occluding_rects: &[Rect],
) {
    for item in items {
        render_item_to_pixmap(pixmap, font_system, swash_cache, item, appearance);
    }
    for &rect in occluding_rects {
        clear_pixmap_rect(pixmap, rect);
    }
}

/// Lay out subtitle items so `Inplace` replacement patches fully cover original text strokes
/// with outward bleed padding and cleanly fitted typography.
pub fn prepare_draw_items(
    items: &mut [OverlayItem],
    source_obstacles: &[Rect],
    scan_offset: (i32, i32),
    mon_w: i32,
    mon_h: i32,
    font_system: &mut FontSystem,
    appearance: &OverlayAppearance,
) -> (Vec<PreparedDraw>, Vec<Rect>) {
    let items_snapshot = items.to_vec();
    let font_name = appearance.font_family.as_deref();
    let mut resolved_fonts = Vec::with_capacity(items.len());
    let mut resolved_texts: Vec<String> = Vec::with_capacity(items.len());

    for item in items.iter_mut() {
        let mut font_px = appearance.scaled_font_px(item.font_size);
        let src_h = (item.src_bottom_mon - item.src_top_mon).max(0);
        let src_w = item.src_w.max(0);

        if item.trans.trim().is_empty() {
            resolved_fonts.push(font_px);
            resolved_texts.push(String::new());
            continue;
        }

        if item.mask_mode != MaskMode::Ignore {
            let tight_ink = if item.mask_mode == MaskMode::OpaqueFill {
                item.text_style.and_then(|s| s.ink_rect)
            } else {
                None
            };
            let src_left = item.src_left_mon;
            let src_top = item.src_top_mon;
            let src_right = item.src_left_mon + src_w;
            let src_bottom = item.src_bottom_mon;
            let (eff_left, eff_top, eff_right, eff_bottom) = match tight_ink {
                Some(ink) if ink.width() >= 4 && ink.height() >= 4 => {
                    let surf = item.text_style.and_then(|s| s.surface_rect);
                    let tight_pill_surf = surf.is_some_and(|s| {
                        TextBlockStyle::is_tight_pill_surface(s, ink.height().max(src_h))
                    });
                    let expand_edge = |delta: i32| {
                        if tight_pill_surf {
                            if delta > 0 && delta <= 10 {
                                delta.min(6)
                            } else {
                                0
                            }
                        } else if delta > 0 && delta <= 6 {
                            delta
                        } else {
                            0
                        }
                    };
                    let u_left = ink.left - expand_edge(ink.left - src_left);
                    let u_top = ink.top - expand_edge(ink.top - src_top);
                    let u_right = ink.right + expand_edge(src_right - ink.right);
                    let u_bottom = ink.bottom + expand_edge(src_bottom - ink.bottom);
                    if let Some(surf) = surf {
                        (
                            u_left.max(surf.left + 2).min(ink.left),
                            u_top.max(surf.top + 1).min(ink.top),
                            u_right.min(surf.right - 2).max(ink.right),
                            u_bottom.min(surf.bottom - 1).max(ink.bottom),
                        )
                    } else {
                        (u_left, u_top, u_right, u_bottom)
                    }
                }
                _ => (src_left, src_top, src_right, src_bottom),
            };
            let eff_w = (eff_right - eff_left).max(1);
            let eff_h = (eff_bottom - eff_top).max(1);

            let pad_x: i32 = 4;
            let pad_y: i32 = 2;
            let has_tight_surface = item
                .text_style
                .and_then(|s| s.surface_rect)
                .is_some_and(|surf| {
                    TextBlockStyle::is_tight_pill_surface(surf, eff_h.max(src_h))
                });
            let cover_pad_x = if tight_ink.is_some() {
                if has_tight_surface {
                    inplace_bleed_x(src_h).max(4)
                } else {
                    2
                }
            } else {
                inplace_bleed_x(src_h)
            };
            let cover_pad_y = if tight_ink.is_some() {
                if has_tight_surface {
                    inplace_bleed_y(src_h).max(4)
                } else {
                    2
                }
            } else {
                inplace_bleed_y(src_h)
            };

            let item_x0 = eff_left;
            let item_x1 = item_x0 + eff_w.max(item.max_width);

            let prev_above_bottom = items_snapshot
                .iter()
                .filter(|other| {
                    let ot = other
                        .text_style
                        .and_then(|s| s.ink_rect)
                        .map(|r| r.top)
                        .unwrap_or(other.src_top_mon);
                    let ob = other
                        .text_style
                        .and_then(|s| s.ink_rect)
                        .map(|r| r.bottom)
                        .unwrap_or(other.src_bottom_mon);
                    ot < eff_top - 8 && ob <= eff_top + 4 && {
                        let ox0 = other.src_left_mon;
                        let ox1 = ox0 + other.src_w.max(other.max_width);
                        item_x0 < ox1 && ox0 < item_x1
                    }
                })
                .map(|other| {
                    other
                        .text_style
                        .and_then(|s| s.ink_rect)
                        .map(|r| r.bottom)
                        .unwrap_or(other.src_bottom_mon)
                })
                .max();

            let next_below_top = items_snapshot
                .iter()
                .filter(|other| {
                    let ot = other
                        .text_style
                        .and_then(|s| s.ink_rect)
                        .map(|r| r.top)
                        .unwrap_or(other.src_top_mon);
                    ot > eff_top + (eff_h / 2).max(16) && {
                        let ox0 = other.src_left_mon;
                        let ox1 = ox0 + other.src_w.max(other.max_width);
                        item_x0 < ox1 && ox0 < item_x1
                    }
                })
                .map(|other| {
                    let ot = other
                        .text_style
                        .and_then(|s| s.ink_rect)
                        .map(|r| r.top)
                        .unwrap_or(other.src_top_mon);
                    let surf_top = other
                        .text_style
                        .and_then(|s| s.surface_rect)
                        .filter(|sr| {
                            let oh = (other.src_bottom_mon - other.src_top_mon).max(1);
                            TextBlockStyle::is_tight_pill_surface(*sr, oh)
                        })
                        .map(|sr| sr.top);
                    surf_top.map(|st| st.min(ot)).unwrap_or(ot)
                })
                .min();

            let prev_left_right = items_snapshot
                .iter()
                .filter(|other| {
                    other.src_top_mon < eff_bottom + 4
                        && other.src_bottom_mon > eff_top - 4
                        && other.src_left_mon + other.src_w <= eff_left + 4
                })
                .map(|other| other.src_left_mon + other.src_w)
                .max();

            let mut cover_left = (eff_left - cover_pad_x).max(4);
            if item.mask_mode == MaskMode::InkPatch {
                if let Some(ref patch) = item.bg_patch {
                    if patch.left < cover_left {
                        let min_allowed = item
                            .text_style
                            .and_then(|s| s.surface_rect)
                            .map(|sr| sr.left + 2)
                            .unwrap_or(4)
                            .max(4);
                        cover_left = cover_left.min(patch.left.max(min_allowed));
                    }
                }
            }
            if let Some(lr) = prev_left_right {
                cover_left = cover_left.max(lr + 2).min(eff_left.max(4));
            }
            let mut cover_right = (eff_right + cover_pad_x).min(mon_w - 4);
            if item.mask_mode == MaskMode::InkPatch {
                if let Some(ref patch) = item.bg_patch {
                    let patch_right = patch.left + patch.width as i32;
                    if patch_right > cover_right {
                        let max_allowed = item
                            .text_style
                            .and_then(|s| s.surface_rect)
                            .map(|sr| sr.right - 2)
                            .unwrap_or(mon_w - 4)
                            .min(mon_w - 4);
                        cover_right = cover_right.max(patch_right.min(max_allowed));
                    }
                }
            }

            let mut cover_top = (eff_top - cover_pad_y).max(4);
            if let Some(ab) = prev_above_bottom {
                cover_top = cover_top.max(ab + 2).min(eff_top.max(4));
            }
            let mut cover_bottom = (eff_bottom + cover_pad_y).min(mon_h - 4);
            if let Some(nt) = next_below_top {
                cover_bottom = cover_bottom.min((nt - 2).max(cover_top + 16));
            }
            if let Some(surf) = item.text_style.and_then(|s| s.surface_rect) {
                if TextBlockStyle::is_tight_pill_surface(surf, eff_h) {
                    cover_left = cover_left.max(surf.left + 2);
                    cover_right = cover_right.min(surf.right - 2).max(cover_left + 1);
                    cover_top = cover_top.max(surf.top + 1).min(surf.bottom - 15);
                    cover_bottom = cover_bottom.min(surf.bottom - 1).max(cover_top + 1);
                }
            }

            let base_w = (cover_right - cover_left).max(1);
            let base_h = (cover_bottom - cover_top).max(0);
            let avail_w = (mon_w - cover_left - 4).max(80);
            let mut probe = item.clone();
            probe.pos_x = cover_left;
            let col_limit =
                compute_inplace_wrap_width(&probe, avail_w, &items_snapshot, source_obstacles)
                    .min(avail_w)
                    .max(base_w.min(avail_w));
            let centered_in_surface = item
                .text_style
                .map(|s| s.centered_in_surface)
                .unwrap_or(false);
            let surf = item.text_style.and_then(|s| s.surface_rect);
            let max_room = if centered_in_surface {
                surf.map(|surf| {
                    ((surf.width() - 12).max(base_w))
                        .min(((src_w as f64 * 2.25).round() as i32).max(src_w + 260))
                        .min(mon_w - 8)
                })
                .unwrap_or(col_limit)
            } else {
                col_limit
            };
            let mut max_allowed_h = next_below_top
                .map(|nt| (nt - cover_top - 2).max(24))
                .or_else(|| Some((mon_h - cover_top - 4).max(40)));
            if let Some(surf) = item.text_style.and_then(|s| s.surface_rect) {
                if TextBlockStyle::is_tight_pill_surface(surf, src_h) {
                    let pill_h = (surf.bottom - 1 - cover_top).max(20);
                    max_allowed_h = Some(max_allowed_h.map(|mh| mh.min(pill_h)).unwrap_or(pill_h));
                }
            }

            let inner_base = (base_w - pad_x * 2).max(8);
            let inner_grow = (max_room - pad_x * 2).max(inner_base);
            let fit_at = |fs: &mut FontSystem, fpx: f32, inner_w: i32| -> (String, i32) {
                let wrapped = balanced_wrap_text(fs, &item.trans, fpx, inner_w as f32, font_name);
                let (_, _, th, _) =
                    measure_text(fs, &wrapped, fpx, Some(inner_w as f32), font_name);
                (wrapped, th as i32 + pad_y * 2)
            };

            let mut wrap_w = base_w;
            let mut keep_single_line = false;
            let (mut wrapped_text, mut measured_h) = fit_at(font_system, font_px, inner_base);
            let is_centered = item
                .text_style
                .map(|s| s.centered_in_surface)
                .unwrap_or(false);
            let is_narrow_single_line_slot = item.is_speaker
                && !item.trans.contains('\n')
                && item.mask_mode != MaskMode::Ignore
                && item.trans.chars().count() <= 24
                && src_h > 0
                && src_h <= 44
                && src_w > 0
                && src_w <= 220;
            if is_centered {
                let (_, natural_w, _, lines) =
                    measure_text(font_system, &item.trans, font_px, None, font_name);
                let natural_w = natural_w as i32;
                if lines <= 1 && natural_w <= inner_grow {
                    wrapped_text = item.trans.clone();
                    measured_h = measure_text(
                        font_system,
                        &wrapped_text,
                        font_px,
                        Some(inner_grow as f32),
                        font_name,
                    )
                    .2 as i32
                        + pad_y * 2;
                    wrap_w = (natural_w + pad_x * 2).max(base_w).min(max_room);
                }
            } else if !item.trans.contains('\n')
                && (is_narrow_single_line_slot
                    || item.mask_mode == MaskMode::OpaqueFill
                    || src_h as f32 <= font_px * 2.4)
            {
                let orig_font_px = font_px;
                let overhang_cap = ((src_w as f64 * 1.35).round() as i32).max(src_w + 28);
                let single_line_limit = if is_narrow_single_line_slot {
                    if let Some(s) = surf {
                        (s.right - 2 - cover_left)
                            .min(col_limit)
                            .max(base_w.min(s.right - 2 - cover_left).max(16))
                    } else {
                        col_limit.min(overhang_cap).max(base_w)
                    }
                } else {
                    col_limit
                };
                let single_line_inner = (single_line_limit - pad_x * 2).max(8);
                let min_single_line_px = if is_narrow_single_line_slot {
                    8.0
                } else {
                    (orig_font_px * 0.72).max(13.0)
                };
                let mut try_px = orig_font_px;
                loop {
                    let (_, natural_w, natural_h, lines) =
                        measure_text(font_system, &item.trans, try_px, None, font_name);
                    let candidate_h = natural_h as i32 + pad_y * 2;
                    let fits_max_h = max_allowed_h.map(|mh| candidate_h <= mh).unwrap_or(true);
                    if lines <= 1 && natural_w as i32 <= single_line_inner && fits_max_h {
                        font_px = try_px;
                        wrapped_text = item.trans.clone();
                        measured_h = candidate_h;
                        wrap_w = (natural_w as i32 + pad_x * 2)
                            .max(base_w)
                            .min(single_line_limit);
                        keep_single_line = is_narrow_single_line_slot;
                        break;
                    }
                    if try_px <= min_single_line_px + 0.25 {
                        if is_narrow_single_line_slot {
                            let fallback_limit = col_limit.min(overhang_cap).max(single_line_limit);
                            font_px = try_px;
                            wrapped_text = item.trans.clone();
                            measured_h = candidate_h;
                            wrap_w = (natural_w as i32 + pad_x * 2)
                                .max(base_w)
                                .min(fallback_limit);
                            keep_single_line = true;
                        }
                        break;
                    }
                    try_px = (try_px * 0.92).max(min_single_line_px);
                }
            }
            if base_h > 0 && wrap_w == base_w && !keep_single_line {
                while measured_h > base_h && font_px > 14.0 {
                    font_px = (font_px * 0.9).max(14.0);
                    let (wt, mh) = fit_at(font_system, font_px, inner_base);
                    wrapped_text = wt;
                    measured_h = mh;
                }
                if measured_h > base_h && inner_grow > inner_base {
                    let (wt, mh) = fit_at(font_system, font_px, inner_grow);
                    if mh < measured_h {
                        wrapped_text = wt;
                        wrap_w = max_room;
                    }
                }
            }
            if let Some(max_h) = max_allowed_h {
                let active_inner = (wrap_w - pad_x * 2).max(8);
                while measured_h > max_h && font_px > 12.0 {
                    font_px = (font_px * 0.9).max(12.0);
                    let (wt, mh) = fit_at(font_system, font_px, active_inner);
                    wrapped_text = wt;
                    measured_h = mh;
                }
                if measured_h > max_h && inner_grow > active_inner {
                    let (wt, mh) = fit_at(font_system, font_px, inner_grow);
                    if mh < measured_h {
                        wrapped_text = wt;
                        wrap_w = max_room;
                    }
                }
            }

            let (_, actual_tw, actual_th, _) = measure_text(
                font_system,
                &wrapped_text,
                font_px,
                Some((wrap_w - pad_x * 2).max(8) as f32),
                font_name,
            );
            let mut render_w = (actual_tw.ceil() as i32 + pad_x * 2)
                .max(base_w)
                .min(max_room);
            let mut label_h = (actual_th.ceil() as i32 + pad_y * 2).max(base_h);
            if let Some(max_h) = max_allowed_h {
                label_h = label_h.min(max_h);
            }
            if centered_in_surface {
                if let Some(surf) = surf {
                    let centered_x = ((surf.left + surf.right - render_w) / 2)
                        .clamp(surf.left + 2, (surf.right - 2 - render_w).max(surf.left + 2));
                    let src_left = item.src_left_mon - 2;
                    let src_right = item.src_left_mon + src_w + 2;
                    if centered_x > src_left || centered_x + render_w < src_right {
                        let span = src_right - src_left;
                        render_w = render_w.max(span).min(max_room);
                    }
                }
            }
            let max_h_in_surf = surf.and_then(|s| {
                if s.bottom - 1 > s.top + 14 && s.right - 2 > s.left + 16 {
                    Some((s.bottom - s.top - 2).max(16))
                } else {
                    None
                }
            });
            if let Some(surf) = surf {
                if surf.bottom - 1 > surf.top + 14 && surf.right - 2 > surf.left + 16 {
                    cover_left =
                        cover_left.clamp(surf.left + 2, (surf.right - 18).max(surf.left + 2));
                    let max_w_in_surf = (surf.right - 2 - cover_left).max(16);
                    render_w = render_w.min(max_w_in_surf);
                    let max_h = max_h_in_surf.unwrap_or(label_h);
                    label_h = label_h.min(max_h);
                    cover_top = cover_top
                        .max(surf.top + 1)
                        .min((surf.bottom - 1 - label_h).max(surf.top + 1));
                }
            }
            let final_inner_w = (render_w - pad_x * 2).max(8) as f32;
            if keep_single_line {
                wrapped_text = item.trans.clone();
            } else {
                wrapped_text =
                    balanced_wrap_text(font_system, &item.trans, font_px, final_inner_w, font_name);
                if let Some(max_h) = max_h_in_surf {
                    let (_, _, th, _) = measure_text(
                        font_system,
                        &wrapped_text,
                        font_px,
                        Some(final_inner_w),
                        font_name,
                    );
                    let needed_h = th.ceil() as i32 + pad_y * 2;
                    if needed_h > label_h {
                        label_h = needed_h.min(max_h);
                        if let Some(surf) = surf {
                            cover_top = cover_top
                                .max(surf.top + 1)
                                .min((surf.bottom - 1 - label_h).max(surf.top + 1));
                        }
                    }
                }
            }
            let final_inner_h = (label_h - pad_y * 2).max(8) as f32;
            loop {
                let (_, tw, th, lines) = measure_text(
                    font_system,
                    &wrapped_text,
                    font_px,
                    if keep_single_line {
                        None
                    } else {
                        Some(final_inner_w)
                    },
                    font_name,
                );
                let single_line_ok = !keep_single_line || lines <= 1;
                if (single_line_ok && tw <= final_inner_w + 0.5 && th <= final_inner_h + 0.5)
                    || font_px <= 8.0
                {
                    break;
                }
                font_px = (font_px * 0.9).max(8.0);
                if !keep_single_line {
                    wrapped_text = balanced_wrap_text(
                        font_system,
                        &item.trans,
                        font_px,
                        final_inner_w,
                        font_name,
                    );
                }
            }
            item.est_height = label_h;
            item.actual_w = render_w;
            let (min_px, max_px) = match surf {
                Some(surf)
                    if surf.bottom - 1 > surf.top + 14 && surf.right - 2 > surf.left + 16 =>
                {
                    let lo = (surf.left + 2).max(4);
                    let hi = (surf.right - 2 - render_w).max(lo);
                    (lo, hi)
                }
                _ => (4, (mon_w - render_w - 4).max(4)),
            };
            let mut pos_x = if centered_in_surface {
                match surf {
                    Some(surf) => {
                        ((surf.left + surf.right - render_w) / 2).clamp(min_px, max_px)
                    }
                    None => cover_left.clamp(min_px, max_px),
                }
            } else {
                cover_left.clamp(min_px, max_px)
            };
            if centered_in_surface {
                let src_l = item.src_left_mon - 2;
                let src_r = item.src_left_mon + src_w + 2;
                if pos_x > src_l {
                    pos_x = (src_l.clamp(min_px, max_px)).min(pos_x);
                }
                if pos_x + render_w < src_r {
                    pos_x = (src_r + 2 - render_w).clamp(min_px, max_px);
                }
            }
            item.pos_x = pos_x;
            item.pos_y = cover_top.clamp(4, (mon_h - label_h - 4).max(4));
            resolved_fonts.push(font_px);
            resolved_texts.push(wrapped_text);
        } else {
            let (_, nat_w, nat_h, _) =
                measure_text(font_system, &item.trans, font_px, None, font_name);
            let avail_w = (mon_w - item.pos_x - 10).max(80);
            let rw = avail_w.min(item.max_width.max(nat_w as i32 + 6));
            let measured_h = if (nat_w as i32 + 6) > avail_w {
                let (_, _, wrap_h, _) = measure_text(
                    font_system,
                    &item.trans,
                    font_px,
                    Some((rw - 4).max(40) as f32),
                    font_name,
                );
                wrap_h as i32 + 2
            } else {
                nat_h as i32 + 2
            };
            let label_h = item.est_height.max(measured_h);
            item.est_height = label_h;
            item.actual_w = rw;
            item.pos_x = item.pos_x.clamp(4, (mon_w - rw - 4).max(4));
            let above_y = item.src_top_mon - label_h - 5;
            item.pos_y = if above_y >= 8 {
                above_y.clamp(4, (mon_h - label_h - 8).max(4))
            } else {
                (item.src_bottom_mon + 5).clamp(4, (mon_h - label_h - 8).max(4))
            };
            resolved_fonts.push(font_px);
            resolved_texts.push(item.trans.clone());
        }
    }

    let all_inplace = items.iter().all(|i| i.mask_mode != MaskMode::Ignore);
    let effective_obstacles = if all_inplace { &[][..] } else { source_obstacles };
    resolve_subtitle_collisions(items, mon_h, effective_obstacles, true);

    for (idx, item) in items.iter_mut().enumerate() {
        if item.mask_mode == MaskMode::Ignore || resolved_texts[idx].trim().is_empty() {
            continue;
        }
        let inner_w = (item.actual_w - 8).max(8) as f32;
        let needed_height = |fs: &mut FontSystem, text: &str, fpx: f32| -> i32 {
            measure_text(fs, text, fpx, Some(inner_w), font_name)
                .2
                .ceil() as i32
                + 4
        };
        if needed_height(font_system, &resolved_texts[idx], resolved_fonts[idx]) <= item.est_height {
            continue;
        }
        let mut font_px = resolved_fonts[idx];
        let mut wrapped = resolved_texts[idx].clone();
        while font_px > 8.0 {
            font_px = (font_px * 0.9).max(8.0);
            wrapped = balanced_wrap_text(font_system, &item.trans, font_px, inner_w, font_name);
            if needed_height(font_system, &wrapped, font_px) <= item.est_height {
                break;
            }
        }
        resolved_fonts[idx] = font_px;
        resolved_texts[idx] = wrapped;
    }

    let mut prepared = Vec::with_capacity(items.len());
    let mut masks = Vec::with_capacity(items.len());
    for ((item, font_px), text) in items
        .iter()
        .zip(resolved_fonts.into_iter())
        .zip(resolved_texts.into_iter())
    {
        if item.mask_mode == MaskMode::Ignore || text.trim().is_empty() {
            continue;
        }
        prepared.push(PreparedDraw {
            x: item.pos_x,
            y: item.pos_y,
            w: item.actual_w,
            h: item.est_height,
            font_size: font_px,
            text,
            mask_mode: item.mask_mode,
            bg_patch: item.bg_patch.clone(),
            bg_rgba: item.bg_rgba,
            bg_gradient: item.bg_gradient,
            text_style: item.text_style,
        });
        let mut mask = Rect::from_xywh(item.pos_x, item.pos_y, item.actual_w, item.est_height);
        if item.mask_mode == MaskMode::InkPatch {
            if let Some(patch) = &item.bg_patch {
                mask = Rect {
                    left: mask.left.min(patch.left),
                    top: mask.top.min(patch.top),
                    right: mask.right.max(patch.left + patch.width as i32),
                    bottom: mask.bottom.max(patch.top + patch.height as i32),
                };
            }
        }
        masks.push(Rect {
            left: mask.left - scan_offset.0,
            top: mask.top - scan_offset.1,
            right: mask.right - scan_offset.0,
            bottom: mask.bottom - scan_offset.1,
        });
    }

    (prepared, masks)
}
impl Dispatch<wl_shm_pool::WlShmPool, usize> for WaylandApp {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for WaylandApp {
    fn event(
        state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        data: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.on_buffer_release(*data);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u64> for WaylandApp {
    fn event(
        state: &mut Self,
        _proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &u64,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            if *data == state.current_callback_generation {
                state.pacer.on_frame();
            }
        }
    }
}

impl CompositorHandler for WaylandApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }
    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }
    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for WaylandApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for WaylandApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if configure.new_size.0 > 0 && configure.new_size.1 > 0 {
            self.width = configure.new_size.0;
            self.height = configure.new_size.1;
        }
        if self.width > 0
            && self.height > 0
            && (self.buffer_size != (self.width, self.height)
                || self.buffers.iter().any(|b| b.is_none()))
        {
            self.reallocate_buffers(qh);
        }
        self.configured = true;
    }
}

impl ShmHandler for WaylandApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for WaylandApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

delegate_compositor!(WaylandApp);
delegate_output!(WaylandApp);
delegate_shm!(WaylandApp);
delegate_layer!(WaylandApp);
delegate_registry!(WaylandApp);

pub struct WaylandLayerOverlay {
    mailbox: Arc<LatestMailbox<RenderPlan>>,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    committed_slots: Arc<Mutex<Vec<usize>>>,
}

impl WaylandLayerOverlay {
    pub fn new(mon_w: u32, mon_h: u32, appearance: OverlayAppearance) -> Result<Self> {
        Self::new_for_output(mon_w, mon_h, None, appearance)
    }

    pub fn new_for_output(
        mon_w: u32,
        mon_h: u32,
        output_name: Option<&str>,
        appearance: OverlayAppearance,
    ) -> Result<Self> {
        let conn = Connection::connect_to_env()
            .map_err(|e| WaytransError::Overlay(format!("Wayland connection failed: {e}")))?;
        let (globals, mut event_queue) = registry_queue_init(&conn)
            .map_err(|e| WaytransError::Overlay(format!("Wayland registry init failed: {e}")))?;
        let qh = event_queue.handle();

        let compositor_state = CompositorState::bind(&globals, &qh)
            .map_err(|e| WaytransError::Overlay(format!("wl_compositor unavailable: {e}")))?;
        let layer_shell = LayerShell::bind(&globals, &qh)
            .map_err(|e| WaytransError::Overlay(format!("zwlr_layer_shell_v1 unavailable: {e}")))?;
        let shm = Shm::bind(&globals, &qh)
            .map_err(|e| WaytransError::Overlay(format!("wl_shm unavailable: {e}")))?;

        let committed_slots = Arc::new(Mutex::new(Vec::new()));
        let mut app = WaylandApp {
            registry_state: RegistryState::new(&globals),
            output_state: OutputState::new(&globals, &qh),
            _compositor_state: compositor_state,
            shm,
            _layer_shell: layer_shell,
            layer: None,
            configured: false,
            width: mon_w,
            height: mon_h,
            exit: false,
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            appearance,
            ring: DoubleBufferRing::new(),
            buffers: [None, None],
            retired_buffers: Vec::new(),
            slot_generations: [0, 0],
            buffer_generation: 0,
            buffer_size: (0, 0),
            pixmap: None,
            last_pixmap_dirty: None,
            slot_dirty_rects: [None, None],
            last_committed_plan: None,
            committed_slots: Arc::clone(&committed_slots),
            pacer: FramePacer::new(),
            callback: None,
            callback_generation: 0,
            current_callback_generation: 0,
            trace: TraceLogger::from_env(),
        };

        let _ = event_queue.roundtrip(&mut app);
        let _ = event_queue.roundtrip(&mut app);

        let target_output = output_name.and_then(|target| {
            app.output_state.outputs().find(|wl_out| {
                app.output_state
                    .info(wl_out)
                    .and_then(|info| info.name)
                    .as_deref()
                    == Some(target)
            })
        });

        let surface = app._compositor_state.create_surface(&qh);
        if let Ok(empty_region) = Region::new(&app._compositor_state) {
            surface.set_input_region(Some(empty_region.wl_region()));
        }

        let layer = app._layer_shell.create_layer_surface(
            &qh,
            surface,
            Layer::Overlay,
            Some("waytrans-hud-overlay"),
            target_output.as_ref(),
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT | Anchor::BOTTOM);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();
        app.layer = Some(layer);

        for _ in 0..8 {
            let _ = event_queue.roundtrip(&mut app);
            if app.configured {
                break;
            }
        }

        let mailbox = Arc::new(
            LatestMailbox::try_new()
                .map_err(|e| WaytransError::Overlay(format!("eventfd wake failed: {e}")))?,
        );
        let shutdown = Arc::new(AtomicBool::new(false));
        let mailbox_worker = Arc::clone(&mailbox);
        let shutdown_worker = Arc::clone(&shutdown);
        let worker = thread::spawn(move || {
            let qh_worker = event_queue.handle();
            let wake_raw = mailbox_worker.wake_raw_fd();
            loop {
                let _ = event_queue.dispatch_pending(&mut app);
                let _ = conn.flush();
                if app.exit || shutdown_worker.load(Ordering::SeqCst) {
                    break;
                }
                mailbox_worker.drain_wake();
                if let Some(plan) = mailbox_worker.take() {
                    app.pacer.offer(plan);
                }
                app.drain_ready_plans(&qh_worker, Instant::now());
                let _ = event_queue.dispatch_pending(&mut app);
                let _ = conn.flush();
                if app.exit || shutdown_worker.load(Ordering::SeqCst) {
                    break;
                }
                let Some(guard) = conn.prepare_read() else {
                    continue;
                };
                let timeout_ms =
                    if app.pacer.pending_plan().is_some() && app.pacer.frame_callback_pending() {
                        let remaining = app
                            .pacer
                            .last_commit_at
                            .map(|last| FramePacer::WATCHDOG.saturating_sub(last.elapsed()))
                            .unwrap_or(FramePacer::WATCHDOG);
                        (remaining.as_millis() as i64).max(1)
                    } else {
                        -1
                    };
                let wayland_fd = guard.connection_fd().as_raw_fd();
                let mut fds = [
                    libc::pollfd {
                        fd: wayland_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_raw,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms as libc::c_int) };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    drop(guard);
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if fds[0].revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    drop(guard);
                    break;
                }
                let wake_ready = fds[1].revents & libc::POLLIN != 0;
                if fds[0].revents & libc::POLLIN != 0 {
                    match guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                } else {
                    drop(guard);
                }
                if wake_ready {
                    mailbox_worker.drain_wake();
                }
            }
        });

        Ok(Self {
            mailbox,
            shutdown,
            worker: Some(worker),
            committed_slots,
        })
    }

    pub fn commit_count(&self) -> usize {
        self.committed_slots
            .lock()
            .map(|slots| slots.len())
            .unwrap_or(0)
    }

    pub fn committed_slots(&self) -> Vec<usize> {
        self.committed_slots
            .lock()
            .map(|slots| slots.clone())
            .unwrap_or_default()
    }
}

impl OverlayPresenter for WaylandLayerOverlay {
    fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>> {
        let rects = source_rects_for_plan(&plan);
        self.mailbox.try_send(plan);
        Ok(rects)
    }

    fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.mailbox.wake();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WaylandLayerOverlay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tiny_skia::Color;
    use waytrans_core::ContrastMode;

    #[test]
    fn multi_vn_background_patch_renders_seamlessly_across_game_styles() {
        use waytrans_core::diff::{sample_background_patch, sample_text_block_style};
        use waytrans_core::Frame;
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();
        let out_dir = std::env::var("WAYTRANS_RENDER_OUT_DIR").ok();
        let mut metric_rows = Vec::new();
        let names = [
            "01_translucent_glass.png",
            "02_pastel_vn.png",
            "03_parchment_jrpg.png",
            "04_nvl_busy_cg.png",
            "05_scifi_tech.png",
        ];
        for (scene, name) in names.iter().enumerate() {
            let (w, h) = (1000u32, 340u32);
            let mut rgb = vec![0u8; (w * h * 3) as usize];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let t = y as u8;
                    let mut c = match scene {
                        0 => [
                            235u8.saturating_sub(t / 2),
                            100u8.saturating_add(t / 3),
                            105u8.saturating_add(t / 4),
                        ],
                        1 => [
                            250,
                            218u8.saturating_add(t / 8),
                            231u8.saturating_add(t / 10),
                        ],
                        2 => [196 + (x % 8) as u8, 165 + (x % 5) as u8, 121],
                        3 => [
                            ((220usize.saturating_sub(y / 2)).min(230)) as u8,
                            112u8.saturating_add(t / 4),
                            150u8.saturating_add(t / 5),
                        ],
                        _ => [6, 35, 48],
                    };
                    if scene == 0 && y > 90 && (x / 80) % 3 != 1 {
                        c = [38, 45, 74];
                    }
                    if scene == 3 && (478..522).contains(&x) {
                        c = [176, 24, 38];
                    }
                    if scene == 4 && y % 4 < 2 {
                        c = [6, 31, 44];
                    }
                    let i = (y * w as usize + x) * 3;
                    rgb[i..i + 3].copy_from_slice(&c);
                }
            }
            let rect = Rect::from_xywh(42, 72, 916, 216);
            let mut frame = Frame::new(w, h, rgb);
            for y in rect.top as usize..rect.bottom as usize {
                for x in rect.left as usize..rect.right as usize {
                    let i = (y * w as usize + x) * 3;
                    let fill = match scene {
                        0 => [8, 16, 48],
                        1 => [255, 229 + (y % 18) as u8 / 6, 239],
                        2 => {
                            let fiber = ((x as f32 * 0.035).sin() * 3.0) as i16;
                            [226u8.saturating_add_signed(fiber as i8), 207, 166]
                        }
                        4 => [5, 38, 54],
                        _ => [0, 0, 0],
                    };
                    if scene != 3 {
                        let alpha = if scene == 0 { 158u32 } else { 255 };
                        for c in 0..3 {
                            frame.rgb[i + c] = ((fill[c] as u32 * alpha
                                + frame.rgb[i + c] as u32 * (255 - alpha)
                                + 127)
                                / 255) as u8;
                        }
                    }
                }
            }
            let tab_color = match scene {
                0 => [8, 16, 48],
                1 => [213, 125, 159],
                2 => [153, 91, 47],
                3 => [176, 24, 38],
                _ => [15, 138, 163],
            };
            for y in rect.top as usize - 28..rect.top as usize {
                for x in 68..260usize {
                    let i = (y * w as usize + x) * 3;
                    frame.rgb[i..i + 3].copy_from_slice(&tab_color);
                }
            }
            for (line, text) in [
                "The evening light fades across the quiet town.",
                "Somewhere beyond the rooftops, a familiar voice calls.",
            ]
            .iter()
            .enumerate()
            {
                let y = 118 + line as i32 * 76;
                if scene == 0 {
                    for py in (y - 24).max(0)..(y + 43).min(h as i32) {
                        for px in rect.left..rect.right {
                            let i = (py as usize * w as usize + px as usize) * 3;
                            for c in 0..3 {
                                frame.rgb[i + c] = ((frame.rgb[i + c] as u16 * 38) / 100) as u8;
                            }
                        }
                    }
                }
                let mut buf = Buffer::new(&mut font_system, Metrics::new(30.0, 39.0));
                buf.set_size(&mut font_system, Some(900.0), None);
                buf.set_text(
                    &mut font_system,
                    text,
                    Attrs::new().weight(Weight::SEMIBOLD),
                    Shaping::Advanced,
                );
                buf.shape_until_scroll(&mut font_system, false);
                let mut glyphs = Pixmap::new(w, h).unwrap();
                let ink_color = match scene {
                    1 => TextColor::rgb(74, 29, 66),
                    2 => TextColor::rgb(79, 48, 27),
                    4 if line == 1 => TextColor::rgb(255, 222, 82),
                    4 => TextColor::rgb(92, 235, 248),
                    _ => TextColor::rgb(250, 250, 246),
                };
                for (dx, dy) in [(-2, 0), (2, 0), (0, -2), (0, 2)] {
                    render_text_glyphs(
                        &mut glyphs,
                        &mut font_system,
                        &mut swash_cache,
                        &buf,
                        68 + dx,
                        y + dy,
                        TextColor::rgb(18, 15, 25),
                    );
                }
                render_text_glyphs(
                    &mut glyphs,
                    &mut font_system,
                    &mut swash_cache,
                    &buf,
                    68,
                    y,
                    ink_color,
                );
                for (i, px) in glyphs.pixels().iter().enumerate() {
                    if px.alpha() > 0 {
                        let a = px.alpha() as u32;
                        for c in 0..3 {
                            let channel = [px.red(), px.green(), px.blue()][c] as u32;
                            frame.rgb[i * 3 + c] = (channel
                                + (frame.rgb[i * 3 + c] as u32 * (255 - a) + 127) / 255)
                                .min(255) as u8;
                        }
                    }
                }
            }
            let patch = sample_background_patch(&frame, rect).expect("synthetic scene patch");
            let covered = (rect.top..rect.bottom)
                .flat_map(|y| (rect.left..rect.right).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    if x < patch.left
                        || y < patch.top
                        || x >= patch.left + patch.width as i32
                        || y >= patch.top + patch.height as i32
                    {
                        false
                    } else {
                        let i = (y - patch.top) as usize * patch.width as usize
                            + (x - patch.left) as usize;
                        patch.mask[i] > 0
                    }
                })
                .count();
            let coverage = covered as f32 / (rect.width() as usize * rect.height() as usize) as f32;
            assert!(
                coverage < 0.88,
                "{name} source block mask coverage {coverage:.3}"
            );
            let mut feather_diffs = Vec::new();
            let mut ghost_max = 0u8;
            for y in 0..patch.height as usize {
                for x in 0..patch.width as usize {
                    let i = y * patch.width as usize + x;
                    let fx = patch.left as usize + x;
                    let fy = patch.top as usize + y;
                    let src = [
                        frame.rgb[(fy * w as usize + fx) * 3],
                        frame.rgb[(fy * w as usize + fx) * 3 + 1],
                        frame.rgb[(fy * w as usize + fx) * 3 + 2],
                    ];
                    if patch.mask[i] > 0 && patch.mask[i] < 255 {
                        for c in 0..3 {
                            feather_diffs.push(src[c].abs_diff(patch.rgb[i * 3 + c]));
                        }
                    }
                    if patch.mask[i] == 255 {
                        for c in 0..3 {
                            let core = ((patch.rgb[i * 3 + c] as u32 * 254 + src[c] as u32 + 127)
                                / 255) as u8;
                            ghost_max = ghost_max.max(core.abs_diff(patch.rgb[i * 3 + c]));
                        }
                    }
                }
            }
            feather_diffs.sort_unstable();
            let p95 = feather_diffs
                .get((feather_diffs.len().saturating_sub(1) * 95) / 100)
                .copied()
                .unwrap_or(0);
            assert!(p95 <= 2, "{name} feather p95 ΔRGB {p95}");
            assert!(ghost_max <= 2, "{name} opaque-core ghost ΔRGB {ghost_max}");
            let mut composite = frame_to_pixmap(&frame);
            for py in 0..patch.height as usize {
                for px in 0..patch.width as usize {
                    let i = py * patch.width as usize + px;
                    let a = (patch.mask[i] as u32 * 254 + 127) / 255;
                    if a == 0 {
                        continue;
                    }
                    let x = (patch.left + px as i32) as usize;
                    let y = (patch.top + py as i32) as usize;
                    let dst = &mut composite.pixels_mut()[y * w as usize + x];
                    *dst = PremultipliedColorU8::from_rgba(
                        ((patch.rgb[i * 3] as u32 * a + dst.red() as u32 * (255 - a) + 127) / 255)
                            as u8,
                        ((patch.rgb[i * 3 + 1] as u32 * a + dst.green() as u32 * (255 - a) + 127)
                            / 255) as u8,
                        ((patch.rgb[i * 3 + 2] as u32 * a + dst.blue() as u32 * (255 - a) + 127)
                            / 255) as u8,
                        255,
                    )
                    .unwrap();
                }
            }
            if scene == 3 {
                for y in 180..190 {
                    for x in 486..514 {
                        let p = composite.pixels()[y * w as usize + x];
                        assert!(
                            p.red() > 110 && p.green() < 60,
                            "torii pillar was erased at {x},{y}: {:?}",
                            [p.red(), p.green(), p.blue()]
                        );
                    }
                }
            }
            let text_style = sample_text_block_style(&frame, rect);
            let item = PreparedDraw {
                bg_patch: Some(std::sync::Arc::new(patch.clone())),
                x: rect.left,
                y: rect.top,
                w: rect.width(),
                h: rect.height(),
                font_size: 28.0,
                text: "The evening light fades across the quiet town.\nSomewhere beyond the rooftops, a familiar voice calls.".into(),
                mask_mode: MaskMode::InkPatch,
                bg_rgba: text_style.map(|s| [s.bg_rgba[0], s.bg_rgba[1], s.bg_rgba[2], 255]),
                bg_gradient: text_style.and_then(|s| s.bg_gradient),
                text_style,
            };
            let mut overlay = Pixmap::new(w, h).unwrap();
            render_item_to_pixmap(
                &mut overlay,
                &mut font_system,
                &mut swash_cache,
                &item,
                &appearance,
            );
            let before = frame_to_pixmap(&frame);
            let mut final_img = before.clone();
            for (dst, src) in final_img.pixels_mut().iter_mut().zip(overlay.pixels()) {
                let sa = src.alpha() as u32;
                if sa == 0 {
                    continue;
                }
                let inv = 255 - sa;
                *dst = PremultipliedColorU8::from_rgba(
                    (src.red() as u32 + (dst.red() as u32 * inv + 127) / 255).min(255) as u8,
                    (src.green() as u32 + (dst.green() as u32 * inv + 127) / 255).min(255) as u8,
                    (src.blue() as u32 + (dst.blue() as u32 * inv + 127) / 255).min(255) as u8,
                    255,
                )
                .unwrap();
            }
            metric_rows.push(format!(
                "{name} | {}x{} | coverage={coverage:.3} | seam-p95={p95} | ghost-max={ghost_max}",
                patch.width, patch.height
            ));
            if let Some(dir) = &out_dir {
                let _ = std::fs::create_dir_all(dir);
                let mut stacked = Pixmap::new(w, h * 2).unwrap();
                stacked.pixels_mut()[..(w * h) as usize].copy_from_slice(before.pixels());
                stacked.pixels_mut()[(w * h) as usize..].copy_from_slice(final_img.pixels());
                let _ = stacked.save_png(std::path::PathBuf::from(dir).join(name));
            }
        }
        let fixture_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("tests")
            .join("fixtures");
        let fixtures = [
            ("dialogue_banner.png", "06_p4g_dialogue_banner.png", vec![(73,125,356,177,"Yosuke Hanamura"),(93,200,845,341,"Tomorrow's Sunday, so let's all meet up at Junes first thing in the morning!")]),
            ("dialogue_variety_show.png", "07_p4g_variety_show.png", vec![(44,62,260,110,"Yosuke Hanamura"),(56,124,875,248,"And it's like some kind of variety show...\nWhat is this, were the earlier ones like this too?")]),
            ("choices_first_selected_sub.png", "08_p4g_choices_first.png", vec![(90,145,520,210,"Check in my room"),(90,225,450,290,"Don't go back yet"),(100,440,1020,520,"> Shall we watch the Midnight Channel?")]),
            ("choices_second_selected.png", "09_p4g_choices_second.png", vec![(110,520,540,595,"Check in my room"),(110,610,470,680,"Don't go back yet"),(120,830,1040,910,"> Shall we watch the Midnight Channel?")]),
        ];
        for (fixture, output, blocks) in fixtures {
            let path = fixture_dir.join(fixture);
            let Ok(before) = Pixmap::load_png(&path) else {
                continue;
            };
            let (w, h) = (before.width(), before.height());
            let mut rgb = Vec::with_capacity((w * h * 3) as usize);
            for px in before.pixels() {
                rgb.extend_from_slice(&[px.red(), px.green(), px.blue()]);
            }
            let frame = waytrans_core::Frame::new(w, h, rgb);
            let mut overlay = Pixmap::new(w, h).unwrap();
            for (left, top, right, bottom, text) in blocks {
                let rect = Rect::from_xywh(left, top, right - left, bottom - top);
                let patch = sample_background_patch(&frame, rect).expect("P4G source patch");
                let mut feather_diffs = Vec::new();
                let mut ghost_max = 0u8;
                for py in 0..patch.height as usize {
                    for px in 0..patch.width as usize {
                        let i = py * patch.width as usize + px;
                        let x = (patch.left + px as i32) as usize;
                        let y = (patch.top + py as i32) as usize;
                        let si = (y * w as usize + x) * 3;
                        if patch.mask[i] > 0 && patch.mask[i] < 255 {
                            for c in 0..3 {
                                feather_diffs
                                    .push(frame.rgb[si + c].abs_diff(patch.rgb[i * 3 + c]));
                            }
                        }
                        if patch.mask[i] == 255 {
                            for c in 0..3 {
                                let composite = ((patch.rgb[i * 3 + c] as u32 * 254
                                    + frame.rgb[si + c] as u32
                                    + 127)
                                    / 255) as u8;
                                ghost_max = ghost_max.max(composite.abs_diff(patch.rgb[i * 3 + c]));
                            }
                        }
                    }
                }
                feather_diffs.sort_unstable();
                let p95 = feather_diffs
                    .get((feather_diffs.len().saturating_sub(1) * 95) / 100)
                    .copied()
                    .unwrap_or(0);
                assert!(p95 <= 2, "{output} feather p95 ΔRGB {p95}");
                assert!(
                    ghost_max <= 2,
                    "{output} opaque-core ghost ΔRGB {ghost_max}"
                );
                let text_style = sample_text_block_style(&frame, rect);
                let covered = (rect.top..rect.bottom)
                    .flat_map(|y| (rect.left..rect.right).map(move |x| (x, y)))
                    .filter(|&(x, y)| {
                        if x < patch.left
                            || y < patch.top
                            || x >= patch.left + patch.width as i32
                            || y >= patch.top + patch.height as i32
                        {
                            return false;
                        }
                        patch.mask[(y - patch.top) as usize * patch.width as usize
                            + (x - patch.left) as usize]
                            > 0
                    })
                    .count();
                let coverage =
                    covered as f32 / (rect.width() as usize * rect.height() as usize) as f32;
                let max_cov = if rect.height() >= 90 { 0.88 } else { 0.96 };
                assert!(
                    coverage < max_cov,
                    "{output} source block mask coverage={coverage:.3}"
                );
                metric_rows.push(format!("{output} | {}x{} | coverage={coverage:.3} | seam-p95={p95} | ghost-max={ghost_max}", patch.width, patch.height));
                let est_font = if text.contains('\n') || text.len() > 42 {
                    ((rect.height() as f32 * 0.25).clamp(20.0, 32.0)).round()
                } else {
                    ((rect.height() as f32 * 0.52).clamp(20.0, 34.0)).round()
                };
                let item = PreparedDraw {
                    bg_patch: Some(std::sync::Arc::new(patch)),
                    x: rect.left,
                    y: rect.top,
                    w: rect.width(),
                    h: rect.height(),
                    font_size: est_font,
                    text: text.into(),
                    mask_mode: MaskMode::InkPatch,
                    bg_rgba: text_style.map(|s| {
                        [
                            s.bg_rgba[0],
                            s.bg_rgba[1],
                            s.bg_rgba[2],
                            255,
                        ]
                    }),
                    bg_gradient: text_style.and_then(|s| s.bg_gradient),
                    text_style,
                };
                render_item_to_pixmap(
                    &mut overlay,
                    &mut font_system,
                    &mut swash_cache,
                    &item,
                    &appearance,
                );
            }
            let mut stacked = Pixmap::new(w, h * 2).unwrap();
            for y in 0..h as usize {
                stacked.pixels_mut()[y * w as usize..(y + 1) * w as usize]
                    .copy_from_slice(&before.pixels()[y * w as usize..(y + 1) * w as usize]);
                for x in 0..w as usize {
                    let src = overlay.pixels()[y * w as usize + x];
                    let dst = before.pixels()[y * w as usize + x];
                    let inv = 255 - src.alpha() as u32;
                    stacked.pixels_mut()[(y + h as usize) * w as usize + x] =
                        PremultipliedColorU8::from_rgba(
                            (src.red() as u32 + (dst.red() as u32 * inv + 127) / 255).min(255)
                                as u8,
                            (src.green() as u32 + (dst.green() as u32 * inv + 127) / 255).min(255)
                                as u8,
                            (src.blue() as u32 + (dst.blue() as u32 * inv + 127) / 255).min(255)
                                as u8,
                            255,
                        )
                        .unwrap();
                }
            }
            if let Some(dir) = &out_dir {
                let _ = std::fs::create_dir_all(dir);
                let _ = stacked.save_png(std::path::PathBuf::from(dir).join(output));
            }
        }
        eprintln!(
            "scene | patch | coverage | render\n{}",
            metric_rows.join("\n")
        );
    }

    fn frame_to_pixmap(frame: &waytrans_core::Frame) -> Pixmap {
        let mut pixmap = Pixmap::new(frame.width, frame.height).unwrap();
        for (dst, rgb) in pixmap
            .pixels_mut()
            .iter_mut()
            .zip(frame.rgb.chunks_exact(3))
        {
            *dst = PremultipliedColorU8::from_rgba(rgb[0], rgb[1], rgb[2], 255).unwrap();
        }
        pixmap
    }

    #[test]
    fn tight_pill_clamps_overshooting_ocr_bottom() {
        let mut item = OverlayItem {
            pos_x: 80,
            pos_y: 70,
            font_size: 22,
            max_width: 100,
            est_height: 68,
            actual_w: 100,
            trans: "Choice label".into(),
            src_left_mon: 80,
            src_w: 100,
            src_top_mon: 70,
            src_bottom_mon: 128,
            bg_patch: None,
            bg_rgba: Some([30, 80, 180, 255]),
            bg_gradient: None,
            mask_mode: MaskMode::InkPatch,
            is_speaker: false,
            text_style: Some(waytrans_core::TextBlockStyle {
                bg_rgba: [30, 80, 180, 255],
                bg_gradient: None,
                fg_rgb: Some([255, 255, 255]),
                outline_rgba: None,
                surface_rect: Some(Rect {
                    left: 60,
                    top: 55,
                    right: 200,
                    bottom: 120,
                }),
                ink_rect: None,
                centered_in_surface: false,
                busy_background: false,
            }),
        };
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();
        let (prepared, _) = prepare_draw_items(
            std::slice::from_mut(&mut item),
            &[],
            (0, 0),
            300,
            200,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 1);
        assert!(prepared[0].y >= 56);
        assert!(prepared[0].y + prepared[0].h <= 119);
    }

    #[test]
    fn dialogue_banner_inplace_layout_stays_tight_covers_source_and_balances_wrap() {
        use std::path::PathBuf;
        use waytrans_core::diff::{
            sample_background_patch, sample_text_block_style,
        };
        use waytrans_core::layout::compute_smart_placement;
        use waytrans_core::types::DialogueBlock;
        use waytrans_core::Frame;

        let fixtures_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("tests")
            .join("fixtures");
        let banner_path = fixtures_dir.join("dialogue_banner.png");
        if !banner_path.exists() {
            eprintln!("Skipping missing local fixture: {}", banner_path.display());
            return;
        }
        let pm = Pixmap::load_png(&banner_path).expect("open dialogue_banner fixture");
        let (w, h) = (pm.width(), pm.height());
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for px in pm.pixels() {
            rgb.push(px.red());
            rgb.push(px.green());
            rgb.push(px.blue());
        }
        let frame = Frame::new(w, h, rgb);
        let dialogue_translation =
            "Tomorrow's Sunday, so let's all meet up at Junes first thing in the morning!";
        let specs = [
            ("花村陽介", 73, 125, 356, 177, 52, "Yosuke Hanamura"),
            (
                "明日は日曜だし、朝イチで、ジュネスに集合な!",
                93,
                200,
                845,
                341,
                71,
                dialogue_translation,
            ),
        ];
        let mut items = Vec::new();
        for (label, left, top, right, bottom, line_height, trans) in specs {
            let block = DialogueBlock {
                lines: Vec::new(),
                left,
                top,
                right,
                bottom,
                combined_text: label.to_string(),
                avg_line_height: line_height,
            };
            let (pos_x, pos_y, font_size, max_w, est_h) =
                compute_smart_placement(&block, trans, w as i32, h as i32, (0, 0));
            let rect = Rect::from_xywh(left, top, right - left, bottom - top);
            let text_style = sample_text_block_style(&frame, rect);
            items.push(OverlayItem {
                pos_x,
                pos_y,
                font_size,
                max_width: max_w,
                est_height: est_h,
                actual_w: max_w,
                trans: trans.to_string(),
                src_left_mon: left,
                src_w: right - left,
                src_top_mon: top,
                src_bottom_mon: bottom,
                mask_mode: MaskMode::InkPatch,
                bg_patch: sample_background_patch(&frame, rect).map(std::sync::Arc::new),
                bg_rgba: text_style.map(|s| s.bg_rgba),
                bg_gradient: text_style.and_then(|s| s.bg_gradient),
                text_style,
                is_speaker: label == "花村陽介",
            });
        }
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();
        let (prepared, masks) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            w as i32,
            h as i32,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 2);
        assert_eq!(masks.len(), 2);
        for (p, item) in prepared.iter().zip(items.iter()) {
            let src_left = item.src_left_mon;
            let src_top = item.src_top_mon;
            let src_right = src_left + item.src_w;
            let src_bottom = item.src_bottom_mon;
            assert!(
                p.x <= src_left
                    && p.y <= src_top
                    && p.x + p.w >= src_right
                    && p.y + p.h >= src_bottom,
                "patch {:?} must cover source rect {:?}",
                (p.x, p.y, p.w, p.h),
                (src_left, src_top, src_right, src_bottom)
            );
            assert!(
                src_left - p.x >= waytrans_core::layout::inplace_bleed_x(src_bottom - src_top)
                    && src_top - p.y
                        >= waytrans_core::layout::inplace_bleed_y(src_bottom - src_top)
                    && p.x + p.w - src_right
                        >= waytrans_core::layout::inplace_bleed_x(src_bottom - src_top)
                    && p.y + p.h - src_bottom
                        >= waytrans_core::layout::inplace_bleed_y(src_bottom - src_top),
                "patch {:?} must keep the configured bleed around source rect",
                (p.x, p.y, p.w, p.h)
            );
            let width_ratio = p.w as f32 / item.src_w.max(1) as f32;
            assert!(
                width_ratio <= 1.15,
                "inplace patch width ratio {width_ratio:.3} exceeds 1.15 for {:?}",
                p.text
            );
        }
        let dialogue = &prepared[1];
        let lines: Vec<&str> = dialogue.text.lines().collect();
        assert!(
            lines.len() >= 2,
            "long dialogue translation must wrap across multiple lines: {:?}",
            dialogue.text
        );
        assert_eq!(
            lines
                .iter()
                .flat_map(|line| line.split_whitespace())
                .collect::<Vec<_>>(),
            dialogue_translation.split_whitespace().collect::<Vec<_>>()
        );
        let font_name = appearance.font_family.as_deref();
        let widths: Vec<f32> = lines
            .iter()
            .map(|line| measure_text(&mut font_system, line, dialogue.font_size, None, font_name).1)
            .collect();
        let min_width = widths.iter().copied().fold(f32::INFINITY, f32::min);
        let max_width = widths.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            max_width <= min_width * 1.25 + 1.0,
            "wrapped lines should be balanced, got widths {widths:?} for {lines:?}"
        );
        let inner_limit = (dialogue.w as f32 - 12.0).max(1.0);
        for (line, line_width) in lines.iter().zip(widths.iter()) {
            assert!(
                *line_width <= inner_limit + 0.5,
                "line {line:?} width {line_width} exceeds inner width {inner_limit}"
            );
        }
        let mut canvas = Pixmap::new(w, h).unwrap();
        let mut swash_cache = SwashCache::new();
        render_item_to_pixmap(
            &mut canvas,
            &mut font_system,
            &mut swash_cache,
            dialogue,
            &appearance,
        );
        let expected_alpha = 255u8;
        let patch = dialogue
            .bg_patch
            .as_ref()
            .expect("sampled background patch");
        let blank = patch
            .mask
            .iter()
            .position(|m| *m == 0)
            .expect("empty patch region");
        let blank_px = patch.left + (blank % patch.width as usize) as i32;
        let blank_py = patch.top + (blank / patch.width as usize) as i32;
        assert_eq!(
            canvas.pixels()[blank_py as usize * w as usize + blank_px as usize].alpha(),
            0
        );
        let ink = patch
            .mask
            .iter()
            .position(|m| *m == 255)
            .expect("covered source ink");
        let ink_px = patch.left + (ink % patch.width as usize) as i32;
        let ink_py = patch.top + (ink / patch.width as usize) as i32;
        assert_eq!(
            canvas.pixels()[ink_py as usize * w as usize + ink_px as usize].alpha(),
            expected_alpha
        );

        let mut composed = pm.clone();
        render_item_to_pixmap(
            &mut canvas,
            &mut font_system,
            &mut swash_cache,
            &prepared[0],
            &appearance,
        );
        for (dst, src) in composed.pixels_mut().iter_mut().zip(canvas.pixels().iter()) {
            let sa = src.alpha() as u32;
            if sa == 0 {
                continue;
            }
            let inv = 255 - sa;
            let r = (src.red() as u32 + (dst.red() as u32 * inv + 127) / 255).min(255) as u8;
            let g = (src.green() as u32 + (dst.green() as u32 * inv + 127) / 255).min(255) as u8;
            let b = (src.blue() as u32 + (dst.blue() as u32 * inv + 127) / 255).min(255) as u8;
            if let Some(c) = PremultipliedColorU8::from_rgba(r, g, b, 255) {
                *dst = c;
            }
        }
        if let Ok(out_dir) = std::env::var("WAYTRANS_RENDER_OUT_DIR") {
            let _ = std::fs::create_dir_all(&out_dir);
            let _ = composed.save_png(PathBuf::from(out_dir).join("dialogue_banner.png"));
        }

        let _ = composed;
    }

    #[test]
    fn selects_contrasting_text_for_sampled_backgrounds() {
        assert_eq!(inplace_palette(None), ([14, 15, 22, 255], [245, 247, 255]));
        assert_eq!(
            inplace_palette(Some([240, 235, 220, 240])),
            ([240, 235, 220, 255], [18, 20, 28])
        );
        assert_eq!(
            inplace_palette(Some([20, 24, 34, 240])),
            ([20, 24, 34, 255], [245, 247, 255])
        );
    }

    #[test]
    fn inplace_replacement_completely_covers_multiline_source_without_exposing_strokes() {
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();
        let mut items = vec![
            OverlayItem {
                pos_x: 72,
                pos_y: 158,
                font_size: 20,
                max_width: 300,
                est_height: 44,
                actual_w: 300,
                trans: "Yosuke Hanamura".to_string(),
                src_left_mon: 72,
                src_w: 280,
                src_top_mon: 158,
                src_bottom_mon: 202,
                bg_patch: None,
                bg_rgba: Some([255, 140, 0, 255]),
                bg_gradient: None,
                text_style: None,
                mask_mode: MaskMode::InkPatch,
                is_speaker: true,
            },
            // Two-line Japanese dialogue block (height = 110px) with shorter 1-line English translation
            OverlayItem {
                pos_x: 88,
                pos_y: 244,
                font_size: 22,
                max_width: 940,
                est_height: 110,
                actual_w: 940,
                trans: "That's Amagi! That was totally her—she even gave her name!".to_string(),
                src_left_mon: 88,
                src_w: 940,
                src_top_mon: 244,
                src_bottom_mon: 354,
                bg_patch: None,
                bg_rgba: Some([110, 96, 65, 255]),
                bg_gradient: None,
                text_style: None,
                mask_mode: MaskMode::InkPatch,
                is_speaker: false,
            },
        ];

        let (prepared, _masks) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );

        assert_eq!(prepared.len(), 2);
        // Speaker replacement fully covers original speaker box with outward bleed padding
        assert!(prepared[0].x <= 72 - 2);
        assert!(prepared[0].y <= 158 - 2);
        assert!(prepared[0].x + prepared[0].w >= 72 + 280 + 2);
        assert!(prepared[0].y + prepared[0].h >= 202 + 2);
        // Dialogue replacement fully covers BOTH Japanese lines (244..354) with outward bleed padding
        assert!(prepared[1].x <= 88 - 4);
        assert!(prepared[1].y <= 244 - 4);
        assert!(prepared[1].x + prepared[1].w >= 88 + 940 + 4);
        assert!(prepared[1].y + prepared[1].h >= 354 + 4);
        // Speaker and dialogue patches must never overlap each other
        assert!(prepared[0].y + prepared[0].h <= prepared[1].y);
    }

    #[test]
    fn renders_custom_appearance_and_stays_under_15ms_per_update() {
        let appearance = OverlayAppearance {
            font_family: None,
            font_scale: 1.2,
            outline_color: [16, 24, 48, 255],
            contrast: ContrastMode::High,
        };
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let items = vec![
            PreparedDraw {
                x: 120,
                y: 820,
                w: 760,
                h: 64,
                font_size: appearance.scaled_font_px(20),
                text: "We should head back before sunset.".to_string(),
                mask_mode: MaskMode::InkPatch,
                bg_patch: None,
                bg_rgba: Some([118, 120, 124, 240]),
                bg_gradient: None,
                text_style: None,
            },
            PreparedDraw {
                x: 120,
                y: 740,
                w: 520,
                h: 48,
                font_size: appearance.scaled_font_px(18),
                text: "Let's check the courtyard first.".to_string(),
                mask_mode: MaskMode::OpaqueFill,
                bg_patch: None,
                bg_rgba: None,
                bg_gradient: None,
                text_style: None,
            },
        ];

        // Warm up font cache on first call, then measure steady-state rasterization.
        let mut warmup = Pixmap::new(1920, 1080).unwrap();
        for item in &items {
            render_item_to_pixmap(
                &mut warmup,
                &mut font_system,
                &mut swash_cache,
                item,
                &appearance,
            );
        }

        let mut pixmap = Pixmap::new(1920, 1080).unwrap();
        // Best of 5 passes. A single sample on a shared CI runner measures
        // scheduling noise, not steady-state rasterization cost.
        let mut elapsed_ms = f64::INFINITY;
        for _ in 0..5 {
            let start = Instant::now();
            for item in &items {
                render_item_to_pixmap(
                    &mut pixmap,
                    &mut font_system,
                    &mut swash_cache,
                    item,
                    &appearance,
                );
            }
            elapsed_ms = elapsed_ms.min(start.elapsed().as_secs_f64() * 1000.0);
        }
        assert!(
            pixmap.data().iter().any(|&b| b != 0),
            "rasterization should draw visible subtitle pixels"
        );
        let budget_ms = if cfg!(debug_assertions) { 50.0 } else { 15.0 };
        assert!(
            elapsed_ms < budget_ms,
            "overlay rasterization took {elapsed_ms:.2} ms best-of-5 (budget < {budget_ms:.0} ms)"
        );
    }

    #[test]
    fn high_contrast_mode_snaps_midtone_bg_instead_of_drawing_gradient_with_opaque_alpha() {
        let appearance = OverlayAppearance {
            contrast: ContrastMode::High,
            ..Default::default()
        };
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let expected_alpha = 255u8;
        let item = PreparedDraw {
            x: 20,
            y: 20,
            w: 220,
            h: 60,
            font_size: 18.0,
            text: "Test".to_string(),
            mask_mode: MaskMode::InkPatch,
            bg_patch: None,
            bg_rgba: Some([120, 120, 120, expected_alpha]),
            bg_gradient: Some(BackgroundGradient {
                top_left: [110, 110, 110],
                top_right: [130, 130, 130],
                bottom_left: [110, 110, 110],
                bottom_right: [130, 130, 130],
            }),
            text_style: None,
        };
        let mut pixmap = Pixmap::new(300, 120).unwrap();
        render_item_to_pixmap(
            &mut pixmap,
            &mut font_system,
            &mut swash_cache,
            &item,
            &appearance,
        );
        let px = pixmap.pixels()[(26 * 300 + 28) as usize];
        assert_eq!(px.alpha(), expected_alpha);
        assert!(
            px.red() < 30 || px.red() > 220,
            "high contrast snap must override midtone gradient, got rgb=({},{},{})",
            px.red(),
            px.green(),
            px.blue()
        );
    }

    #[test]
    fn multi_vn_choices_and_extra_jp_masking_across_game_styles() {
        use waytrans_core::diff::{sample_background_patch, sample_text_block_style};
        use waytrans_core::layout::compute_smart_placement;
        use waytrans_core::types::DialogueBlock;
        use waytrans_core::Frame;

        struct VnChoiceScenario {
            name: &'static str,
            w: u32,
            h: u32,
            ocr_rect: Rect,
            clipped_left_x: Option<usize>,
            extra_right_x: Option<usize>,
            translation: &'static str,
            expect_single_line: bool,
            make_bg: fn(usize, usize) -> [u8; 3],
            ink_rgb: [u8; 3],
            outline_rgb: Option<[u8; 3]>,
        }

        let scenarios = [
            VnChoiceScenario {
                name: "persona4_selected_white_pill_choice",
                w: 960,
                h: 220,
                ocr_rect: Rect::from_xywh(120, 74, 155, 34),
                clipped_left_x: Some(113),
                extra_right_x: Some(292),
                translation: "Let's check it out in the room.",
                expect_single_line: true,
                make_bg: |x, y| {
                    if (70..780).contains(&x) && (58..126).contains(&y) {
                        [242, 238, 226]
                    } else {
                        [24, 22, 18]
                    }
                },
                ink_rgb: [28, 24, 20],
                outline_rgb: None,
            },
            VnChoiceScenario {
                name: "persona4_unselected_dark_choice",
                w: 960,
                h: 220,
                ocr_rect: Rect::from_xywh(120, 74, 140, 34),
                clipped_left_x: Some(114),
                extra_right_x: Some(278),
                translation: "Not going back yet.",
                expect_single_line: true,
                make_bg: |x, y| {
                    if (70..780).contains(&x) && (58..126).contains(&y) {
                        [28, 30, 34]
                    } else {
                        [14, 16, 20]
                    }
                },
                ink_rgb: [240, 238, 234],
                outline_rgb: None,
            },
            VnChoiceScenario {
                name: "translucent_glass_vn_choice",
                w: 960,
                h: 220,
                ocr_rect: Rect::from_xywh(140, 74, 160, 32),
                clipped_left_x: None,
                extra_right_x: Some(316),
                translation: "Follow her to the rooftop.",
                expect_single_line: true,
                make_bg: |x, y| {
                    let r = 24 + (x * 22 / 960) as u8;
                    let g = 34 + (y * 18 / 220) as u8;
                    let b = 56 + (x * 28 / 960) as u8;
                    [r, g, b]
                },
                ink_rgb: [246, 248, 252],
                outline_rgb: None,
            },
            VnChoiceScenario {
                name: "pastel_gradient_moege_choice",
                w: 960,
                h: 220,
                ocr_rect: Rect::from_xywh(140, 74, 150, 32),
                clipped_left_x: Some(134),
                extra_right_x: Some(306),
                translation: "Walk home together after class.",
                expect_single_line: true,
                make_bg: |x, y| {
                    if (80..760).contains(&x) && (54..128).contains(&y) {
                        let t = (x - 80) as f32 / 680.0;
                        [
                            (252.0 - 10.0 * t) as u8,
                            (232.0 + 8.0 * t) as u8,
                            (240.0 - 12.0 * t) as u8,
                        ]
                    } else {
                        [180, 140, 160]
                    }
                },
                ink_rgb: [64, 38, 52],
                outline_rgb: None,
            },
            VnChoiceScenario {
                name: "parchment_jrpg_dialogue_choice",
                w: 960,
                h: 220,
                ocr_rect: Rect::from_xywh(130, 74, 155, 34),
                clipped_left_x: None,
                extra_right_x: Some(301),
                translation: "Ask the guild receptionist.",
                expect_single_line: true,
                make_bg: |x, y| {
                    let grain = (((x * 7 + y * 13) % 7) as i16 - 3) as i16;
                    [
                        (232 + grain).clamp(0, 255) as u8,
                        (218 + grain).clamp(0, 255) as u8,
                        (188 + grain).clamp(0, 255) as u8,
                    ]
                },
                ink_rgb: [44, 30, 18],
                outline_rgb: None,
            },
            VnChoiceScenario {
                name: "scifi_cyber_ui_choice",
                w: 960,
                h: 220,
                ocr_rect: Rect::from_xywh(130, 74, 155, 32),
                clipped_left_x: Some(124),
                extra_right_x: Some(301),
                translation: "Override the terminal lock.",
                expect_single_line: true,
                make_bg: |_x, y| {
                    let scan = if y % 4 == 0 { 6 } else { 0 };
                    [18 + scan, 28 + scan, 42 + scan]
                },
                ink_rgb: [224, 246, 255],
                outline_rgb: None,
            },
            VnChoiceScenario {
                name: "nvl_busy_cg_outlined_text",
                w: 960,
                h: 220,
                ocr_rect: Rect::from_xywh(140, 74, 220, 34),
                clipped_left_x: None,
                extra_right_x: None,
                translation: "The cicadas stopped crying.",
                expect_single_line: true,
                make_bg: |x, y| {
                    let sky_r = (40 + (x * 80 / 960)) as u8;
                    let sky_g = (60 + (y * 90 / 220)) as u8;
                    let sky_b = (110 + ((x + y) * 50 / 1180)) as u8;
                    if (440..470).contains(&x) {
                        [165, 42, 34] // shrine pillar
                    } else {
                        [sky_r, sky_g, sky_b]
                    }
                },
                ink_rgb: [252, 252, 252],
                outline_rgb: Some([12, 12, 16]),
            },
        ];

        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();

        for sc in &scenarios {
            let mut rgb = Vec::with_capacity((sc.w * sc.h * 3) as usize);
            for y in 0..sc.h as usize {
                for x in 0..sc.w as usize {
                    rgb.extend_from_slice(&(sc.make_bg)(x, y));
                }
            }
            let mut frame = Frame::new(sc.w, sc.h, rgb);
            let draw_stroke = |f: &mut Frame, sx: usize| {
                let y0 = (sc.ocr_rect.top + 4) as usize;
                let y1 = (sc.ocr_rect.bottom - 4) as usize;
                if let Some(out_rgb) = sc.outline_rgb {
                    for y in y0.saturating_sub(1)..=(y1 + 1) {
                        for x in sx.saturating_sub(1)..=(sx + 4) {
                            let i = (y * sc.w as usize + x) * 3;
                            f.rgb[i..i + 3].copy_from_slice(&out_rgb);
                        }
                    }
                }
                for y in y0..y1 {
                    for x in sx..(sx + 3) {
                        let i = (y * sc.w as usize + x) * 3;
                        f.rgb[i..i + 3].copy_from_slice(&sc.ink_rgb);
                    }
                }
            };

            if let Some(lx) = sc.clipped_left_x {
                draw_stroke(&mut frame, lx);
            }
            for sx in
                ((sc.ocr_rect.left + 8) as usize..(sc.ocr_rect.right - 6) as usize).step_by(14)
            {
                draw_stroke(&mut frame, sx);
            }
            if let Some(rx) = sc.extra_right_x {
                for sx in ((sc.ocr_rect.right + 6) as usize..=rx).step_by(10) {
                    draw_stroke(&mut frame, sx);
                }
            }

            let patch = sample_background_patch(&frame, sc.ocr_rect)
                .unwrap_or_else(|| panic!("{}: expected bg_patch", sc.name));
            let text_style = sample_text_block_style(&frame, sc.ocr_rect);

            // Verify clipped leading stroke & extra trailing JP are masked cleanly
            let mid_y = ((sc.ocr_rect.top + sc.ocr_rect.bottom) / 2) as usize;
            if let Some(lx) = sc.clipped_left_x {
                let px = (lx + 1) as i32 - patch.left;
                let py = mid_y as i32 - patch.top;
                assert!(
                    px >= 0 && px < patch.width as i32 && py >= 0 && py < patch.height as i32,
                    "{}: clipped leading stroke outside patch bounds",
                    sc.name
                );
                let mask = patch.mask[py as usize * patch.width as usize + px as usize];
                assert!(
                    mask >= 200,
                    "{}: clipped leading stroke at x={} must be masked (got mask={})",
                    sc.name,
                    lx,
                    mask
                );
            }
            if let Some(rx) = sc.extra_right_x {
                let px = (rx + 1) as i32 - patch.left;
                let py = mid_y as i32 - patch.top;
                assert!(
                    px >= 0 && px < patch.width as i32 && py >= 0 && py < patch.height as i32,
                    "{}: extra trailing JP at x={} outside patch bounds",
                    sc.name,
                    rx
                );
                let mask = patch.mask[py as usize * patch.width as usize + px as usize];
                assert!(
                    mask >= 200,
                    "{}: extra trailing JP at x={} must be masked (got mask={})",
                    sc.name,
                    rx,
                    mask
                );
            }

            // Verify placement & rendering expands short choices to a clean single line
            let block = DialogueBlock {
                left: sc.ocr_rect.left,
                top: sc.ocr_rect.top,
                right: sc.ocr_rect.right,
                bottom: sc.ocr_rect.bottom,
                combined_text: "部屋で見てみる".to_string(),
                lines: Vec::new(),
                avg_line_height: sc.ocr_rect.height(),
            };
            let (pos_x, pos_y, font_size, max_width, est_height) =
                compute_smart_placement(&block, sc.translation, sc.w as i32, sc.h as i32, (0, 0));
            let mut item = OverlayItem {
                bg_patch: Some(std::sync::Arc::new(patch)),
                pos_x,
                pos_y,
                font_size,
                max_width,
                est_height,
                actual_w: max_width,
                trans: sc.translation.to_string(),
                src_left_mon: sc.ocr_rect.left,
                src_w: sc.ocr_rect.width(),
                src_top_mon: sc.ocr_rect.top,
                src_bottom_mon: sc.ocr_rect.bottom,
                bg_rgba: text_style.map(|s| s.bg_rgba),
                bg_gradient: text_style.and_then(|s| s.bg_gradient),
                text_style,
                mask_mode: MaskMode::InkPatch,
                is_speaker: false,
            };
            let (prepared, _) = prepare_draw_items(
                std::slice::from_mut(&mut item),
                &[],
                (0, 0),
                sc.w as i32,
                sc.h as i32,
                &mut font_system,
                &appearance,
            );
            assert_eq!(prepared.len(), 1, "{}: expected 1 prepared item", sc.name);
            if sc.expect_single_line {
                assert!(
                    prepared[0].h <= (sc.ocr_rect.height() as f32 * 1.9).ceil() as i32,
                    "{}: choice should stay single-line instead of tall narrow 2-line wrap (h={}, src_h={})",
                    sc.name,
                    prepared[0].h,
                    sc.ocr_rect.height()
                );
            }
            let mut pixmap = Pixmap::new(sc.w, sc.h).unwrap();
            render_item_to_pixmap(
                &mut pixmap,
                &mut font_system,
                &mut swash_cache,
                &prepared[0],
                &appearance,
            );
        }
    }

    #[test]
    fn tight_choice_pill_keeps_short_translation_on_single_line_without_bleed() {
        use waytrans_core::layout::compute_smart_placement;
        use waytrans_core::types::DialogueBlock;

        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();

        let ocr_rect = Rect::from_xywh(80, 160, 210, 32);
        let surface_rect = Rect::from_xywh(72, 156, 260, 40);
        let text_style = Some(TextBlockStyle {
            bg_rgba: [232, 232, 232, 255],
            bg_gradient: None,
            fg_rgb: Some([28, 28, 32]),
            outline_rgba: None,
            surface_rect: Some(surface_rect),
            ink_rect: None,
            centered_in_surface: false,
            busy_background: false,
        });

        let block = DialogueBlock {
            left: ocr_rect.left,
            top: ocr_rect.top,
            right: ocr_rect.right,
            bottom: ocr_rect.bottom,
            combined_text: "まだ戻らない".to_string(),
            lines: Vec::new(),
            avg_line_height: ocr_rect.height(),
        };
        let translation = "He hasn't come back yet";
        let (pos_x, pos_y, font_size, max_width, est_height) =
            compute_smart_placement(&block, translation, 640, 320, (0, 0));
        let mut item = OverlayItem {
            bg_patch: None,
            pos_x,
            pos_y,
            font_size,
            max_width,
            est_height,
            actual_w: max_width,
            trans: translation.to_string(),
            src_left_mon: ocr_rect.left,
            src_w: ocr_rect.width(),
            src_top_mon: ocr_rect.top,
            src_bottom_mon: ocr_rect.bottom,
            bg_rgba: Some([232, 232, 232, 255]),
            bg_gradient: None,
            text_style,
            mask_mode: MaskMode::InkPatch,
            is_speaker: false,
        };

        let (prepared, _) = prepare_draw_items(
            std::slice::from_mut(&mut item),
            &[],
            (0, 0),
            640,
            320,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 1);
        assert!(
            prepared[0].h <= (ocr_rect.height() as f32 * 1.6).ceil() as i32,
            "short choice translation must stay on a single line without wrapping; got h={} for src_h={}",
            prepared[0].h,
            ocr_rect.height()
        );

        let mut pixmap = Pixmap::new(640, 320).unwrap();
        render_item_to_pixmap(
            &mut pixmap,
            &mut font_system,
            &mut swash_cache,
            &prepared[0],
            &appearance,
        );
        let data = pixmap.data();
        // Verify zero gray backdrop bleed above or below surface_rect.
        for x in 72usize..332usize {
            let above_a = data[(152 * 640 + x) * 4 + 3];
            let below_a = data[(200 * 640 + x) * 4 + 3];
            assert_eq!(
                above_a, 0,
                "fallback inplace backdrop must not bleed above surface_rect at x={x}"
            );
            assert_eq!(
                below_a, 0,
                "fallback inplace backdrop must not bleed below surface_rect at x={x}"
            );
        }
    }

    #[test]
    fn mask_mode_variants_render_opaque_inkpatch_and_ignore_correctly() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();

        let mut items = vec![
            OverlayItem {
                pos_x: 40,
                pos_y: 20,
                font_size: 20,
                max_width: 240,
                est_height: 44,
                actual_w: 240,
                trans: "Yes, let's go".to_string(),
                src_left_mon: 40,
                src_w: 240,
                src_top_mon: 20,
                src_bottom_mon: 64,
                bg_patch: None,
                bg_rgba: Some([18, 24, 48, 255]),
                bg_gradient: None,
                text_style: None,
                mask_mode: MaskMode::OpaqueFill,
                is_speaker: false,
            },
            OverlayItem {
                pos_x: 40,
                pos_y: 100,
                font_size: 20,
                max_width: 300,
                est_height: 44,
                actual_w: 300,
                trans: "The train arrives soon.".to_string(),
                src_left_mon: 40,
                src_w: 300,
                src_top_mon: 100,
                src_bottom_mon: 144,
                bg_patch: None,
                bg_rgba: Some([28, 28, 32, 240]),
                bg_gradient: None,
                text_style: None,
                mask_mode: MaskMode::InkPatch,
                is_speaker: false,
            },
            OverlayItem {
                pos_x: 40,
                pos_y: 180,
                font_size: 18,
                max_width: 120,
                est_height: 36,
                actual_w: 120,
                trans: "AUTO".to_string(),
                src_left_mon: 40,
                src_w: 120,
                src_top_mon: 180,
                src_bottom_mon: 216,
                bg_patch: None,
                bg_rgba: Some([255, 0, 0, 255]),
                bg_gradient: None,
                text_style: None,
                mask_mode: MaskMode::Ignore,
                is_speaker: false,
            },
        ];

        let (prepared, masks) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            400,
            260,
            &mut font_system,
            &appearance,
        );
        assert_eq!(
            prepared.len(),
            2,
            "Ignore item must be omitted from prepared draws"
        );
        assert_eq!(masks.len(), 2, "Ignore item must be omitted from masks");
        assert_eq!(prepared[0].mask_mode, MaskMode::OpaqueFill);
        assert_eq!(prepared[1].mask_mode, MaskMode::InkPatch);

        let mut pixmap = Pixmap::new(400, 260).unwrap();
        for item in &prepared {
            render_item_to_pixmap(
                &mut pixmap,
                &mut font_system,
                &mut swash_cache,
                item,
                &appearance,
            );
        }
        let data = pixmap.data();
        // OpaqueFill region (around y=42, x=50) must be opaque
        let opaque_px_a = data[(42 * 400 + 50) * 4 + 3];
        assert_eq!(opaque_px_a, 255);
        // Ignore region (around y=198, x=60) must remain completely transparent
        let ignored_px_a = data[(198 * 400 + 60) * 4 + 3];
        assert_eq!(ignored_px_a, 0);
    }

    #[test]
    fn speaker_nameplate_on_dialogue_banner_renders_with_ink_patch_and_stays_bounded() {
        use std::path::PathBuf;
        use waytrans_core::diff::{
            sample_background_patch, sample_text_block_style,
        };
        use waytrans_core::layout::compute_smart_placement;
        use waytrans_core::{DialogueBlock, Frame};

        let fixtures_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("tests")
            .join("fixtures");
        let banner_path = fixtures_dir.join("dialogue_banner.png");
        assert!(
            banner_path.exists(),
            "dialogue_banner.png fixture must exist at {}",
            banner_path.display()
        );
        let pm = Pixmap::load_png(&banner_path).expect("open dialogue_banner fixture");
        let (w, h) = (pm.width(), pm.height());
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for px in pm.pixels() {
            rgb.push(px.red());
            rgb.push(px.green());
            rgb.push(px.blue());
        }
        let frame = Frame::new(w, h, rgb);

        let speaker_rect = Rect::from_xywh(73, 125, 356 - 73, 177 - 125);
        let speaker_block = DialogueBlock {
            lines: Vec::new(),
            left: speaker_rect.left,
            top: speaker_rect.top,
            right: speaker_rect.right,
            bottom: speaker_rect.bottom,
            combined_text: "花村陽介".to_string(),
            avg_line_height: 52,
        };
        let (pos_x, pos_y, font_size, max_w, est_h) = compute_smart_placement(
            &speaker_block,
            "Yosuke Hanamura",
            w as i32,
            h as i32,
            (0, 0),
        );
        let speaker_style = sample_text_block_style(&frame, speaker_rect);
        let mut items = vec![
            OverlayItem {
                pos_x,
                pos_y,
                font_size,
                max_width: max_w,
                est_height: est_h,
                actual_w: max_w,
                trans: "Yosuke Hanamura".to_string(),
                src_left_mon: speaker_rect.left,
                src_w: speaker_rect.width(),
                src_top_mon: speaker_rect.top,
                src_bottom_mon: speaker_rect.bottom,
                mask_mode: MaskMode::from_role("speaker"),
                bg_patch: sample_background_patch(&frame, speaker_rect).map(std::sync::Arc::new),
                bg_rgba: speaker_style.map(|s| s.bg_rgba),
                bg_gradient: speaker_style.and_then(|s| s.bg_gradient),
                text_style: speaker_style,
                is_speaker: true,
            },
            OverlayItem {
                pos_x: 10,
                pos_y: 10,
                font_size: 16,
                max_width: 120,
                est_height: 24,
                actual_w: 120,
                trans: "HUD 12:00".to_string(),
                src_left_mon: 10,
                src_w: 120,
                src_top_mon: 10,
                src_bottom_mon: 34,
                mask_mode: MaskMode::from_role("hud"),
                bg_patch: None,
                bg_rgba: Some([0, 0, 0, 255]),
                bg_gradient: None,
                text_style: None,
                is_speaker: false,
            },
        ];

        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();
        let (prepared, masks) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            w as i32,
            h as i32,
            &mut font_system,
            &appearance,
        );

        assert_eq!(
            prepared.len(),
            1,
            "speaker nameplate must render while hud remains ignored"
        );
        assert_eq!(masks.len(), 1);
        assert_eq!(prepared[0].mask_mode, MaskMode::InkPatch);
        assert_eq!(prepared[0].text, "Yosuke Hanamura");

        if let Some(surf) = speaker_style.and_then(|s| s.surface_rect) {
            let p = &prepared[0];
            assert!(
                p.x >= surf.left
                    && p.x + p.w <= surf.right
                    && p.y >= surf.top
                    && p.y + p.h <= surf.bottom,
                "speaker cover ({},{},{},{}) must stay bounded by sampled nameplate surface {:?}",
                p.x,
                p.y,
                p.x + p.w,
                p.y + p.h,
                surf
            );
        }

        let mut pixmap = Pixmap::new(w, h).unwrap();
        render_item_to_pixmap(
            &mut pixmap,
            &mut font_system,
            &mut swash_cache,
            &prepared[0],
            &appearance,
        );
        let covered_px = (speaker_rect.top..speaker_rect.bottom)
            .flat_map(|y| (speaker_rect.left..speaker_rect.right).map(move |x| (x, y)))
            .filter(|&(x, y)| pixmap.data()[((y as u32 * w + x as u32) * 4 + 3) as usize] > 200)
            .count();
        assert!(
            covered_px > 500,
            "speaker banner must have opaque rendered pixels, got {}",
            covered_px
        );
    }

    /// Scans a rendered pixmap and returns the count of text-ink pixels outside `cover`
    /// (allowing 1px anti-aliased edge bleed with alpha <= 32).
    fn count_ink_outside_cover_rect(pixmap: &Pixmap, cover: Rect) -> usize {
        let w = pixmap.width() as i32;
        let h = pixmap.height() as i32;
        let data = pixmap.data();
        let mut outside = 0usize;
        for y in 0..h {
            for x in 0..w {
                let inside =
                    x >= cover.left && x < cover.right && y >= cover.top && y < cover.bottom;
                if inside {
                    continue;
                }
                let a = data[((y * w + x) * 4 + 3) as usize];
                let on_aa_edge = x >= cover.left - 1
                    && x <= cover.right
                    && y >= cover.top - 1
                    && y <= cover.bottom;
                if a > 32 || (!on_aa_edge && a > 0) {
                    outside += 1;
                }
            }
        }
        outside
    }

    #[test]
    fn rendered_text_ink_stays_inside_cover_rects_on_tight_pills_and_fixtures() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();

        // Case 1: Tight choice pill where English translation is much longer than the pill width.
        let pill_surf = Rect::from_xywh(120, 140, 220, 36);
        let pill_src = Rect::from_xywh(140, 148, 160, 22);
        let mut items = vec![OverlayItem {
            pos_x: pill_src.left,
            pos_y: pill_src.top,
            font_size: 20,
            max_width: pill_src.width(),
            est_height: pill_src.height(),
            actual_w: pill_src.width(),
            trans: "Check the bulletin board near the south entrance right now".into(),
            src_top_mon: pill_src.top,
            src_bottom_mon: pill_src.bottom,
            src_left_mon: pill_src.left,
            src_w: pill_src.width(),
            mask_mode: MaskMode::OpaqueFill,
            bg_patch: None,
            bg_rgba: Some([28, 30, 36, 255]),
            bg_gradient: None,
            is_speaker: false,
            text_style: Some(waytrans_core::TextBlockStyle {
                fg_rgb: Some([248, 248, 250]),
                outline_rgba: Some([0, 0, 0, 220]),
                bg_rgba: [28, 30, 36, 255],
                bg_gradient: None,
                busy_background: false,
                surface_rect: Some(pill_surf),
                ink_rect: Some(pill_src),
                centered_in_surface: true,
            }),
        }];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 1);
        let p = &prepared[0];
        let mut pixmap = Pixmap::new(1280, 720).unwrap();
        render_item_to_pixmap(
            &mut pixmap,
            &mut font_system,
            &mut swash_cache,
            p,
            &appearance,
        );
        let cover = Rect::from_xywh(p.x, p.y, p.w, p.h);
        let leaked = count_ink_outside_cover_rect(&pixmap, cover);
        assert_eq!(
            leaked, 0,
            "tight pill text ink leaked {} pixels outside cover rect {:?}",
            leaked, cover
        );
    }

    #[test]
    fn speaker_anchors_to_sampled_nameplate_surface_and_never_to_dialogue_body() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();

        let nameplate_surf = Rect::from_xywh(160, 428, 140, 62);
        let speaker_src = Rect::from_xywh(180, 464, 60, 18);
        let dialogue_surf = Rect::from_xywh(120, 492, 1000, 140);
        let dialogue_src = Rect::from_xywh(140, 526, 920, 86);

        let mut items = vec![
            OverlayItem {
                pos_x: speaker_src.left,
                pos_y: speaker_src.top,
                font_size: 20,
                max_width: speaker_src.width(),
                est_height: speaker_src.height(),
                actual_w: speaker_src.width(),
                trans: "Yosuke Hanamura (Junes Dept)".into(),
                src_top_mon: speaker_src.top,
                src_bottom_mon: speaker_src.bottom,
                src_left_mon: speaker_src.left,
                src_w: speaker_src.width(),
                mask_mode: MaskMode::from_role("speaker"),
                bg_patch: None,
                bg_rgba: Some([34, 42, 58, 255]),
                bg_gradient: None,
                is_speaker: true,
                text_style: Some(waytrans_core::TextBlockStyle {
                    fg_rgb: Some([250, 250, 252]),
                    outline_rgba: Some([0, 0, 0, 200]),
                    bg_rgba: [34, 42, 58, 255],
                    bg_gradient: None,
                    busy_background: false,
                    surface_rect: Some(nameplate_surf),
                    ink_rect: Some(speaker_src),
                    centered_in_surface: false,
                }),
            },
            OverlayItem {
                pos_x: dialogue_src.left,
                pos_y: dialogue_src.top,
                font_size: 22,
                max_width: dialogue_src.width(),
                est_height: dialogue_src.height(),
                actual_w: dialogue_src.width(),
                trans: "Wait a second, what is going on here?".into(),
                src_top_mon: dialogue_src.top,
                src_bottom_mon: dialogue_src.bottom,
                src_left_mon: dialogue_src.left,
                src_w: dialogue_src.width(),
                mask_mode: MaskMode::from_role("dialogue"),
                bg_patch: None,
                bg_rgba: Some([20, 24, 34, 255]),
                bg_gradient: None,
                is_speaker: false,
                text_style: Some(waytrans_core::TextBlockStyle {
                    fg_rgb: Some([248, 248, 250]),
                    outline_rgba: Some([0, 0, 0, 200]),
                    bg_rgba: [20, 24, 34, 255],
                    bg_gradient: None,
                    busy_background: false,
                    surface_rect: Some(dialogue_surf),
                    ink_rect: Some(dialogue_src),
                    centered_in_surface: false,
                }),
            },
        ];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 2);
        let sp = &prepared[0];
        let sp_rect = Rect::from_xywh(sp.x, sp.y, sp.w, sp.h);
        assert!(
            sp_rect.left >= nameplate_surf.left
                && sp_rect.right <= nameplate_surf.right
                && sp_rect.top >= nameplate_surf.top
                && sp_rect.bottom <= nameplate_surf.bottom,
            "speaker rect {:?} must stay anchored inside sampled nameplate surface {:?}",
            sp_rect,
            nameplate_surf
        );
        let overlaps_dialogue = sp_rect.left < dialogue_surf.right
            && sp_rect.right > dialogue_surf.left
            && sp_rect.top < dialogue_surf.bottom
            && sp_rect.bottom > dialogue_surf.top;
        assert!(
            !overlaps_dialogue,
            "speaker rect {:?} must never anchor onto or overlap dialogue body rect {:?}",
            sp_rect, dialogue_surf
        );

        let mut pixmap = Pixmap::new(1280, 720).unwrap();
        render_item_to_pixmap(
            &mut pixmap,
            &mut font_system,
            &mut swash_cache,
            sp,
            &appearance,
        );
        assert_eq!(count_ink_outside_cover_rect(&pixmap, sp_rect), 0);
    }

    #[test]
    fn inplace_stacked_p4g_dialogue_never_self_collides_or_crushes_line_one() {
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();
        let line1_src = Rect::from_xywh(340, 820, 920, 38);
        let line2_src = Rect::from_xywh(340, 864, 880, 38);
        let source_obstacles = vec![line1_src, line2_src];

        let mut items = vec![
            OverlayItem {
                bg_patch: None,
                pos_x: line1_src.left,
                pos_y: line1_src.top,
                font_size: 24,
                max_width: line1_src.width(),
                est_height: line1_src.height(),
                actual_w: line1_src.width(),
                trans: "So you're saying there really is another world inside the TV...".to_string(),
                src_left_mon: line1_src.left,
                src_w: line1_src.width(),
                src_top_mon: line1_src.top,
                src_bottom_mon: line1_src.bottom,
                mask_mode: MaskMode::InkPatch,
                bg_rgba: Some([34, 24, 16, 255]),
                bg_gradient: None,
                text_style: None,
                is_speaker: false,
            },
            OverlayItem {
                bg_patch: None,
                pos_x: line2_src.left,
                pos_y: line2_src.top,
                font_size: 24,
                max_width: line2_src.width(),
                est_height: line2_src.height(),
                actual_w: line2_src.width(),
                trans: "Let's head back to Junes and check it out after school.".to_string(),
                src_left_mon: line2_src.left,
                src_w: line2_src.width(),
                src_top_mon: line2_src.top,
                src_bottom_mon: line2_src.bottom,
                mask_mode: MaskMode::InkPatch,
                bg_rgba: Some([34, 24, 16, 255]),
                bg_gradient: None,
                text_style: None,
                is_speaker: false,
            },
        ];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &source_obstacles,
            (0, 0),
            1920,
            1080,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 2);

        let p1 = &prepared[0];
        let p2 = &prepared[1];
        assert!(
            p1.y <= line1_src.top && p1.y + p1.h >= line1_src.bottom,
            "line 1 cover {:?} must fully cover source {:?}",
            (p1.x, p1.y, p1.w, p1.h),
            line1_src
        );
        assert!(
            p2.y <= line2_src.top && p2.y + p2.h >= line2_src.bottom,
            "line 2 cover {:?} must fully cover source {:?}",
            (p2.x, p2.y, p2.w, p2.h),
            line2_src
        );
        assert!(
            p1.font_size >= 18.0 && p2.font_size >= 18.0,
            "both stacked lines must remain readable >= 18px, got ({}, {})",
            p1.font_size,
            p2.font_size
        );
    }

    #[test]
    fn render_items_to_pixmap_clipped_leaves_zero_pixels_inside_occluding_rects() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();
        let item = PreparedDraw {
            bg_patch: None,
            x: 100,
            y: 100,
            w: 400,
            h: 80,
            font_size: 22.0,
            text: "Dialogue behind a floating chat window".to_string(),
            mask_mode: MaskMode::OpaqueFill,
            bg_rgba: Some([28, 22, 18, 255]),
            bg_gradient: None,
            text_style: None,
        };
        let occluding = Rect {
            left: 260,
            top: 80,
            right: 520,
            bottom: 220,
        };

        let mut pixmap = Pixmap::new(640, 320).unwrap();
        render_items_to_pixmap_clipped(
            &mut pixmap,
            &mut font_system,
            &mut swash_cache,
            &[item],
            &appearance,
            &[occluding],
        );

        let stride = pixmap.width() as usize * 4;
        let data = pixmap.data();
        let mut drawn_inside_occluded = 0usize;
        let mut drawn_outside_occluded = 0usize;
        for y in 100..180 {
            for x in 100..500 {
                let alpha = data[y * stride + x * 4 + 3];
                let in_occ = x as i32 >= occluding.left
                    && (x as i32) < occluding.right
                    && y as i32 >= occluding.top
                    && (y as i32) < occluding.bottom;
                if alpha > 0 {
                    if in_occ {
                        drawn_inside_occluded += 1;
                    } else {
                        drawn_outside_occluded += 1;
                    }
                }
            }
        }
        assert_eq!(drawn_inside_occluded, 0);
        assert!(drawn_outside_occluded > 0);
    }

    #[test]
    fn double_buffer_ring_never_reuses_in_use_slot() {
        let mut ring = DoubleBufferRing::new();
        let first = ring.acquire().expect("first slot");
        let second = ring.acquire().expect("second slot");
        assert_ne!(first, second);
        assert!(ring.acquire().is_none());
        assert!(ring.in_use(first));
        assert!(ring.in_use(second));
        ring.release(first);
        assert!(!ring.in_use(first));
        assert_eq!(ring.acquire(), Some(first));
        assert!(ring.acquire().is_none());
        ring.release(second);
        assert_eq!(ring.acquire(), Some(second));
    }

    #[test]
    fn latest_mailbox_coalesces_to_newest_plan() {
        let mailbox = LatestMailbox::new();
        assert!(mailbox.take().is_none());
        assert!(!mailbox.try_send(RenderPlan::hidden(1, (0, 0), Vec::new())));
        assert!(mailbox.try_send(RenderPlan::hidden(2, (0, 0), Vec::new())));
        let plan = mailbox.take().expect("latest plan");
        assert_eq!(plan.epoch, 2);
        assert!(!plan.visible);
        assert!(mailbox.take().is_none());
    }

    #[test]
    fn frame_pacer_coalesces_depth_one_and_honors_watchdog() {
        let now = Instant::now();
        let mut pacer = FramePacer::new();
        pacer.offer(RenderPlan::hidden(1, (0, 0), Vec::new()));
        pacer.offer(RenderPlan::hidden(2, (0, 0), Vec::new()));
        assert_eq!(pacer.pending_plan().expect("pending").epoch, 2);
        assert!(pacer.can_commit(now));
        let committed = pacer.take_pending().expect("commit first");
        assert_eq!(committed.epoch, 2);
        pacer.mark_committed(now);
        pacer.offer(RenderPlan::hidden(3, (0, 0), Vec::new()));
        assert!(pacer.frame_callback_pending());
        assert!(!pacer.can_commit(now + Duration::from_millis(99)));
        assert!(pacer.can_commit(now + Duration::from_millis(100)));
        pacer.on_frame();
        assert!(!pacer.frame_callback_pending());
    }

    #[test]
    fn commit_simulation_commits_every_plan_once_including_hidden() {
        let now = Instant::now();
        let mut pacer = FramePacer::new();
        let mut ring = DoubleBufferRing::new();
        let plans = vec![
            RenderPlan::hidden(1, (0, 0), Vec::new()),
            RenderPlan::visible(2, Vec::new(), Vec::new(), (0, 0), Vec::new()),
        ];
        for plan in plans {
            let expected_epoch = plan.epoch;
            let expected_visible = plan.visible;
            pacer.offer(plan);
            assert!(pacer.can_commit(now));
            let idx = ring.acquire().expect("free slot");
            let committed = pacer.take_pending().expect("plan");
            assert_eq!(committed.epoch, expected_epoch);
            assert_eq!(committed.visible, expected_visible);
            pacer.mark_committed(now);
            assert!(pacer.pending_plan().is_none());
            assert!(pacer.frame_callback_pending());
            ring.release(idx);
            pacer.on_frame();
        }
    }


    #[test]
    fn record_overlay_commit_writes_hash_only_jsonl() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "waytrans-overlay-trace-{}-{}.jsonl",
            std::process::id(),
            nanos
        ));
        let logger = TraceLogger::open(&path).unwrap();
        let raw_text = "秘密のセリフ Secret line";
        let plan = RenderPlan::visible(
            3,
            vec![OverlayItem {
                bg_patch: None,
                pos_x: 10,
                pos_y: 20,
                font_size: 16,
                max_width: 200,
                est_height: 40,
                actual_w: 200,
                trans: raw_text.to_string(),
                src_left_mon: 10,
                src_w: 200,
                src_top_mon: 20,
                src_bottom_mon: 60,
                bg_rgba: None,
                bg_gradient: None,
                text_style: None,
                mask_mode: MaskMode::InkPatch,
                is_speaker: false,
            }],
            Vec::new(),
            (0, 0),
            vec![Rect::from_xywh(10, 20, 200, 40)],
        );
        let prepared = vec![PreparedDraw {
            bg_patch: None,
            x: 30,
            y: 44,
            w: 150,
            h: 52,
            font_size: 16.0,
            text: "painted output".to_string(),
            mask_mode: MaskMode::InkPatch,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
        }];
        record_overlay_commit(Some(&logger), &plan, &prepared, 1);
        drop(logger);
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!raw.contains(raw_text));
        assert!(!raw.contains("Secret line"));
        assert!(!raw.contains("painted output"));
        let value: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(value["kind"], "overlay_commit");
        assert_eq!(value["epoch"], 3);
        assert_eq!(value["visible"], true);
        assert_eq!(value["buffer_slot"], 1);
        assert_eq!(value["occluding_count"], 1);
        assert_eq!(
            value["items"][0]["translation_hash"],
            waytrans_core::trace::hash_text(raw_text)
        );
        assert_eq!(value["items"][0]["rect"]["left"], 30);
        assert_eq!(value["items"][0]["rect"]["top"], 44);
        assert_eq!(value["items"][0]["rect"]["right"], 180);
        assert_eq!(value["items"][0]["rect"]["bottom"], 96);
        assert!(value["items"][0].get("text").is_none());
        assert!(value["items"][0].get("translation").is_none());
        assert!(value["items"][0].get("raw_text").is_none());
        assert!(value["items"][0].get("source").is_none());
    }

    #[test]
    fn wakefd_mailbox_wakes_poll_immediately_on_send_and_shutdown() {
        let wake = WakeFd::new().expect("wake fd");
        let mut direct_pfd = libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        wake.wake();
        assert!(unsafe { libc::poll(&mut direct_pfd, 1, 0) } > 0);
        wake.drain();

        let mailbox = Arc::new(LatestMailbox::new());
        let mail_fd = mailbox.wake_raw_fd();
        let mut pfd = libc::pollfd {
            fd: mail_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0);

        let start = Instant::now();
        let sender = {
            let mailbox = Arc::clone(&mailbox);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(2));
                mailbox.try_send(RenderPlan::hidden(1, (0, 0), Vec::new()));
            })
        };
        pfd.revents = 0;
        let ready = unsafe { libc::poll(&mut pfd, 1, 1000) };
        let send_elapsed = start.elapsed();
        sender.join().unwrap();
        assert!(ready > 0);
        assert_eq!(pfd.revents & libc::POLLIN, libc::POLLIN);
        assert!(
            send_elapsed < Duration::from_millis(25),
            "try_send wake took {:?}",
            send_elapsed
        );
        mailbox.drain_wake();
        assert_eq!(mailbox.take().expect("sent plan").epoch, 1);

        let start = Instant::now();
        let waker = {
            let mailbox = Arc::clone(&mailbox);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(2));
                mailbox.wake();
            })
        };
        pfd.revents = 0;
        let ready = unsafe { libc::poll(&mut pfd, 1, 1000) };
        let wake_elapsed = start.elapsed();
        waker.join().unwrap();
        assert!(ready > 0);
        assert_eq!(pfd.revents & libc::POLLIN, libc::POLLIN);
        assert!(
            wake_elapsed < Duration::from_millis(25),
            "shutdown wake took {:?}",
            wake_elapsed
        );
        mailbox.drain_wake();
    }

    #[test]
    fn failed_draw_restores_render_plan_to_pacer() {
        let mut pacer = FramePacer::new();
        let plan = RenderPlan::hidden(7, (0, 0), Vec::new());
        pacer.offer(plan);
        let taken = pacer.take_pending().expect("taken plan");
        assert!(pacer.pending_plan().is_none());
        restore_plan_if_empty(&mut pacer, taken);
        assert_eq!(pacer.pending_plan().expect("restored plan").epoch, 7);

        let restored = pacer.take_pending().expect("restored plan");
        pacer.offer(RenderPlan::hidden(8, (0, 0), Vec::new()));
        restore_plan_if_empty(&mut pacer, restored);
        assert_eq!(pacer.pending_plan().expect("newer plan").epoch, 8);
    }

    #[test]
    fn double_buffer_ring_acquire_available_uses_slot_one_when_slot_zero_unavailable() {
        let mut ring = DoubleBufferRing::new();
        assert_eq!(ring.acquire_available([false, true]), Some(1));
        assert!(ring.in_use(1));
        assert!(!ring.in_use(0));
        assert!(ring.acquire_available([false, true]).is_none());
        ring.release(1);
        assert_eq!(ring.acquire_available([true, false]), Some(0));
        assert!(ring.in_use(0));
        assert!(!ring.in_use(1));
    }

    #[test]
    fn retired_buffers_retained_until_matching_generation_release() {
        let mut buffers = [Some("slot0"), Some("slot1")];
        let mut retired = retire_in_use_buffers(&mut buffers, [true, false], 4);
        assert_eq!(buffers, [None, None]);
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].0, 4);
        assert_eq!(retired[0].1, 0);
        assert_eq!(retired[0].2, "slot0");
        assert!(take_retired_buffer(&mut retired, 5, 0).is_none());
        assert_eq!(retired.len(), 1);
        assert!(take_retired_buffer(&mut retired, 4, 1).is_none());
        assert_eq!(retired.len(), 1);
        assert_eq!(take_retired_buffer(&mut retired, 4, 0), Some("slot0"));
        assert!(retired.is_empty());
    }

    fn test_prepared_item(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        text: &str,
        font_size: f32,
    ) -> PreparedDraw {
        PreparedDraw {
            bg_patch: None,
            x,
            y,
            w,
            h,
            font_size,
            text: text.to_string(),
            mask_mode: MaskMode::OpaqueFill,
            bg_rgba: Some([255, 0, 255, 255]),
            bg_gradient: None,
            text_style: None,
        }
    }

    fn reference_full_frame_bgra(
        width: usize,
        height: usize,
        items: &[PreparedDraw],
        font_system: &mut FontSystem,
        swash_cache: &mut SwashCache,
        appearance: &OverlayAppearance,
    ) -> Vec<u8> {
        let mut pixmap = Pixmap::new(width as u32, height as u32).expect("pixmap");
        pixmap.fill(Color::TRANSPARENT);
        render_items_to_pixmap_clipped(
            &mut pixmap,
            font_system,
            swash_cache,
            items,
            appearance,
            &[],
        );
        let src = pixmap.data();
        let mut dst = vec![0u8; width * height * 4];
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
        dst
    }

    #[test]
    fn dirty_rect_blit_matches_full_frame_pipeline_across_frames() {
        let width = 320usize;
        let height = 180usize;
        let size = width * height * 4;
        let appearance = OverlayAppearance::default();
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();

        let frames: Vec<Vec<PreparedDraw>> = vec![
            vec![test_prepared_item(20, 30, 140, 40, "Hello", 24.0)],
            vec![test_prepared_item(90, 50, 140, 40, "Hello", 24.0)],
            vec![test_prepared_item(90, 50, 80, 28, "Hi", 18.0)],
            Vec::new(),
        ];

        let mut pixmap = Pixmap::new(width as u32, height as u32).expect("pixmap");
        pixmap.fill(Color::TRANSPARENT);
        let mut last_pixmap_dirty: Option<Rect> = None;
        let mut slot_dirty: [Option<Rect>; 2] = [None, None];
        let mut slots: [Vec<u8>; 2] = [vec![0u8; size], vec![0u8; size]];

        for (step, items) in frames.iter().enumerate() {
            if let Some(old_dirty) = last_pixmap_dirty {
                clear_pixmap_rect(&mut pixmap, old_dirty);
            }
            render_items_to_pixmap_clipped(
                &mut pixmap,
                &mut font_system,
                &mut swash_cache,
                items,
                &appearance,
                &[],
            );
            let curr_dirty = prepared_items_dirty_rect(items, width as i32, height as i32);
            let idx = step % 2;
            let damage = union_opt_rect(slot_dirty[idx], curr_dirty);
            if let Some(damage) = damage {
                blit_rgba_to_bgra_rect(
                    pixmap.data(),
                    &mut slots[idx],
                    width,
                    height,
                    damage,
                );
            }
            last_pixmap_dirty = curr_dirty;
            slot_dirty[idx] = curr_dirty;

            let expected = reference_full_frame_bgra(
                width,
                height,
                items,
                &mut font_system,
                &mut swash_cache,
                &appearance,
            );
            assert_eq!(slots[idx], expected, "pixel mismatch at frame {step}");
        }

        assert!(!frames[0].is_empty());
    }

    #[test]
    fn small_subtitle_update_dirty_rect_stays_localized() {
        let items = vec![test_prepared_item(900, 960, 320, 48, "line", 24.0)];
        let dirty = prepared_items_dirty_rect(&items, 1920, 1080).expect("dirty rect");
        assert!(dirty.width() < 400, "width={}", dirty.width());
        assert!(dirty.height() < 120, "height={}", dirty.height());
        assert!(
            dirty.area() < (1920i64 * 1080i64) / 20,
            "area={}",
            dirty.area()
        );
    }

    #[test]
    fn opaque_fill_tight_choice_pill_and_talk_prompt_fully_cover_underestimated_bottom_strokes() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();

        let pill1_surf = Rect::from_xywh(680, 320, 280, 42);
        let pill1_src = Rect::from_xywh(700, 326, 170, 31);
        let pill1_underestimated_ink = Rect::from_xywh(700, 326, 170, 27);

        let pill2_surf = Rect::from_xywh(680, 370, 280, 42);
        let pill2_src = Rect::from_xywh(700, 376, 160, 31);
        let pill2_underestimated_ink = Rect::from_xywh(700, 376, 160, 27);

        let talk_surf = Rect::from_xywh(160, 620, 240, 40);
        let talk_src = Rect::from_xywh(174, 626, 150, 30);
        let talk_underestimated_ink = Rect::from_xywh(174, 626, 150, 26);

        let mk_item = |src: Rect, surf: Rect, ink: Rect, bg: [u8; 4], fg: [u8; 3], trans: &str| {
            OverlayItem {
                pos_x: src.left,
                pos_y: src.top,
                font_size: 20,
                max_width: src.width(),
                est_height: src.height(),
                actual_w: src.width(),
                trans: trans.to_string(),
                src_left_mon: src.left,
                src_w: src.width(),
                src_top_mon: src.top,
                src_bottom_mon: src.bottom,
                bg_patch: None,
                bg_rgba: Some(bg),
                bg_gradient: None,
                text_style: Some(waytrans_core::TextBlockStyle {
                    bg_rgba: bg,
                    bg_gradient: None,
                    fg_rgb: Some(fg),
                    outline_rgba: None,
                    surface_rect: Some(surf),
                    ink_rect: Some(ink),
                    centered_in_surface: false,
                    busy_background: false,
                }),
                mask_mode: MaskMode::OpaqueFill,
                is_speaker: false,
            }
        };

        let mut items = vec![
            mk_item(
                pill1_src,
                pill1_surf,
                pill1_underestimated_ink,
                [242, 242, 246, 255],
                [18, 22, 34],
                "Let's go together.",
            ),
            mk_item(
                pill2_src,
                pill2_surf,
                pill2_underestimated_ink,
                [24, 30, 56, 255],
                [242, 242, 248],
                "Let me think about it.",
            ),
            mk_item(
                talk_src,
                talk_surf,
                talk_underestimated_ink,
                [18, 28, 62, 255],
                [242, 244, 250],
                "Akihiko Sanada",
            ),
        ];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 3);

        let mut pixmap = Pixmap::new(1280, 720).unwrap();
        for p in &prepared {
            render_item_to_pixmap(&mut pixmap, &mut font_system, &mut swash_cache, p, &appearance);
        }

        let data = pixmap.data();
        for (label, src) in [
            ("choice_pill_1", pill1_src),
            ("choice_pill_2", pill2_src),
            ("talk_prompt", talk_src),
        ] {
            let mut exposed = 0usize;
            for y in src.top..src.bottom {
                for x in src.left..src.right {
                    let a = data[((y as usize) * 1280 + (x as usize)) * 4 + 3];
                    if a < 250 {
                        exposed += 1;
                    }
                }
            }
            assert_eq!(
                exposed, 0,
                "{label}: {exposed} source glyph pixels in {:?} were not fully opaque under cover patch",
                src
            );
        }

        assert!(
            prepared[0].y + prepared[0].h <= pill2_surf.top,
            "choice pill 1 cover bottom {} must not overlap choice pill 2 top {}",
            prepared[0].y + prepared[0].h,
            pill2_surf.top
        );
    }

    #[test]
    fn opaque_fill_tall_non_pill_surface_does_not_inflate_tight_ink_bleed() {
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();
        let surf = Rect::from_xywh(100, 400, 900, 240);
        let src = Rect::from_xywh(140, 440, 180, 28);
        let mut items = vec![OverlayItem {
            pos_x: src.left,
            pos_y: src.top,
            font_size: 20,
            max_width: src.width(),
            est_height: src.height(),
            actual_w: src.width(),
            trans: "OK".into(),
            src_left_mon: src.left,
            src_w: src.width(),
            src_top_mon: src.top,
            src_bottom_mon: src.bottom,
            mask_mode: MaskMode::OpaqueFill,
            bg_patch: None,
            bg_rgba: Some([20, 24, 34, 255]),
            bg_gradient: None,
            text_style: Some(waytrans_core::TextBlockStyle {
                fg_rgb: Some([248, 248, 250]),
                outline_rgba: None,
                bg_rgba: [20, 24, 34, 255],
                bg_gradient: None,
                busy_background: false,
                surface_rect: Some(surf),
                ink_rect: Some(src),
                centered_in_surface: false,
            }),
            is_speaker: false,
        }];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 1);
        assert!(
            prepared[0].x >= src.left - 2 && prepared[0].y >= src.top - 2,
            "tall non-pill surface inflated tight ink bleed to ({}, {}) from source {:?}",
            prepared[0].x,
            prepared[0].y,
            src
        );
    }

    #[test]
    fn opaque_fill_tight_pill_clamps_7px_descender_expansion_instead_of_dropping_to_zero() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();
        let surf = Rect::from_xywh(680, 320, 280, 46);
        let src = Rect::from_xywh(700, 325, 170, 37);
        let ink = Rect::from_xywh(700, 325, 170, 30);
        let mut items = vec![OverlayItem {
            pos_x: src.left,
            pos_y: src.top,
            font_size: 20,
            max_width: src.width(),
            est_height: src.height(),
            actual_w: src.width(),
            trans: "Wait".into(),
            src_left_mon: src.left,
            src_w: src.width(),
            src_top_mon: src.top,
            src_bottom_mon: src.bottom,
            mask_mode: MaskMode::OpaqueFill,
            bg_patch: None,
            bg_rgba: Some([24, 30, 56, 255]),
            bg_gradient: None,
            text_style: Some(waytrans_core::TextBlockStyle {
                fg_rgb: Some([242, 242, 248]),
                outline_rgba: None,
                bg_rgba: [24, 30, 56, 255],
                bg_gradient: None,
                busy_background: false,
                surface_rect: Some(surf),
                ink_rect: Some(ink),
                centered_in_surface: false,
            }),
            is_speaker: false,
        }];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 1);
        let mut pixmap = Pixmap::new(1280, 720).unwrap();
        render_item_to_pixmap(
            &mut pixmap,
            &mut font_system,
            &mut swash_cache,
            &prepared[0],
            &appearance,
        );
        let data = pixmap.data();
        let mut exposed = 0usize;
        for y in src.top..src.bottom {
            for x in src.left..src.right {
                let a = data[((y as usize) * 1280 + (x as usize)) * 4 + 3];
                if a < 250 {
                    exposed += 1;
                }
            }
        }
        assert_eq!(
            exposed, 0,
            "4px tight cover pad must not collapse 7px descender expansion: {exposed} source pixels left exposed in {:?}",
            src
        );
    }

    #[test]
    fn short_dialogue_item_is_not_shrunk_as_a_nameplate() {
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();
        let src = Rect::from_xywh(300, 820, 150, 30);
        let mut items = vec![OverlayItem {
            pos_x: src.left,
            pos_y: src.top,
            font_size: 26,
            max_width: src.width(),
            est_height: src.height(),
            actual_w: src.width(),
            trans: "Where are you going now?".to_string(),
            src_left_mon: src.left,
            src_w: src.width(),
            src_top_mon: src.top,
            src_bottom_mon: src.bottom,
            bg_patch: None,
            bg_rgba: Some([18, 28, 62, 255]),
            bg_gradient: None,
            text_style: None,
            mask_mode: MaskMode::InkPatch,
            is_speaker: false,
        }];
        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1920,
            1080,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 1);
        assert!(
            prepared[0].font_size >= 22.0,
            "short dialogue must not shrink like a speaker nameplate; got font_size {} for {:?}",
            prepared[0].font_size,
            prepared[0].text
        );
    }

    #[test]
    fn narrow_speaker_nameplate_scales_single_line_without_wrapping_into_talk_label() {
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();

        let nameplate_surf = Rect::from_xywh(152, 736, 98, 48);
        let speaker_src = Rect::from_xywh(158, 740, 86, 24);
        let mut items = vec![OverlayItem {
            pos_x: speaker_src.left,
            pos_y: speaker_src.top,
            font_size: 26,
            max_width: speaker_src.width(),
            est_height: speaker_src.height(),
            actual_w: speaker_src.width(),
            trans: "Akihiko Sanada".to_string(),
            src_left_mon: speaker_src.left,
            src_w: speaker_src.width(),
            src_top_mon: speaker_src.top,
            src_bottom_mon: speaker_src.bottom,
            bg_patch: None,
            bg_rgba: Some([18, 36, 92, 255]),
            bg_gradient: None,
            text_style: Some(waytrans_core::TextBlockStyle {
                bg_rgba: [18, 36, 92, 255],
                bg_gradient: None,
                fg_rgb: Some([245, 248, 255]),
                outline_rgba: None,
                surface_rect: Some(nameplate_surf),
                ink_rect: Some(speaker_src),
                centered_in_surface: false,
                busy_background: false,
            }),
            mask_mode: MaskMode::from_role("speaker"),
            is_speaker: true,
        }];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1920,
            1080,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 1);
        assert!(
            !prepared[0].text.contains('\n'),
            "narrow speaker nameplate must shrink font to stay single-line rather than wrapping into TALK below; got {:?}",
            prepared[0].text
        );
        assert!(
            prepared[0].h <= speaker_src.height() + 12,
            "narrow speaker nameplate height {} must stay single-line near src height {} without colliding into TALK space below",
            prepared[0].h,
            speaker_src.height()
        );
        assert!(
            prepared[0].x + prepared[0].w <= nameplate_surf.right,
            "narrow speaker nameplate right {} must not overhang surface right {}",
            prepared[0].x + prepared[0].w,
            nameplate_surf.right
        );
    }

    #[test]
    fn empty_or_whitespace_translation_never_paints_blank_opaque_badge() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();

        let badge_src = Rect::from_xywh(40, 960, 260, 34);
        let mut items = vec![OverlayItem {
            pos_x: badge_src.left,
            pos_y: badge_src.top,
            font_size: 20,
            max_width: badge_src.width(),
            est_height: badge_src.height(),
            actual_w: badge_src.width(),
            trans: "   ".to_string(),
            src_left_mon: badge_src.left,
            src_w: badge_src.width(),
            src_top_mon: badge_src.top,
            src_bottom_mon: badge_src.bottom,
            bg_patch: None,
            bg_rgba: Some([16, 26, 58, 255]),
            bg_gradient: None,
            text_style: None,
            mask_mode: MaskMode::InkPatch,
            is_speaker: false,
        }];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1920,
            1080,
            &mut font_system,
            &appearance,
        );
        assert!(
            prepared.is_empty(),
            "whitespace-only translation must never produce a blank PreparedDraw badge; got {} items",
            prepared.len()
        );

        let blank_draw = PreparedDraw {
            x: 40,
            y: 960,
            w: 260,
            h: 34,
            text: "  ".to_string(),
            font_size: 20.0,
            bg_patch: None,
            bg_rgba: Some([16, 26, 58, 255]),
            bg_gradient: None,
            text_style: None,
            mask_mode: MaskMode::InkPatch,
        };
        let mut pixmap = Pixmap::new(340, 1020).unwrap();
        render_item_to_pixmap(
            &mut pixmap,
            &mut font_system,
            &mut swash_cache,
            &blank_draw,
            &appearance,
        );
        let painted = pixmap.data().chunks_exact(4).filter(|px| px[3] > 0).count();
        assert_eq!(
            painted, 0,
            "render_item_to_pixmap must paint 0 pixels for empty/whitespace translations; painted {painted}"
        );
    }

    #[test]
    fn narrow_speaker_nameplate_never_wraps_with_tight_diagonal_surface_or_opaque_fill() {
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();

        let tight_surf = Rect::from_xywh(152, 736, 66, 44);
        let speaker_src = Rect::from_xywh(156, 740, 82, 24);
        let mut items = vec![
            OverlayItem {
                pos_x: speaker_src.left,
                pos_y: speaker_src.top,
                font_size: 26,
                max_width: speaker_src.width(),
                est_height: speaker_src.height(),
                actual_w: speaker_src.width(),
                trans: "Akihiko Sanada".to_string(),
                src_left_mon: speaker_src.left,
                src_w: speaker_src.width(),
                src_top_mon: speaker_src.top,
                src_bottom_mon: speaker_src.bottom,
                bg_patch: None,
                bg_rgba: Some([18, 36, 92, 255]),
                bg_gradient: None,
                text_style: Some(waytrans_core::TextBlockStyle {
                    bg_rgba: [18, 36, 92, 255],
                    bg_gradient: None,
                    fg_rgb: Some([245, 248, 255]),
                    outline_rgba: None,
                    surface_rect: Some(tight_surf),
                    ink_rect: Some(speaker_src),
                    centered_in_surface: false,
                    busy_background: false,
                }),
                mask_mode: MaskMode::InkPatch,
                is_speaker: true,
            },
            OverlayItem {
                pos_x: 500,
                pos_y: 740,
                font_size: 24,
                max_width: 72,
                est_height: 24,
                actual_w: 72,
                trans: "Junpei Iori".to_string(),
                src_left_mon: 500,
                src_w: 72,
                src_top_mon: 740,
                src_bottom_mon: 764,
                bg_patch: None,
                bg_rgba: Some([18, 36, 92, 255]),
                bg_gradient: None,
                text_style: Some(waytrans_core::TextBlockStyle {
                    bg_rgba: [18, 36, 92, 255],
                    bg_gradient: None,
                    fg_rgb: Some([245, 248, 255]),
                    outline_rgba: None,
                    surface_rect: Some(Rect::from_xywh(496, 736, 74, 44)),
                    ink_rect: Some(Rect::from_xywh(500, 740, 72, 24)),
                    centered_in_surface: false,
                    busy_background: false,
                }),
                mask_mode: MaskMode::OpaqueFill,
                is_speaker: true,
            },
        ];

        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1920,
            1080,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 2);
        for p in &prepared {
            assert!(
                !p.text.contains('\n'),
                "speaker nameplate must stay single-line even with tight diagonal surface or OpaqueFill; got {:?}",
                p.text
            );
            assert!(
                p.h <= 36,
                "speaker nameplate height {} must stay single-line without colliding into TALK below for {:?}",
                p.h,
                p.text
            );
        }
    }

    #[test]
    fn overlay_commit_trace_uses_post_layout_painted_bounds() {
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();
        let src = Rect::from_xywh(100, 200, 240, 36);
        let item = OverlayItem {
            pos_x: src.left,
            pos_y: src.top,
            font_size: 20,
            max_width: src.width(),
            est_height: src.height(),
            actual_w: src.width(),
            trans: "Short painted line".to_string(),
            src_left_mon: src.left,
            src_w: src.width(),
            src_top_mon: src.top,
            src_bottom_mon: src.bottom,
            bg_patch: None,
            bg_rgba: Some([20, 28, 44, 255]),
            bg_gradient: None,
            text_style: None,
            mask_mode: MaskMode::InkPatch,
            is_speaker: false,
        };
        let mut items = vec![item.clone()];
        let (prepared, _) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 1);
        let traced_rect = Rect {
            left: prepared[0].x,
            top: prepared[0].y,
            right: prepared[0].x + prepared[0].w,
            bottom: prepared[0].y + prepared[0].h,
        };
        assert_ne!(traced_rect, src);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "waytrans-overlay-layout-trace-{}-{}.jsonl",
            std::process::id(),
            nanos
        ));
        let logger = TraceLogger::open(&path).unwrap();
        let plan = RenderPlan::visible(9, vec![item], vec![src], (0, 0), Vec::new());
        record_overlay_commit(Some(&logger), &plan, &prepared, 0);
        drop(logger);
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(value["items"][0]["rect"]["left"], traced_rect.left);
        assert_eq!(value["items"][0]["rect"]["top"], traced_rect.top);
        assert_eq!(value["items"][0]["rect"]["right"], traced_rect.right);
        assert_eq!(value["items"][0]["rect"]["bottom"], traced_rect.bottom);
        assert_eq!(
            value["items"][0]["translation_hash"],
            waytrans_core::trace::hash_text("Short painted line")
        );
    }

    #[test]
    fn stacked_colliding_inplace_items_refit_text_and_cover_their_source() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let appearance = OverlayAppearance::default();
        let src1 = Rect::from_xywh(100, 100, 60, 28);
        let src2 = Rect::from_xywh(180, 134, 120, 28);
        let mk_item = |src: Rect, trans: &str| OverlayItem {
            pos_x: src.left,
            pos_y: src.top,
            font_size: 20,
            max_width: src.width(),
            est_height: src.height(),
            actual_w: src.width(),
            trans: trans.to_string(),
            src_left_mon: src.left,
            src_w: src.width(),
            src_top_mon: src.top,
            src_bottom_mon: src.bottom,
            bg_patch: None,
            bg_rgba: Some([24, 34, 58, 255]),
            bg_gradient: None,
            text_style: None,
            mask_mode: MaskMode::InkPatch,
            is_speaker: false,
        };
        let mut items = vec![
            mk_item(
                src1,
                "This choice needs a much longer translation that wraps across several lines",
            ),
            mk_item(src2, "Next"),
        ];
        let (prepared, masks) = prepare_draw_items(
            &mut items,
            &[],
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );
        assert_eq!(prepared.len(), 2);
        assert_eq!(masks.len(), 2);
        let p0 = &prepared[0];
        let p1 = &prepared[1];

        assert!(p0.x <= src1.left && p0.x + p0.w >= src1.right);
        assert!(p0.y <= src1.top && p0.y + p0.h >= src1.bottom);
        assert!(p1.x <= src2.left && p1.x + p1.w >= src2.right);
        assert!(p1.y <= src2.top && p1.y + p1.h >= src2.bottom);
        assert!(
            p0.y + p0.h <= p1.y,
            "post-collision covers overlap: p0={:?} p1={:?}",
            (p0.x, p0.y, p0.w, p0.h),
            (p1.x, p1.y, p1.w, p1.h)
        );

        let inner_w = (p0.w - 8).max(8) as f32;
        let (_, text_w, text_h, _) =
            measure_text(&mut font_system, &p0.text, p0.font_size, Some(inner_w), None);
        assert!(
            text_w.ceil() as i32 <= (p0.w - 8).max(8),
            "text width {} exceeds cover inner width {}",
            text_w,
            (p0.w - 8).max(8)
        );
        assert!(
            text_h.ceil() as i32 + 4 <= p0.h,
            "post-collision refit must fit wrapped text height {} plus padding into cover h {} for {:?}",
            text_h,
            p0.h,
            p0.text
        );

        let mut pixmap = Pixmap::new(1280, 720).unwrap();
        for p in &prepared {
            render_item_to_pixmap(
                &mut pixmap,
                &mut font_system,
                &mut swash_cache,
                p,
                &appearance,
            );
        }
        let data = pixmap.data();
        for (label, src) in [("first", src1), ("second", src2)] {
            let mut exposed = 0usize;
            for y in src.top..src.bottom {
                for x in src.left..src.right {
                    let a = data[((y as usize) * 1280 + (x as usize)) * 4 + 3];
                    if a < 250 {
                        exposed += 1;
                    }
                }
            }
            assert_eq!(
                exposed, 0,
                "{label} source rect {:?} had {exposed} uncovered pixels",
                src
            );
        }
    }
}
