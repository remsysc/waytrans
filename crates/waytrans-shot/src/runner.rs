use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::backend::ShotBackend;
use crate::model::{
    ActionStep, CropMode, JobReport, JobSpec, JobStatus, LayerSnapshot, Rect, ShotError,
    TemplateContext, WindowSnapshot,
};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

struct SlotGuard<'a, B: ShotBackend> {
    backend: &'a B,
    output_name: String,
    pid_file: PathBuf,
    launched_pid: Option<u32>,
    sidecar_pid: Option<u32>,
}

impl<B: ShotBackend> Drop for SlotGuard<'_, B> {
    fn drop(&mut self) {
        if let Some(pid) = self.sidecar_pid {
            self.backend.kill_pid(pid);
        }
        if let Some(pid) = self.launched_pid {
            self.backend.kill_pid(pid);
        }
        let _ = fs::remove_file(&self.pid_file);
        self.backend.remove_output(&self.output_name);
    }
}

pub(crate) struct XdgDirs {
    pub cache: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
}

pub(crate) fn create_xdg_dirs(base: &Path) -> Result<XdgDirs, ShotError> {
    let cache = base.join("cache");
    let config = base.join("config");
    let state = base.join("state");
    fs::create_dir_all(&cache)?;
    fs::create_dir_all(&config)?;
    fs::create_dir_all(&state)?;
    Ok(XdgDirs {
        cache,
        config,
        state,
    })
}

pub(crate) fn inject_xdg_env(env: &mut BTreeMap<String, String>, xdg: &XdgDirs) {
    env.entry("XDG_CACHE_HOME".to_string())
        .or_insert_with(|| xdg.cache.to_string_lossy().into_owned());
    env.entry("XDG_CONFIG_HOME".to_string())
        .or_insert_with(|| xdg.config.to_string_lossy().into_owned());
    env.entry("XDG_STATE_HOME".to_string())
        .or_insert_with(|| xdg.state.to_string_lossy().into_owned());
}

pub(crate) fn resolve_live_rect<B: ShotBackend>(
    backend: &B,
    window_address: &str,
    fallback: Rect,
) -> Rect {
    backend
        .list_clients()
        .ok()
        .and_then(|clients| {
            clients
                .into_iter()
                .find(|c| c.address == window_address)
                .map(|c| c.rect)
        })
        .unwrap_or(fallback)
}

pub fn run_jobs<B: ShotBackend>(
    backend: &B,
    jobs: Vec<JobSpec>,
    max_parallel: usize,
    run_dir: PathBuf,
    cancel: Arc<AtomicBool>,
) -> Vec<JobReport> {
    let total = jobs.len();
    if total == 0 {
        return Vec::new();
    }

    let worker_count = max_parallel.max(1).min(total);
    let queue = Mutex::new(VecDeque::from(jobs));
    let results: Mutex<Vec<(usize, JobReport)>> = Mutex::new(Vec::with_capacity(total));
    let proc_id = std::process::id();

    thread::scope(|scope| {
        for _ in 0..worker_count {
            let queue_ref = &queue;
            let results_ref = &results;
            let run_dir_ref = &run_dir;
            let cancel_ref = Arc::clone(&cancel);

            scope.spawn(move || loop {
                let job = {
                    let mut guard = queue_ref.lock().expect("job queue lock poisoned");
                    guard.pop_front()
                };
                let Some(job) = job else {
                    break;
                };
                let job_id = job.id;
                let report = execute_single_job(backend, &job, proc_id, run_dir_ref, &cancel_ref);
                results_ref
                    .lock()
                    .expect("results lock poisoned")
                    .push((job_id, report));
            });
        }
    });

    let _ = fs::remove_dir_all(&run_dir);

    let mut collected = results.into_inner().expect("results lock poisoned");
    collected.sort_by_key(|(id, _)| *id);
    collected.into_iter().map(|(_, report)| report).collect()
}

