use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::backend::ShotBackend;
use crate::model::{
    sanitize_slug, CropMode, LayerSnapshot, MouseButton, Resolution, SessionState, ShotError,
    TemplateContext,
};
use crate::runner::{
    capture_with_mode, create_xdg_dirs, inject_xdg_env, resolve_live_rect, wait_for_window,
};

pub struct SessionStartConfig {
    pub name: String,
    pub command: Vec<String>,
    pub sidecar: Option<Vec<String>>,
    pub sidecar_delay_ms: u64,
    pub isolate_xdg: bool,
    pub settle_ms: u64,
    pub timeout_ms: u64,
    pub resolution: Option<Resolution>,
    pub env: BTreeMap<String, String>,
    pub sidecar_env: BTreeMap<String, String>,
}

pub fn default_sessions_dir() -> PathBuf {
    std::env::temp_dir().join("waytrans-shot-sessions")
}

fn state_file_path(sessions_dir: &Path, slug: &str) -> PathBuf {
    sessions_dir.join(format!("{slug}.json"))
}

fn session_scratch_dir(sessions_dir: &Path, slug: &str) -> PathBuf {
    sessions_dir.join(format!("{slug}.d"))
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn save_state_atomic(path: &Path, state: &SessionState) -> Result<(), ShotError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let raw = serde_json::to_string_pretty(state)
        .map_err(|e| ShotError::Session(format!("failed to serialize session state: {e}")))?;
    fs::write(&tmp, raw)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load_session(sessions_dir: &Path, raw_name: &str) -> Result<SessionState, ShotError> {
    let slug = sanitize_slug(raw_name);
    let path = state_file_path(sessions_dir, &slug);
    if !path.exists() {
        return Err(ShotError::Session(format!(
            "session '{slug}' not found in {}",
            sessions_dir.display()
        )));
    }
    let raw = fs::read_to_string(&path)?;
    serde_json::from_str(&raw)
        .map_err(|e| ShotError::Session(format!("corrupt session file {}: {e}", path.display())))
}

pub fn list_sessions(sessions_dir: &Path) -> Result<Vec<SessionState>, ShotError> {
    if !sessions_dir.exists() {
        return Ok(Vec::new());
    }
    let mut sessions = Vec::new();
    for entry in fs::read_dir(sessions_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(state) = serde_json::from_str::<SessionState>(&raw) {
                sessions.push(state);
            }
        }
    }
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(sessions)
}

pub fn start_session<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
    cfg: SessionStartConfig,
) -> Result<SessionState, ShotError> {
    if cfg.command.is_empty() || cfg.command[0].trim().is_empty() {
        return Err(ShotError::InvalidSpec("empty app command".to_string()));
    }

    let slug = sanitize_slug(&cfg.name);
    let state_path = state_file_path(sessions_dir, &slug);
    if state_path.exists() {
        return Err(ShotError::Session(format!(
            "session '{slug}' already exists; stop it first or choose another name"
        )));
    }

    let scratch = session_scratch_dir(sessions_dir, &slug);
    let xdg_root = scratch.join("xdg");
    let xdg = create_xdg_dirs(&xdg_root)?;
    let output_name = format!("wtsess-{slug}");
    let output_info = backend.create_output(&output_name, cfg.resolution)?;

    let mut app_pid: Option<u32> = None;
    let mut sidecar_pid: Option<u32> = None;

    let setup_result: Result<SessionState, ShotError> = (|| {
        let pid_file = scratch.join("app.pid");
        let mut app_env = cfg.env.clone();
        if cfg.isolate_xdg {
            inject_xdg_env(&mut app_env, &xdg);
        }
        let pid = backend.launch_app(output_info.workspace_id, &cfg.command, &app_env, &pid_file)?;
        app_pid = Some(pid);

        let cancel = AtomicBool::new(false);
        let window = wait_for_window(
            backend,
            output_info.workspace_id,
            pid,
            Duration::from_millis(cfg.timeout_ms),
            &cancel,
        )?;

        if let Some(ref sidecar_cmd) = cfg.sidecar {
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
            let mut expanded_env = ctx.expand_env(&cfg.sidecar_env);
            if cfg.isolate_xdg {
                inject_xdg_env(&mut expanded_env, &xdg);
            }
            let log_file = scratch.join("sidecar.log");
            let sc_pid = backend.launch_sidecar(&expanded_cmd, &expanded_env, &log_file)?;
            sidecar_pid = Some(sc_pid);
            if cfg.sidecar_delay_ms > 0 {
                thread::sleep(Duration::from_millis(cfg.sidecar_delay_ms));
            }
        }

        if cfg.settle_ms > 0 {
            thread::sleep(Duration::from_millis(cfg.settle_ms));
        }

        let state = SessionState {
            name: slug.clone(),
            output_name: output_info.name.clone(),
            workspace_id: output_info.workspace_id,
            app_pid: pid,
            sidecar_pid,
            window_address: window.address,
            window_geometry: window.rect,
            xdg_dir: xdg_root,
            created_at_ms: now_epoch_ms(),
        };
        save_state_atomic(&state_path, &state)?;
        Ok(state)
    })();

    if setup_result.is_err() {
        if let Some(pid) = sidecar_pid {
            backend.kill_pid(pid);
        }
        if let Some(pid) = app_pid {
            backend.kill_pid(pid);
        }
        backend.remove_output(&output_info.name);
        let _ = fs::remove_dir_all(&scratch);
    }

    setup_result
}

