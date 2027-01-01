use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ShotError {
    #[error("invalid job specification: {0}")]
    InvalidSpec(String),
    #[error("compositor error: {0}")]
    Compositor(String),
    #[error("capture error: {0}")]
    Capture(String),
    #[error("session error: {0}")]
    Session(String),
    #[error("timed out waiting for window after {0} ms")]
    Timeout(u64),
    #[error("cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CropMode {
    #[default]
    Output,
    Window,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub fn parse(raw: &str) -> Result<Self, ShotError> {
        let (w_str, h_str) = raw
            .split_once('x')
            .or_else(|| raw.split_once('X'))
            .ok_or_else(|| {
                ShotError::InvalidSpec(format!(
                    "resolution '{raw}' must be formatted as WIDTHxHEIGHT"
                ))
            })?;
        let width: u32 = w_str
            .parse()
            .map_err(|_| ShotError::InvalidSpec(format!("invalid resolution width '{w_str}'")))?;
        let height: u32 = h_str
            .parse()
            .map_err(|_| ShotError::InvalidSpec(format!("invalid resolution height '{h_str}'")))?;
        if width == 0 || height == 0 {
            return Err(ShotError::InvalidSpec(
                "resolution width and height must be greater than 0".to_string(),
            ));
        }
        Ok(Self { width, height })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn linux_code(&self) -> u32 {
        match self {
            Self::Left => 272,
            Self::Right => 273,
            Self::Middle => 274,
        }
    }
}

pub fn normalize_key(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "enter" | "return" => "Return".to_string(),
        "esc" | "escape" => "Escape".to_string(),
        "tab" => "Tab".to_string(),
        "space" => "space".to_string(),
        "backspace" => "BackSpace".to_string(),
        "delete" | "del" => "Delete".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "pageup" | "page_up" => "Page_Up".to_string(),
        "pagedown" | "page_down" => "Page_Down".to_string(),
        _ => trimmed.to_string(),
    }
}

pub fn normalize_mods(raw: &str) -> String {
    let tokens: Vec<&str> = raw
        .split(|c: char| c.is_whitespace() || c == '+' || c == ',')
        .filter(|s| !s.is_empty())
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "win" | "super" | "logo" => "SUPER",
            "ctrl" | "control" => "CTRL",
            "alt" | "opt" | "option" => "ALT",
            "shift" => "SHIFT",
            _ => part,
        })
        .collect();
    tokens.join(" ")
}

impl Rect {
    pub fn to_grim_geometry(&self) -> String {
        format!("{},{} {}x{}", self.x, self.y, self.width, self.height)
    }