fn execute_single_job<B: ShotBackend>(
    backend: &B,
    job: &JobSpec,
    proc_id: u32,
    run_dir: &Path,
    cancel: &AtomicBool,
) -> JobReport {
    let start = Instant::now();
    let output_name = format!("wtshot-{proc_id}-{}", job.id);

    if cancel.load(Ordering::Relaxed) {
        return failed_report(job, None, start, ShotError::Cancelled);
    }

    let job_dir = run_dir.join(format!("job-{}", job.id));
    let xdg = match create_xdg_dirs(&job_dir.join("xdg")) {
        Ok(dirs) => dirs,
        Err(err) => return failed_report(job, None, start, err),
    };

    let output_info = match backend.create_output(&output_name, job.resolution) {
        Ok(info) => info,
        Err(err) => return failed_report(job, None, start, err),
    };

    let pid_file = job_dir.join("app.pid");
    let mut guard = SlotGuard {
        backend,
        output_name: output_info.name.clone(),
        pid_file: pid_file.clone(),
        launched_pid: None,
        sidecar_pid: None,
    };

    let mut app_env = job.env.clone();
    if job.isolate_xdg {
        inject_xdg_env(&mut app_env, &xdg);
    }

    let launched_pid =
        match backend.launch_app(output_info.workspace_id, &job.command, &app_env, &pid_file) {
            Ok(pid) => pid,
            Err(err) => return failed_report(job, Some(output_info.name), start, err),
        };
    guard.launched_pid = Some(launched_pid);

    let window = match wait_for_window(
        backend,
        output_info.workspace_id,
        launched_pid,
        Duration::from_millis(job.timeout_ms),
        cancel,
    ) {
        Ok(win) => win,
        Err(err) => return failed_report(job, Some(output_info.name), start, err),
    };

    if let Some(ref sidecar_cmd) = job.sidecar {
        let ctx = TemplateContext {
            output_name: output_info.name.clone(),
            workspace_id: output_info.workspace_id,
            window_address: window.address.clone(),
            window_rect: window.rect,
            xdg_cache: xdg.cache.clone(),
            xdg_config: xdg.config.clone(),
            xdg_state: xdg.state.clone(),
        };
        let expanded_cmd = ctx.expand_command(sidecar_cmd);
        let mut expanded_env = ctx.expand_env(&job.sidecar_env);
        if job.isolate_xdg {
            inject_xdg_env(&mut expanded_env, &xdg);
        }
        let log_file = job_dir.join("sidecar.log");
        match backend.launch_sidecar(&expanded_cmd, &expanded_env, &log_file) {
            Ok(pid) => guard.sidecar_pid = Some(pid),
            Err(err) => return failed_report(job, Some(output_info.name), start, err),
        }
        if job.sidecar_delay_ms > 0
            && !sleep_cancellable(Duration::from_millis(job.sidecar_delay_ms), cancel)
        {
            return failed_report(job, Some(output_info.name), start, ShotError::Cancelled);
        }
    }

    if !sleep_cancellable(Duration::from_millis(job.settle_ms), cancel) {
        return failed_report(job, Some(output_info.name), start, ShotError::Cancelled);
    }

    let mut screenshots = Vec::new();
    let mut step_shot_idx = 0usize;
    let mut last_step_was_shot = false;

    for step in &job.steps {
        if cancel.load(Ordering::Relaxed) {
            return failed_report(job, Some(output_info.name), start, ShotError::Cancelled);
        }
        last_step_was_shot = false;
        match step {
            ActionStep::Key {
                key,
                mods,
                repeat,
                delay_ms,
            } => {
                let count = (*repeat).max(1);
                for idx in 0..count {
                    if let Err(err) = backend.send_key(&window.address, mods, key) {
                        return failed_report(job, Some(output_info.name), start, err);
                    }
                    if idx + 1 < count && *delay_ms > 0 {
                        if !sleep_cancellable(Duration::from_millis(*delay_ms), cancel) {
                            return failed_report(
                                job,
                                Some(output_info.name),
                                start,
                                ShotError::Cancelled,
                            );
                        }
                    }
                }
            }
            ActionStep::Click {
                x,
                y,
                button,
                norm,
                double,
            } => {
                let live_rect = resolve_live_rect(backend, &window.address, window.rect);
                let (abs_x, abs_y) = live_rect.resolve_point(*x, *y, *norm);
                if let Err(err) = backend.click_pointer(abs_x, abs_y, *button, *double) {
                    return failed_report(job, Some(output_info.name), start, err);
                }
            }
            ActionStep::Move { x, y, norm } => {
                let live_rect = resolve_live_rect(backend, &window.address, window.rect);
                let (abs_x, abs_y) = live_rect.resolve_point(*x, *y, *norm);
                if let Err(err) = backend.move_pointer(abs_x, abs_y) {
                    return failed_report(job, Some(output_info.name), start, err);
                }
            }
            ActionStep::Scroll {
                x,
                y,
                norm,
                dx,
                dy,
            } => {
                let abs_pos = match (x, y) {
                    (Some(px), Some(py)) => {
                        let live_rect = resolve_live_rect(backend, &window.address, window.rect);
                        Some(live_rect.resolve_point(*px, *py, *norm))
                    }
                    _ => None,
                };
                if let Err(err) = backend.scroll_pointer(abs_pos, *dx, *dy) {
                    return failed_report(job, Some(output_info.name), start, err);
                }
            }
            ActionStep::Wait { ms } => {
                if !sleep_cancellable(Duration::from_millis(*ms), cancel) {
                    return failed_report(job, Some(output_info.name), start, ShotError::Cancelled);
                }
            }
            ActionStep::Shot { output, crop } => {
                step_shot_idx += 1;
                let dest = match output {
                    Some(p) if p.is_absolute() => p.clone(),
                    Some(p) => job.out_dir.join(p),
                    None => job
                        .out_dir
                        .join(format!("{}-step-{step_shot_idx:02}.png", job.name)),
                };
                let mode = crop.unwrap_or(job.crop);
                if let Err(err) = capture_with_mode(
                    backend,
                    mode,
                    &output_info.name,
                    &window.address,
                    window.rect,
                    &dest,
                ) {
                    return failed_report(job, Some(output_info.name), start, err);
                }
                screenshots.push(dest);
                last_step_was_shot = true;
            }
        }
    }

    if !last_step_was_shot {
        if let Err(err) = capture_with_mode(
            backend,
            job.crop,
            &output_info.name,
            &window.address,
            window.rect,
            &job.output_path,
        ) {
            return failed_report(job, Some(output_info.name), start, err);
        }
        screenshots.push(job.output_path.clone());
    }

    let layers: Vec<LayerSnapshot> = backend
        .list_layers()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.output_name == output_info.name)
        .collect();

    let primary_output = screenshots
        .last()
        .cloned()
        .unwrap_or_else(|| job.output_path.clone());

    let final_rect = resolve_live_rect(backend, &window.address, window.rect);

    JobReport {
        name: job.name.clone(),
        status: JobStatus::Ok,
        output_path: primary_output,
        screenshots,
        output_name: Some(output_info.name),
        window_address: Some(window.address),
        window_geometry: Some(final_rect),
        layers,
        elapsed_ms: start.elapsed().as_millis() as u64,
        error: None,
    }
}