pub fn shot_session<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
    raw_name: &str,
    dest: &Path,
    crop: CropMode,
) -> Result<SessionState, ShotError> {
    let state = load_session(sessions_dir, raw_name)?;
    capture_with_mode(
        backend,
        crop,
        &state.output_name,
        &state.window_address,
        state.window_geometry,
        dest,
    )?;
    Ok(state)
}

pub fn key_session<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
    raw_name: &str,
    mods: &str,
    key: &str,
    repeat: u32,
    delay_ms: u64,
    hold_ms: u64,
) -> Result<SessionState, ShotError> {
    let state = load_session(sessions_dir, raw_name)?;
    let count = repeat.max(1);
    for idx in 0..count {
        if hold_ms > 0 {
            backend.send_key_held(&state.window_address, mods, key, hold_ms)?;
        } else {
            backend.send_key(&state.window_address, mods, key)?;
        }
        if idx + 1 < count && delay_ms > 0 {
            thread::sleep(Duration::from_millis(delay_ms));
        }
    }
    Ok(state)
}

pub fn click_session<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
    raw_name: &str,
    x: f64,
    y: f64,
    norm: bool,
    button: MouseButton,
    double: bool,
) -> Result<(SessionState, i32, i32), ShotError> {
    let state = load_session(sessions_dir, raw_name)?;
    let live_rect = resolve_live_rect(backend, &state.window_address, state.window_geometry);
    let (abs_x, abs_y) = live_rect.resolve_point(x, y, norm);
    backend.click_pointer(abs_x, abs_y, button, double)?;
    Ok((state, abs_x, abs_y))
}

pub fn move_session<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
    raw_name: &str,
    x: f64,
    y: f64,
    norm: bool,
) -> Result<(SessionState, i32, i32), ShotError> {
    let state = load_session(sessions_dir, raw_name)?;
    let live_rect = resolve_live_rect(backend, &state.window_address, state.window_geometry);
    let (abs_x, abs_y) = live_rect.resolve_point(x, y, norm);
    backend.move_pointer(abs_x, abs_y)?;
    Ok((state, abs_x, abs_y))
}

pub fn scroll_session<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
    raw_name: &str,
    pos: Option<(f64, f64)>,
    norm: bool,
    dx: i32,
    dy: i32,
) -> Result<SessionState, ShotError> {
    let state = load_session(sessions_dir, raw_name)?;
    let abs_pos = pos.map(|(x, y)| {
        let live_rect = resolve_live_rect(backend, &state.window_address, state.window_geometry);
        live_rect.resolve_point(x, y, norm)
    });
    backend.scroll_pointer(abs_pos, dx, dy)?;
    Ok(state)
}