    pub fn resolve_point(&self, x: f64, y: f64, norm: bool) -> (i32, i32) {
        if norm {
            let cx = x.clamp(0.0, 999.0);
            let cy = y.clamp(0.0, 999.0);
            let dx = ((cx / 999.0) * (self.width.saturating_sub(1) as f64)).round() as i32;
            let dy = ((cy / 999.0) * (self.height.saturating_sub(1) as f64)).round() as i32;
            (self.x + dx, self.y + dy)
        } else {
            (self.x + x.round() as i32, self.y + y.round() as i32)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum ActionStep {
    Key {
        key: String,
        #[serde(default)]
        mods: String,
        #[serde(default = "default_repeat")]
        repeat: u32,
        #[serde(default = "default_key_delay_ms")]
        delay_ms: u64,
    },
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        button: MouseButton,
        #[serde(default)]
        norm: bool,
        #[serde(default)]
        double: bool,
    },
    Move {
        x: f64,
        y: f64,
        #[serde(default)]
        norm: bool,
    },
    Scroll {
        x: Option<f64>,
        y: Option<f64>,
        #[serde(default)]
        norm: bool,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    Wait {
        ms: u64,
    },
    Shot {
        output: Option<PathBuf>,
        crop: Option<CropMode>,
    },
}

fn default_repeat() -> u32 {
    1
}

fn default_key_delay_ms() -> u64 {
    120
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateContext {
    pub output_name: String,
    pub workspace_id: i32,
    pub window_address: String,
    pub window_rect: Rect,
    pub xdg_cache: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_state: PathBuf,
}

impl TemplateContext {
    pub fn expand(&self, input: &str) -> String {
        input
            .replace("{output}", &self.output_name)
            .replace("{workspace}", &self.workspace_id.to_string())
            .replace("{address}", &self.window_address)
            .replace("{x}", &self.window_rect.x.to_string())
            .replace("{y}", &self.window_rect.y.to_string())
            .replace("{width}", &self.window_rect.width.to_string())
            .replace("{height}", &self.window_rect.height.to_string())
            .replace("{window_geom}", &self.window_rect.to_grim_geometry())
            .replace("{xdg_cache}", &self.xdg_cache.to_string_lossy())
            .replace("{xdg_config}", &self.xdg_config.to_string_lossy())
            .replace("{xdg_state}", &self.xdg_state.to_string_lossy())
    }

    pub fn expand_command(&self, cmd: &[String]) -> Vec<String> {
        cmd.iter().map(|part| self.expand(part)).collect()
    }

    pub fn expand_env(&self, env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        env.iter()
            .map(|(k, v)| (k.clone(), self.expand(v)))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobSpec {
    pub id: usize,
    pub name: String,
    pub command: Vec<String>,
    pub sidecar: Option<Vec<String>>,
    pub sidecar_delay_ms: u64,
    pub isolate_xdg: bool,
    pub output_path: PathBuf,
    pub out_dir: PathBuf,
    pub crop: CropMode,
    pub settle_ms: u64,
    pub timeout_ms: u64,
    pub resolution: Option<Resolution>,
    pub env: BTreeMap<String, String>,
    pub sidecar_env: BTreeMap<String, String>,
    pub steps: Vec<ActionStep>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestEntry {
    pub name: Option<String>,
    pub command: Vec<String>,
    pub sidecar: Option<Vec<String>>,
    pub sidecar_delay_ms: Option<u64>,
    pub isolate_xdg: Option<bool>,
    pub output: Option<PathBuf>,
    pub crop: Option<CropMode>,
    pub settle_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub resolution: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub sidecar_env: BTreeMap<String, String>,
    #[serde(default)]
    pub steps: Vec<ActionStep>,
}

#[derive(Debug, Clone)]
pub struct RunDefaults {
    pub out_dir: PathBuf,
    pub crop: CropMode,
    pub settle_ms: u64,
    pub timeout_ms: u64,
    pub resolution: Option<Resolution>,
    pub sidecar: Option<Vec<String>>,
    pub sidecar_delay_ms: u64,
    pub isolate_xdg: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Ok,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerSnapshot {
    pub output_name: String,
    pub level: String,
    pub namespace: String,
    pub rect: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobReport {
    pub name: String,
    pub status: JobStatus,
    pub output_path: PathBuf,
    pub screenshots: Vec<PathBuf>,
    pub output_name: Option<String>,
    pub window_address: Option<String>,
    pub window_geometry: Option<Rect>,
    pub layers: Vec<LayerSnapshot>,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    pub name: String,
    pub output_name: String,
    pub workspace_id: i32,
    pub app_pid: u32,
    pub sidecar_pid: Option<u32>,
    pub window_address: String,
    pub window_geometry: Rect,
    pub xdg_dir: PathBuf,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeadlessOutputInfo {
    pub name: String,
    pub workspace_id: i32,
    pub rect: Rect,
    pub scale: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub address: String,
    pub pid: u32,
    pub workspace_id: i32,
    pub rect: Rect,
    pub mapped: bool,
    pub hidden: bool,
}

#[derive(Deserialize)]
struct RawWorkspaceRef {
    #[serde(default = "default_special_workspace_id")]
    id: i32,
}

fn default_special_workspace_id() -> i32 {
    -1
}

#[derive(Deserialize)]
struct RawMonitor {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    #[serde(default = "default_scale")]
    scale: f64,
    #[serde(rename = "activeWorkspace")]
    active_workspace: RawWorkspaceRef,
}

fn default_scale() -> f64 {
    1.0
}

#[derive(Deserialize)]
struct RawClient {
    address: String,
    pid: i64,
    at: [i32; 2],
    size: [i32; 2],
    workspace: RawWorkspaceRef,
    mapped: bool,
    hidden: bool,
}

#[derive(Deserialize)]
struct RawLayerMonitor {
    levels: BTreeMap<String, Vec<RawLayerSurface>>,
}

#[derive(Deserialize)]
struct RawLayerSurface {
    namespace: String,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

pub fn parse_monitors_json(raw: &str) -> Result<Vec<HeadlessOutputInfo>, ShotError> {
    let monitors: Vec<RawMonitor> = serde_json::from_str(raw).map_err(|e| {
        ShotError::Compositor(format!("failed to parse hyprctl monitors JSON: {e}"))
    })?;
    Ok(monitors
        .into_iter()
        .map(|m| HeadlessOutputInfo {
            name: m.name,
            workspace_id: m.active_workspace.id,
            rect: Rect {
                x: m.x,
                y: m.y,
                width: m.width,
                height: m.height,
            },
            scale: if m.scale > 0.0 { m.scale } else { 1.0 },
        })
        .collect())
}

pub fn parse_layers_json(raw: &str) -> Result<Vec<LayerSnapshot>, ShotError> {
    let by_monitor: BTreeMap<String, RawLayerMonitor> = serde_json::from_str(raw).map_err(|e| {
        ShotError::Compositor(format!("failed to parse hyprctl layers JSON: {e}"))
    })?;
    let mut out = Vec::new();
    for (output_name, monitor) in by_monitor {
        for (level, surfaces) in monitor.levels {
            for s in surfaces {
                out.push(LayerSnapshot {
                    output_name: output_name.clone(),
                    level: level.clone(),
                    namespace: s.namespace,
                    rect: Rect {
                        x: s.x,
                        y: s.y,
                        width: s.w,
                        height: s.h,
                    },
                });
            }
        }
    }
    Ok(out)
}

pub fn parse_clients_json(raw: &str) -> Result<Vec<WindowSnapshot>, ShotError> {
    let clients: Vec<RawClient> = serde_json::from_str(raw).map_err(|e| {
        ShotError::Compositor(format!("failed to parse hyprctl clients JSON: {e}"))
    })?;
    Ok(clients
        .into_iter()
        .filter(|c| c.pid > 0 && c.size[0] > 0 && c.size[1] > 0)
        .map(|c| WindowSnapshot {
            address: c.address,
            pid: c.pid as u32,
            workspace_id: c.workspace.id,
            rect: Rect {
                x: c.at[0],
                y: c.at[1],
                width: c.size[0] as u32,
                height: c.size[1] as u32,
            },
            mapped: c.mapped,
            hidden: c.hidden,
        })
        .collect())
}

pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-').to_string();
    if trimmed.is_empty() {
        "app".to_string()
    } else {
        trimmed
    }
}

pub fn shell_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    if arg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b'@'))
    {
        return arg.to_string();
    }
    let escaped = arg.replace('\'', "'\\''");
    format!("'{escaped}'")
}

pub fn split_command_line(input: &str) -> Result<Vec<String>, ShotError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut token_started = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            token_started = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            token_started = true;
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escaped = true,
                _ => current.push(ch),
            }
            token_started = true;
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                token_started = true;
            }
            '"' => {
                in_double = true;
                token_started = true;
            }
            '\\' => {
                escaped = true;
                token_started = true;
            }
            c if c.is_whitespace() => {
                if token_started {
                    tokens.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            _ => {
                current.push(ch);
                token_started = true;
            }
        }
    }

    if escaped || in_single || in_double {
        return Err(ShotError::InvalidSpec(format!(
            "unterminated quote or escape in command: {input}"
        )));
    }
    if token_started {
        tokens.push(current);
    }
    if tokens.is_empty() {
        return Err(ShotError::InvalidSpec("empty app command".to_string()));
    }
    Ok(tokens)
}

pub fn build_jobs_from_cli(
    raw_apps: &[String],
    defaults: &RunDefaults,
) -> Result<Vec<JobSpec>, ShotError> {
    build_jobs(None, raw_apps, defaults)
}

pub fn build_jobs_from_manifest(
    json_text: &str,
    defaults: &RunDefaults,
) -> Result<Vec<JobSpec>, ShotError> {
    build_jobs(Some(json_text), &[], defaults)
}

pub fn build_jobs(
    manifest_json: Option<&str>,
    raw_apps: &[String],
    defaults: &RunDefaults,
) -> Result<Vec<JobSpec>, ShotError> {
    let mut entries = Vec::new();
    if let Some(json_text) = manifest_json {
        let parsed: Vec<ManifestEntry> = serde_json::from_str(json_text)
            .map_err(|e| ShotError::InvalidSpec(format!("invalid manifest JSON: {e}")))?;
        entries.extend(parsed);
    }
    for raw in raw_apps {
        let command = split_command_line(raw)?;
        entries.push(ManifestEntry {
            name: None,
            command,
            sidecar: None,
            sidecar_delay_ms: None,
            isolate_xdg: None,
            output: None,
            crop: None,
            settle_ms: None,
            timeout_ms: None,
            resolution: None,
            env: BTreeMap::new(),
            sidecar_env: BTreeMap::new(),
            steps: Vec::new(),
        });
    }
    resolve_entries(entries, defaults)
}

fn resolve_entries(
    entries: Vec<ManifestEntry>,
    defaults: &RunDefaults,
) -> Result<Vec<JobSpec>, ShotError> {
    if entries.is_empty() {
        return Err(ShotError::InvalidSpec(
            "provide at least one --app or --manifest entry".to_string(),
        ));
    }

    let mut used_names = HashSet::new();
    let mut jobs = Vec::with_capacity(entries.len());

    for (id, entry) in entries.into_iter().enumerate() {
        if entry.command.is_empty() || entry.command[0].trim().is_empty() {
            return Err(ShotError::InvalidSpec(format!(
                "job {id} has an empty command"
            )));
        }

        let sidecar = match entry.sidecar.or_else(|| defaults.sidecar.clone()) {
            Some(cmd) if !cmd.is_empty() => {
                if cmd[0].trim().is_empty() {
                    return Err(ShotError::InvalidSpec(format!(
                        "job {id} has an empty sidecar command"
                    )));
                }
                Some(cmd)
            }
            Some(_) => {
                return Err(ShotError::InvalidSpec(format!(
                    "job {id} has an empty sidecar command"
                )));
            }
            None => None,
        };

        let base_name = match entry.name {
            Some(ref explicit) if !explicit.trim().is_empty() => sanitize_slug(explicit),
            _ => {
                let bin_name = Path::new(&entry.command[0])
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("app");
                sanitize_slug(bin_name)
            }
        };

        let mut name = base_name.clone();
        let mut suffix = 2usize;
        while !used_names.insert(name.clone()) {
            name = format!("{base_name}-{suffix}");
            suffix += 1;
        }

        let output_path = match entry.output {
            Some(p) if p.is_absolute() => p,
            Some(p) => defaults.out_dir.join(p),
            None => defaults.out_dir.join(format!("{name}.png")),
        };

        let resolution = match entry.resolution {
            Some(ref r) => Some(Resolution::parse(r)?),
            None => defaults.resolution,
        };

        let timeout_ms = entry.timeout_ms.unwrap_or(defaults.timeout_ms);
        if timeout_ms == 0 {
            return Err(ShotError::InvalidSpec(format!(
                "job '{name}' timeout_ms must be greater than 0"
            )));
        }

        let isolate_xdg = entry
            .isolate_xdg
            .unwrap_or_else(|| defaults.isolate_xdg || sidecar.is_some());

        jobs.push(JobSpec {
            id,
            name,
            command: entry.command,
            sidecar,
            sidecar_delay_ms: entry.sidecar_delay_ms.unwrap_or(defaults.sidecar_delay_ms),
            isolate_xdg,
            output_path,
            out_dir: defaults.out_dir.clone(),
            crop: entry.crop.unwrap_or(defaults.crop),
            settle_ms: entry.settle_ms.unwrap_or(defaults.settle_ms),
            timeout_ms,
            resolution,
            env: entry.env,
            sidecar_env: entry.sidecar_env,
            steps: entry.steps,
        });
    }

    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> RunDefaults {
        RunDefaults {
            out_dir: PathBuf::from("/tmp/shots"),
            crop: CropMode::Output,
            settle_ms: 400,
            timeout_ms: 5000,
            resolution: None,
            sidecar: None,
            sidecar_delay_ms: 500,
            isolate_xdg: false,
        }
    }

    #[test]
    fn splits_quoted_shell_commands() {
        let cmd =
            split_command_line("kitty --title 'hello world' sh -c \"echo a && sleep 2\"").unwrap();
        assert_eq!(
            cmd,
            vec!["kitty", "--title", "hello world", "sh", "-c", "echo a && sleep 2"]
        );
    }

    #[test]
    fn rejects_unterminated_quotes() {
        assert!(split_command_line("kitty --title 'unterminated").is_err());
    }

    #[test]
    fn deduplicates_cli_job_names_and_paths() {
        let jobs = build_jobs_from_cli(
            &[
                "kitty --title one".to_string(),
                "kitty --title two".to_string(),
            ],
            &defaults(),
        )
        .unwrap();
        assert_eq!(jobs[0].name, "kitty");
        assert_eq!(jobs[0].output_path, PathBuf::from("/tmp/shots/kitty.png"));
        assert_eq!(jobs[1].name, "kitty-2");
        assert_eq!(jobs[1].output_path, PathBuf::from("/tmp/shots/kitty-2.png"));
    }

    #[test]
    fn parses_manifest_with_sidecar_and_steps() {
        let raw = r#"[
            {
                "name": "VN Live",
                "command": ["python3", "vn.py"],
                "sidecar": ["waytrans", "--live", "--no-tray"],
                "crop": "output",
                "steps": [
                    {"action": "shot", "output": "frame1.png"},
                    {"action": "key", "key": "Return", "repeat": 2, "delay_ms": 50},
                    {"action": "wait", "ms": 200},
                    {"action": "shot", "output": "frame2.png", "crop": "window"}
                ]
            }
        ]"#;
        let jobs = build_jobs_from_manifest(raw, &defaults()).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "vn-live");
        assert!(jobs[0].isolate_xdg);
        assert_eq!(jobs[0].sidecar.as_ref().unwrap().len(), 3);
        assert_eq!(jobs[0].steps.len(), 4);
    }

    #[test]
    fn expands_template_placeholders() {
        let ctx = TemplateContext {
            output_name: "wtshot-1-0".to_string(),
            workspace_id: 7,
            window_address: "0xabc".to_string(),
            window_rect: Rect {
                x: 1920,
                y: 10,
                width: 800,
                height: 600,
            },
            xdg_cache: PathBuf::from("/tmp/j0/cache"),
            xdg_config: PathBuf::from("/tmp/j0/config"),
            xdg_state: PathBuf::from("/tmp/j0/state"),
        };
        assert_eq!(
            ctx.expand("--out={output} --geom={window_geom} --ws={workspace} --addr={address}"),
            "--out=wtshot-1-0 --geom=1920,10 800x600 --ws=7 --addr=0xabc"
        );
    }

    #[test]
    fn parses_hyprctl_monitors_and_clients() {
        let monitors = parse_monitors_json(
            r#"[{"name":"wtshot-1-0","x":1920,"y":0,"width":1920,"height":1080,"activeWorkspace":{"id":7}}]"#,
        )
        .unwrap();
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].workspace_id, 7);

        let clients = parse_clients_json(
            r#"[{"address":"0xabc","pid":4242,"at":[1920,0],"size":[800,600],"workspace":{"id":7},"mapped":true,"hidden":false}]"#,
        )
        .unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].rect.to_grim_geometry(), "1920,0 800x600");
    }

    #[test]
    fn parses_clients_when_another_client_is_on_special_workspace_without_id() {
        let clients = parse_clients_json(
            r#"[
                {"address":"0xabc","pid":4242,"at":[1920,0],"size":[800,600],"workspace":{"id":7},"mapped":true,"hidden":false},
                {"address":"0xdef","pid":175389,"at":[32,72],"size":[920,976],"workspace":{"address":"special:special","type":"special","name":"special:special"},"mapped":true,"hidden":false}
            ]"#,
        )
        .unwrap();
        assert_eq!(clients.len(), 2);
        assert_eq!(clients[0].workspace_id, 7);
        assert_eq!(clients[1].workspace_id, -1);
    }
}