pub(crate) fn capture_with_mode<B: ShotBackend>(
    backend: &B,
    crop: CropMode,
    output_name: &str,
    window_address: &str,
    fallback_rect: Rect,
    dest: &Path,
) -> Result<(), ShotError> {
    match crop {
        CropMode::Output => backend.capture_output(output_name, dest),
        CropMode::Window => {
            let live_rect = resolve_live_rect(backend, window_address, fallback_rect);
            backend.capture_region(live_rect, dest)
        }
    }
}

pub(crate) fn wait_for_window<B: ShotBackend>(
    backend: &B,
    workspace_id: i32,
    launched_pid: u32,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<WindowSnapshot, ShotError> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ShotError::Cancelled);
        }

        let clients = backend.list_clients()?;
        if let Some(found) = clients.into_iter().find(|c| {
            c.mapped
                && !c.hidden
                && (c.workspace_id == workspace_id
                    || c.pid == launched_pid
                    || backend.is_descendant_of(c.pid, launched_pid))
        }) {
            return Ok(found);
        }

        if Instant::now() >= deadline {
            return Err(ShotError::Timeout(timeout.as_millis() as u64));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

pub(crate) fn sleep_cancellable(duration: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(POLL_INTERVAL));
    }
    !cancel.load(Ordering::Relaxed)
}