pub fn layers_session<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
    raw_name: &str,
) -> Result<Vec<LayerSnapshot>, ShotError> {
    let state = load_session(sessions_dir, raw_name)?;
    let layers = backend
        .list_layers()?
        .into_iter()
        .filter(|l| l.output_name == state.output_name)
        .collect();
    Ok(layers)
}

pub fn stop_session<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
    raw_name: &str,
) -> Result<SessionState, ShotError> {
    let slug = sanitize_slug(raw_name);
    let state = load_session(sessions_dir, &slug)?;
    if let Some(sc_pid) = state.sidecar_pid {
        backend.kill_pid(sc_pid);
    }
    backend.kill_pid(state.app_pid);
    backend.remove_output(&state.output_name);

    let _ = fs::remove_file(state_file_path(sessions_dir, &slug));
    let _ = fs::remove_dir_all(session_scratch_dir(sessions_dir, &slug));
    Ok(state)
}

pub fn stop_all_sessions<B: ShotBackend>(
    backend: &B,
    sessions_dir: &Path,
) -> Result<Vec<SessionState>, ShotError> {
    let sessions = list_sessions(sessions_dir)?;
    let mut stopped = Vec::with_capacity(sessions.len());
    for s in sessions {
        stopped.push(stop_session(backend, sessions_dir, &s.name)?);
    }
    Ok(stopped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Rect;
    use crate::runner::test_support::FakeBackend;

    #[test]
    fn session_lifecycle_start_key_click_layers_shot_stop() {
        let dir = std::env::temp_dir().join(format!("wt-sess-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let backend = FakeBackend::new(Duration::from_millis(5));
        backend.layers.lock().unwrap().push(LayerSnapshot {
            output_name: "wtsess-vn-alpha".to_string(),
            level: "overlay".to_string(),
            namespace: "waytrans-overlay".to_string(),
            rect: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        });

        let state = start_session(
            &backend,
            &dir,
            SessionStartConfig {
                name: "VN Alpha".to_string(),
                command: vec!["game".to_string()],
                sidecar: Some(vec!["waytrans".to_string(), "--live".to_string()]),
                sidecar_delay_ms: 0,
                isolate_xdg: true,
                settle_ms: 0,
                timeout_ms: 1000,
                resolution: None,
                env: BTreeMap::new(),
                sidecar_env: BTreeMap::new(),
            },
        )
        .unwrap();

        assert_eq!(state.name, "vn-alpha");
        assert_eq!(state.output_name, "wtsess-vn-alpha");
        assert!(state.sidecar_pid.is_some());

        key_session(&backend, &dir, "vn-alpha", "", "Return", 2, 0, 0).unwrap();
        assert_eq!(backend.sent_keys.lock().unwrap().len(), 2);

        click_session(
            &backend,
            &dir,
            "vn-alpha",
            500.0,
            500.0,
            true,
            MouseButton::Left,
            false,
        )
        .unwrap();
        assert_eq!(backend.pointer_events.lock().unwrap().len(), 1);

        let layers = layers_session(&backend, &dir, "vn-alpha").unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].namespace, "waytrans-overlay");

        shot_session(
            &backend,
            &dir,
            "vn-alpha",
            Path::new("/tmp/fake/s1.png"),
            CropMode::Output,
        )
        .unwrap();
        assert_eq!(backend.captured_modes.lock().unwrap().len(), 1);

        stop_session(&backend, &dir, "vn-alpha").unwrap();
        assert!(list_sessions(&dir).unwrap().is_empty());
        assert_eq!(backend.killed.lock().unwrap().len(), 2);
        assert_eq!(
            *backend.removed_outputs.lock().unwrap(),
            vec!["wtsess-vn-alpha".to_string()]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