fn failed_report(
    job: &JobSpec,
    output_name: Option<String>,
    start: Instant,
    err: ShotError,
) -> JobReport {
    JobReport {
        name: job.name.clone(),
        status: JobStatus::Failed,
        output_path: job.output_path.clone(),
        screenshots: Vec::new(),
        output_name,
        window_address: None,
        window_geometry: None,
        layers: Vec::new(),
        elapsed_ms: start.elapsed().as_millis() as u64,
        error: Some(err.to_string()),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    use crate::backend::ShotBackend;
    use crate::model::{
        HeadlessOutputInfo, LayerSnapshot, MouseButton, Rect, Resolution, ShotError, WindowSnapshot,
    };

    pub struct FakeBackend {
        pub active_jobs: AtomicUsize,
        pub peak_parallel: AtomicUsize,
        pub next_ws: AtomicUsize,
        pub fail_on_capture: Mutex<HashMap<String, bool>>,
        pub never_map_ws: Mutex<HashMap<i32, bool>>,
        pub never_map_app: Mutex<HashMap<String, bool>>,
        pub killed: Mutex<Vec<u32>>,
        pub removed_outputs: Mutex<Vec<String>>,
        pub captured_modes: Mutex<Vec<(String, String)>>,
        pub launched_sidecars: Mutex<Vec<(Vec<String>, BTreeMap<String, String>)>>,
        pub sent_keys: Mutex<Vec<(String, String, String)>>,
        pub pointer_events: Mutex<Vec<String>>,
        pub layers: Mutex<Vec<LayerSnapshot>>,
        pub work_delay: Duration,
    }

    impl FakeBackend {
        pub fn new(work_delay: Duration) -> Self {
            Self {
                active_jobs: AtomicUsize::new(0),
                peak_parallel: AtomicUsize::new(0),
                next_ws: AtomicUsize::new(100),
                fail_on_capture: Mutex::new(HashMap::new()),
                never_map_ws: Mutex::new(HashMap::new()),
                never_map_app: Mutex::new(HashMap::new()),
                killed: Mutex::new(Vec::new()),
                removed_outputs: Mutex::new(Vec::new()),
                captured_modes: Mutex::new(Vec::new()),
                launched_sidecars: Mutex::new(Vec::new()),
                sent_keys: Mutex::new(Vec::new()),
                pointer_events: Mutex::new(Vec::new()),
                layers: Mutex::new(Vec::new()),
                work_delay,
            }
        }
    }

    impl ShotBackend for FakeBackend {
        fn create_output(
            &self,
            output_name: &str,
            resolution: Option<Resolution>,
        ) -> Result<HeadlessOutputInfo, ShotError> {
            let cur = self.active_jobs.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_parallel.fetch_max(cur, Ordering::SeqCst);
            let ws = self.next_ws.fetch_add(1, Ordering::SeqCst) as i32;
            let res = resolution.unwrap_or(Resolution {
                width: 1920,
                height: 1080,
            });
            Ok(HeadlessOutputInfo {
                name: output_name.to_string(),
                workspace_id: ws,
                rect: Rect {
                    x: ws * 2000,
                    y: 0,
                    width: res.width,
                    height: res.height,
                },
                scale: 1.0,
            })
        }

        fn launch_app(
            &self,
            workspace_id: i32,
            command: &[String],
            _env: &BTreeMap<String, String>,
            _pid_file: &Path,
        ) -> Result<u32, ShotError> {
            if let Some(cmd) = command.first() {
                if self
                    .never_map_app
                    .lock()
                    .unwrap()
                    .get(cmd)
                    .copied()
                    .unwrap_or(false)
                {
                    self.never_map_ws.lock().unwrap().insert(workspace_id, true);
                }
            }
            thread::sleep(self.work_delay);
            Ok(workspace_id as u32 + 1000)
        }

        fn launch_sidecar(
            &self,
            command: &[String],
            env: &BTreeMap<String, String>,
            _log_file: &Path,
        ) -> Result<u32, ShotError> {
            let mut guard = self.launched_sidecars.lock().unwrap();
            let pid = 5000 + guard.len() as u32;
            guard.push((command.to_vec(), env.clone()));
            Ok(pid)
        }

        fn list_clients(&self) -> Result<Vec<WindowSnapshot>, ShotError> {
            let blocked = self.never_map_ws.lock().unwrap();
            let max_ws = self.next_ws.load(Ordering::SeqCst) as i32;
            let mut out = Vec::new();
            for ws in 100..max_ws {
                if blocked.get(&ws).copied().unwrap_or(false) {
                    continue;
                }
                out.push(WindowSnapshot {
                    address: format!("0x{ws:x}"),
                    pid: (ws + 1000) as u32,
                    workspace_id: ws,
                    rect: Rect {
                        x: ws * 2000 + 20,
                        y: 30,
                        width: 640,
                        height: 480,
                    },
                    mapped: true,
                    hidden: false,
                });
            }
            Ok(out)
        }

        fn list_layers(&self) -> Result<Vec<LayerSnapshot>, ShotError> {
            Ok(self.layers.lock().unwrap().clone())
        }

        fn is_descendant_of(&self, candidate_pid: u32, ancestor_pid: u32) -> bool {
            candidate_pid == ancestor_pid
        }

        fn send_key(&self, window_address: &str, mods: &str, key: &str) -> Result<(), ShotError> {
            self.sent_keys.lock().unwrap().push((
                window_address.to_string(),
                mods.to_string(),
                key.to_string(),
            ));
            Ok(())
        }

        fn move_pointer(&self, abs_x: i32, abs_y: i32) -> Result<(), ShotError> {
            self.pointer_events
                .lock()
                .unwrap()
                .push(format!("move:{abs_x},{abs_y}"));
            Ok(())
        }

        fn click_pointer(
            &self,
            abs_x: i32,
            abs_y: i32,
            button: MouseButton,
            double: bool,
        ) -> Result<(), ShotError> {
            self.pointer_events.lock().unwrap().push(format!(
                "click:{abs_x},{abs_y}:{button:?}:{double}"
            ));
            Ok(())
        }

        fn scroll_pointer(
            &self,
            abs_pos: Option<(i32, i32)>,
            dx: i32,
            dy: i32,
        ) -> Result<(), ShotError> {
            self.pointer_events
                .lock()
                .unwrap()
                .push(format!("scroll:{abs_pos:?}:{dx},{dy}"));
            Ok(())
        }

        fn capture_output(&self, output_name: &str, dest: &Path) -> Result<(), ShotError> {
            if self
                .fail_on_capture
                .lock()
                .unwrap()
                .get(dest.file_name().unwrap().to_str().unwrap())
                .copied()
                .unwrap_or(false)
            {
                return Err(ShotError::Capture("injected capture failure".to_string()));
            }
            self.captured_modes
                .lock()
                .unwrap()
                .push(("output".to_string(), output_name.to_string()));
            Ok(())
        }

        fn capture_region(&self, rect: Rect, _dest: &Path) -> Result<(), ShotError> {
            self.captured_modes
                .lock()
                .unwrap()
                .push(("window".to_string(), rect.to_grim_geometry()));
            Ok(())
        }

        fn kill_pid(&self, pid: u32) {
            self.killed.lock().unwrap().push(pid);
        }

        fn remove_output(&self, output_name: &str) {
            self.removed_outputs
                .lock()
                .unwrap()
                .push(output_name.to_string());
            self.active_jobs.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::FakeBackend;
    use super::*;
    use crate::model::MouseButton;

    fn make_job(id: usize, name: &str, crop: CropMode, timeout_ms: u64) -> JobSpec {
        JobSpec {
            id,
            name: name.to_string(),
            command: vec!["dummy".to_string()],
            sidecar: None,
            sidecar_delay_ms: 0,
            isolate_xdg: false,
            output_path: PathBuf::from(format!("/tmp/fake/{name}.png")),
            out_dir: PathBuf::from("/tmp/fake"),
            crop,
            settle_ms: 20,
            timeout_ms,
            resolution: None,
            env: BTreeMap::new(),
            sidecar_env: BTreeMap::new(),
            steps: Vec::new(),
        }
    }

    #[test]
    fn runs_jobs_in_parallel_respecting_concurrency_limit_and_cleans_up() {
        let backend = FakeBackend::new(Duration::from_millis(80));
        let jobs = vec![
            make_job(0, "app-a", CropMode::Output, 1000),
            make_job(1, "app-b", CropMode::Window, 1000),
            make_job(2, "app-c", CropMode::Output, 1000),
            make_job(3, "app-d", CropMode::Window, 1000),
        ];
        let reports = run_jobs(
            &backend,
            jobs,
            2,
            PathBuf::from("/tmp/waytrans-shot-test-1"),
            Arc::new(AtomicBool::new(false)),
        );

        assert_eq!(reports.len(), 4);
        assert!(reports.iter().all(|r| r.status == JobStatus::Ok));
        assert_eq!(
            reports.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["app-a", "app-b", "app-c", "app-d"]
        );
        assert_eq!(backend.peak_parallel.load(Ordering::SeqCst), 2);
        assert_eq!(backend.killed.lock().unwrap().len(), 4);
        assert_eq!(backend.removed_outputs.lock().unwrap().len(), 4);
    }

    #[test]
    fn cleans_up_slot_on_timeout_and_capture_failure_without_blocking_peers() {
        let backend = FakeBackend::new(Duration::from_millis(10));
        backend
            .never_map_app
            .lock()
            .unwrap()
            .insert("app-timeout".to_string(), true);
        backend
            .fail_on_capture
            .lock()
            .unwrap()
            .insert("app-fail.png".to_string(), true);

        let mut timeout_job = make_job(0, "app-timeout", CropMode::Output, 120);
        timeout_job.command = vec!["app-timeout".to_string()];
        let jobs = vec![
            timeout_job,
            make_job(1, "app-fail", CropMode::Output, 1000),
            make_job(2, "app-ok", CropMode::Window, 1000),
        ];

        let reports = run_jobs(
            &backend,
            jobs,
            3,
            PathBuf::from("/tmp/waytrans-shot-test-2"),
            Arc::new(AtomicBool::new(false)),
        );

        assert_eq!(reports[0].status, JobStatus::Failed);
        assert!(reports[0].error.as_deref().unwrap().contains("timed out"));
        assert_eq!(reports[1].status, JobStatus::Failed);
        assert!(reports[1]
            .error
            .as_deref()
            .unwrap()
            .contains("injected capture failure"));
        assert_eq!(reports[2].status, JobStatus::Ok);
        assert_eq!(backend.killed.lock().unwrap().len(), 3);
        assert_eq!(backend.removed_outputs.lock().unwrap().len(), 3);
    }

    #[test]
    fn launches_sidecar_with_isolated_xdg_and_executes_key_pointer_and_shot_steps() {
        let backend = FakeBackend::new(Duration::from_millis(10));
        let mut job = make_job(0, "vn-game", CropMode::Output, 1000);
        job.sidecar = Some(vec![
            "waytrans".to_string(),
            "--live".to_string(),
            "--tag".to_string(),
            "{output}:{address}".to_string(),
        ]);
        job.isolate_xdg = true;
        job.steps = vec![
            ActionStep::Shot {
                output: Some(PathBuf::from("frame-1.png")),
                crop: Some(CropMode::Output),
            },
            ActionStep::Click {
                x: 500.0,
                y: 500.0,
                button: MouseButton::Left,
                norm: true,
                double: false,
            },
            ActionStep::Scroll {
                x: Some(100.0),
                y: Some(100.0),
                norm: false,
                dx: 0,
                dy: -2,
            },
            ActionStep::Key {
                key: "Return".to_string(),
                mods: String::new(),
                repeat: 2,
                delay_ms: 5,
            },
            ActionStep::Shot {
                output: Some(PathBuf::from("frame-2.png")),
                crop: Some(CropMode::Window),
            },
        ];

        let reports = run_jobs(
            &backend,
            vec![job],
            1,
            PathBuf::from("/tmp/waytrans-shot-test-3"),
            Arc::new(AtomicBool::new(false)),
        );

        assert_eq!(reports[0].status, JobStatus::Ok);
        assert_eq!(
            reports[0].screenshots,
            vec![
                PathBuf::from("/tmp/fake/frame-1.png"),
                PathBuf::from("/tmp/fake/frame-2.png"),
            ]
        );

        let ptr = backend.pointer_events.lock().unwrap();
        assert_eq!(ptr.len(), 2);
        assert!(ptr[0].starts_with("click:200340,270:Left:false"));
        assert!(ptr[1].starts_with("scroll:Some((200120, 130)):0,-2"));

        let sidecars = backend.launched_sidecars.lock().unwrap();
        assert_eq!(sidecars.len(), 1);
        assert!(sidecars[0].0[3].contains(":0x64"));
        assert!(sidecars[0].1.contains_key("XDG_CACHE_HOME"));

        let keys = backend.sent_keys.lock().unwrap();
        assert_eq!(keys.len(), 2);

        let killed = backend.killed.lock().unwrap();
        assert_eq!(killed.len(), 2);
        assert_eq!(killed[0], 5000);
    }
}
