use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::model::{
    normalize_key, normalize_mods, parse_clients_json, parse_layers_json, parse_monitors_json,
    shell_quote, HeadlessOutputInfo, LayerSnapshot, MouseButton, Rect, Resolution, ShotError,
    WindowSnapshot,
};
use crate::pointer::{DesktopBounds, WlrVirtualPointer};

pub trait ShotBackend: Send + Sync {
    fn create_output(
        &self,
        output_name: &str,
        resolution: Option<Resolution>,
    ) -> Result<HeadlessOutputInfo, ShotError>;

    fn launch_app(
        &self,
        workspace_id: i32,
        command: &[String],
        env: &BTreeMap<String, String>,
        pid_file: &Path,
    ) -> Result<u32, ShotError>;

    fn launch_sidecar(
        &self,
        command: &[String],
        env: &BTreeMap<String, String>,
        log_file: &Path,
    ) -> Result<u32, ShotError>;

    fn list_clients(&self) -> Result<Vec<WindowSnapshot>, ShotError>;

    fn list_layers(&self) -> Result<Vec<LayerSnapshot>, ShotError>;

    fn is_descendant_of(&self, candidate_pid: u32, ancestor_pid: u32) -> bool;

    fn send_key(&self, window_address: &str, mods: &str, key: &str) -> Result<(), ShotError>;

    fn send_key_held(
        &self,
        window_address: &str,
        mods: &str,
        key: &str,
        _hold_ms: u64,
    ) -> Result<(), ShotError> {
        self.send_key(window_address, mods, key)
    }

    fn move_pointer(&self, abs_x: i32, abs_y: i32) -> Result<(), ShotError>;

    fn click_pointer(
        &self,
        abs_x: i32,
        abs_y: i32,
        button: MouseButton,
        double: bool,
    ) -> Result<(), ShotError>;

    fn scroll_pointer(
        &self,
        abs_pos: Option<(i32, i32)>,
        dx: i32,
        dy: i32,
    ) -> Result<(), ShotError>;

    fn capture_output(&self, output_name: &str, dest: &Path) -> Result<(), ShotError>;

    fn capture_region(&self, rect: Rect, dest: &Path) -> Result<(), ShotError>;

    fn kill_pid(&self, pid: u32);

    fn remove_output(&self, output_name: &str);
}

pub struct HyprlandBackend {
    layout_lock: RwLock<()>,
    pointer_lock: Mutex<()>,
}

impl HyprlandBackend {
    pub fn new() -> Result<Self, ShotError> {
        require_tool("hyprctl")?;
        require_tool("grim")?;
        Ok(Self {
            layout_lock: RwLock::new(()),
            pointer_lock: Mutex::new(()),
        })
    }

    fn run_hyprctl(&self, args: &[&str]) -> Result<String, ShotError> {
        let out = Command::new("hyprctl").args(args).output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Err(ShotError::Compositor(format!(
                "hyprctl {} failed: {} {}",
                args.join(" "),
                stdout.trim(),
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn desktop_bounds(&self) -> Result<DesktopBounds, ShotError> {
        let raw = self.run_hyprctl(&["monitors", "-j"])?;
        let monitors = parse_monitors_json(&raw)?;
        if monitors.is_empty() {
            return Err(ShotError::Compositor("no monitors reported by hyprctl".to_string()));
        }
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;
        for m in monitors {
            let lw = (m.rect.width as f64 / m.scale).round() as i32;
            let lh = (m.rect.height as f64 / m.scale).round() as i32;
            min_x = min_x.min(m.rect.x);
            min_y = min_y.min(m.rect.y);
            max_x = max_x.max(m.rect.x + lw);
            max_y = max_y.max(m.rect.y + lh);
        }
        Ok(DesktopBounds {
            min_x,
            min_y,
            width: (max_x - min_x).max(1) as u32,
            height: (max_y - min_y).max(1) as u32,
        })
    }

    fn atomic_grim(&self, args: &[&str], dest: &Path) -> Result<(), ShotError> {
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp_path = temp_png_path(dest);
        let tmp_str = tmp_path
            .to_str()
            .ok_or_else(|| ShotError::Capture("non-UTF8 output path".to_string()))?;

        let mut full_args = args.to_vec();
        full_args.push(tmp_str);

        let out = Command::new("grim").args(&full_args).output()?;
        if !out.status.success() {
            let _ = fs::remove_file(&tmp_path);
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(ShotError::Capture(format!("grim failed: {}", stderr.trim())));
        }

        fs::rename(&tmp_path, dest)?;
        Ok(())
    }
}

fn require_tool(name: &str) -> Result<(), ShotError> {
    let status = Command::new("sh")
        .args(["-c", &format!("command -v {} >/dev/null 2>&1", shell_quote(name))])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(ShotError::Compositor(format!(
            "required tool '{name}' not found in PATH"
        )))
    }
}

fn temp_png_path(dest: &Path) -> PathBuf {
    let file_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shot.png");
    let pid = std::process::id();
    dest.with_file_name(format!(".{file_name}.{pid}.tmp.png"))
}

fn lua_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn build_exec_payload(
    workspace_id: i32,
    command: &[String],
    env: &BTreeMap<String, String>,
    pid_file: &Path,
) -> Result<String, ShotError> {
    let pid_file_str = pid_file
        .to_str()
        .ok_or_else(|| ShotError::Compositor("non-UTF8 pid file path".to_string()))?;

    let mut env_prefix = String::new();
    if !env.is_empty() {
        env_prefix.push_str("env ");
        for (k, v) in env {
            env_prefix.push_str(&format!("{}={} ", shell_quote(k), shell_quote(v)));
        }
    }

    let quoted_cmd: Vec<String> = command.iter().map(|a| shell_quote(a)).collect();
    let inner = format!(
        "echo $$ > {}; exec {}{}",
        shell_quote(pid_file_str),
        env_prefix,
        quoted_cmd.join(" ")
    );
    Ok(format!(
        "[workspace {workspace_id} silent] sh -c {}",
        shell_quote(&inner)
    ))
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: libc::c_int) {
    let raw = pid as libc::pid_t;
    unsafe {
        let pgid = libc::getpgid(raw);
        if pgid > 0 && pgid == raw {
            libc::kill(-pgid, sig);
        } else {
            libc::kill(raw, sig);
        }
    }
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(not(unix))]
fn send_signal(_pid: u32, _sig: i32) {}

#[cfg(not(unix))]
fn is_pid_alive(_pid: u32) -> bool {
    false
}

fn read_ppid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 2..)?;
    let mut parts = rest.split_whitespace();
    let _state = parts.next()?;
    let ppid_str = parts.next()?;
    ppid_str.parse::<u32>().ok()
}

impl ShotBackend for HyprlandBackend {
    fn create_output(
        &self,
        output_name: &str,
        resolution: Option<Resolution>,
    ) -> Result<HeadlessOutputInfo, ShotError> {
        let _guard = self
            .layout_lock
            .write()
            .map_err(|_| ShotError::Compositor("layout lock poisoned".to_string()))?;

        if let Some(res) = resolution {
            let rule = format!("{output_name},{}x{}@60,auto,1", res.width, res.height);
            let _ = self.run_hyprctl(&["keyword", "monitor", &rule]);
        }

        self.run_hyprctl(&["output", "create", "headless", output_name])?;

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let monitors_json = self.run_hyprctl(&["monitors", "-j"])?;
            let monitors = parse_monitors_json(&monitors_json)?;
            if let Some(info) = monitors.into_iter().find(|m| m.name == output_name) {
                return Ok(info);
            }
            if Instant::now() >= deadline {
                let _ = self.run_hyprctl(&["output", "remove", output_name]);
                return Err(ShotError::Compositor(format!(
                    "headless output '{output_name}' did not appear in hyprctl monitors"
                )));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn launch_app(
        &self,
        workspace_id: i32,
        command: &[String],
        env: &BTreeMap<String, String>,
        pid_file: &Path,
    ) -> Result<u32, ShotError> {
        if let Some(parent) = pid_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ = fs::remove_file(pid_file);

        let payload = build_exec_payload(workspace_id, command, env, pid_file)?;
        let lua_expr = format!("hl.dispatch(hl.dsp.exec_cmd({}))", lua_quote(&payload));
        if self.run_hyprctl(&["eval", &lua_expr]).is_err() {
            self.run_hyprctl(&["dispatch", "exec", &payload])?;
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(raw) = fs::read_to_string(pid_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    return Ok(pid);
                }
            }
            if Instant::now() >= deadline {
                return Err(ShotError::Compositor(format!(
                    "timed out waiting for launcher pid file {}",
                    pid_file.display()
                )));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn launch_sidecar(
        &self,
        command: &[String],
        env: &BTreeMap<String, String>,
        log_file: &Path,
    ) -> Result<u32, ShotError> {
        if command.is_empty() {
            return Err(ShotError::InvalidSpec("empty sidecar command".to_string()));
        }
        if let Some(parent) = log_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let stdout_file = File::create(log_file)?;
        let stderr_file = stdout_file.try_clone()?;

        let mut cmd = Command::new(&command[0]);
        cmd.args(&command[1..])
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }

        let child = cmd.spawn()?;
        Ok(child.id())
    }

    fn list_clients(&self) -> Result<Vec<WindowSnapshot>, ShotError> {
        let raw = self.run_hyprctl(&["clients", "-j"])?;
        parse_clients_json(&raw)
    }

    fn list_layers(&self) -> Result<Vec<LayerSnapshot>, ShotError> {
        let raw = self.run_hyprctl(&["layers", "-j"])?;
        parse_layers_json(&raw)
    }

    fn is_descendant_of(&self, candidate_pid: u32, ancestor_pid: u32) -> bool {
        let mut current = candidate_pid;
        for _ in 0..16 {
            if current == ancestor_pid {
                return true;
            }
            match read_ppid(current) {
                Some(parent) if parent > 1 && parent != current => current = parent,
                _ => return false,
            }
        }
        false
    }

    fn send_key(&self, window_address: &str, mods: &str, key: &str) -> Result<(), ShotError> {
        let norm_key = normalize_key(key);
        let norm_mods = normalize_mods(mods);
        let target = format!("address:{window_address}");
        let lua_expr = format!(
            "hl.dispatch(hl.dsp.send_shortcut({{ mods = {}, key = {}, window = {} }}))",
            lua_quote(&norm_mods),
            lua_quote(&norm_key),
            lua_quote(&target)
        );
        if self.run_hyprctl(&["eval", &lua_expr]).is_ok() {
            return Ok(());
        }
        let legacy = format!("{norm_mods}, {norm_key}, {target}");
        self.run_hyprctl(&["dispatch", "sendshortcut", &legacy])?;
        Ok(())
    }

    fn send_key_held(
        &self,
        window_address: &str,
        mods: &str,
        key: &str,
        hold_ms: u64,
    ) -> Result<(), ShotError> {
        if hold_ms == 0 {
            return self.send_key(window_address, mods, key);
        }
        require_tool("ydotool")?;
        let norm_key = normalize_key(key);
        let code = evdev_keycode_for_key(&norm_key).ok_or_else(|| {
            ShotError::InvalidSpec(format!("unsupported evdev key for held input: '{key}'"))
        })?;
        let norm_mods = normalize_mods(mods);
        let mut mod_codes = Vec::new();
        for token in norm_mods.split_whitespace() {
            if let Some(mc) = evdev_keycode_for_mod(token) {
                mod_codes.push(mc);
            }
        }
        let target = format!("address:{window_address}");
        let focus_lua = format!(
            "hl.dispatch(hl.dsp.focus({{ window = {} }}))",
            lua_quote(&target)
        );
        let _ = self.run_hyprctl(&["eval", &focus_lua]);
        thread::sleep(Duration::from_millis(60));

        let mut args = vec!["key".to_string(), "-d".to_string(), hold_ms.to_string()];
        for &mc in &mod_codes {
            args.push(format!("{mc}:1"));
        }
        args.push(format!("{code}:1"));
        args.push(format!("{code}:0"));
        for &mc in mod_codes.iter().rev() {
            args.push(format!("{mc}:0"));
        }
        let out = Command::new("ydotool").args(&args).output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(ShotError::Compositor(format!(
                "ydotool key failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn move_pointer(&self, abs_x: i32, abs_y: i32) -> Result<(), ShotError> {
        let _ptr_guard = self
            .pointer_lock
            .lock()
            .map_err(|_| ShotError::Compositor("pointer lock poisoned".to_string()))?;
        let _layout_guard = self
            .layout_lock
            .read()
            .map_err(|_| ShotError::Compositor("layout lock poisoned".to_string()))?;
        let bounds = self.desktop_bounds()?;
        let mut vp = WlrVirtualPointer::connect()?;
        vp.move_abs(abs_x, abs_y, bounds)
    }

    fn click_pointer(
        &self,
        abs_x: i32,
        abs_y: i32,
        button: MouseButton,
        double: bool,
    ) -> Result<(), ShotError> {
        let _ptr_guard = self
            .pointer_lock
            .lock()
            .map_err(|_| ShotError::Compositor("pointer lock poisoned".to_string()))?;
        let _layout_guard = self
            .layout_lock
            .read()
            .map_err(|_| ShotError::Compositor("layout lock poisoned".to_string()))?;
        let bounds = self.desktop_bounds()?;
        let mut vp = WlrVirtualPointer::connect()?;
        vp.click(abs_x, abs_y, bounds, button, double)
    }

    fn scroll_pointer(
        &self,
        abs_pos: Option<(i32, i32)>,
        dx: i32,
        dy: i32,
    ) -> Result<(), ShotError> {
        let _ptr_guard = self
            .pointer_lock
            .lock()
            .map_err(|_| ShotError::Compositor("pointer lock poisoned".to_string()))?;
        let _layout_guard = self
            .layout_lock
            .read()
            .map_err(|_| ShotError::Compositor("layout lock poisoned".to_string()))?;
        let mut vp = WlrVirtualPointer::connect()?;
        if let Some((x, y)) = abs_pos {
            let bounds = self.desktop_bounds()?;
            vp.move_abs(x, y, bounds)?;
            thread::sleep(Duration::from_millis(30));
        }
        vp.scroll(dx, dy)
    }

    fn capture_output(&self, output_name: &str, dest: &Path) -> Result<(), ShotError> {
        let _guard = self
            .layout_lock
            .read()
            .map_err(|_| ShotError::Compositor("layout lock poisoned".to_string()))?;
        self.atomic_grim(&["-o", output_name], dest)
    }

    fn capture_region(&self, rect: Rect, dest: &Path) -> Result<(), ShotError> {
        let _guard = self
            .layout_lock
            .read()
            .map_err(|_| ShotError::Compositor("layout lock poisoned".to_string()))?;
        let geom = rect.to_grim_geometry();
        self.atomic_grim(&["-g", &geom], dest)
    }

    fn kill_pid(&self, pid: u32) {
        if !is_pid_alive(pid) {
            return;
        }
        #[cfg(unix)]
        {
            send_signal(pid, libc::SIGTERM);
            for _ in 0..20 {
                if !is_pid_alive(pid) {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            if is_pid_alive(pid) {
                send_signal(pid, libc::SIGKILL);
            }
        }
    }

    fn remove_output(&self, output_name: &str) {
        let _guard = self.layout_lock.write();
        let _ = self.run_hyprctl(&["output", "remove", output_name]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_silent_workspace_exec_payload() {
        let mut env = BTreeMap::new();
        env.insert("FOO".to_string(), "bar baz".to_string());
        let payload = build_exec_payload(
            9,
            &["kitty".to_string(), "--title".to_string(), "a b".to_string()],
            &env,
            Path::new("/tmp/wt/job-0.pid"),
        )
        .unwrap();
        assert!(payload.starts_with("[workspace 9 silent] sh -c "));
        assert!(payload.contains("exec env FOO="));
        assert!(payload.contains("kitty"));
    }

    #[test]
    fn quotes_lua_strings_safely() {
        assert_eq!(lua_quote(r#"a "b" \ c"#), r#""a \"b\" \\ c""#);
    }

    #[test]
    fn maps_normalized_keys_to_linux_evdev_keycodes() {
        assert_eq!(evdev_keycode_for_key(&normalize_key("Enter")), Some(28));
        assert_eq!(evdev_keycode_for_key(&normalize_key("Space")), Some(57));
        assert_eq!(evdev_keycode_for_key(&normalize_key("Esc")), Some(1));
        assert_eq!(evdev_keycode_for_key(&normalize_key("Down")), Some(108));
        assert_eq!(evdev_keycode_for_key(&normalize_key("z")), Some(44));
        assert_eq!(evdev_keycode_for_mod("CTRL"), Some(29));
    }
}

pub(crate) fn evdev_keycode_for_mod(mod_name: &str) -> Option<u16> {
    match mod_name.to_ascii_uppercase().as_str() {
        "CTRL" => Some(29),
        "SHIFT" => Some(42),
        "ALT" => Some(56),
        "SUPER" => Some(125),
        _ => None,
    }
}

pub(crate) fn evdev_keycode_for_key(key: &str) -> Option<u16> {
    match key {
        "Escape" => Some(1),
        "1" => Some(2), "2" => Some(3), "3" => Some(4), "4" => Some(5), "5" => Some(6),
        "6" => Some(7), "7" => Some(8), "8" => Some(9), "9" => Some(10), "0" => Some(11),
        "BackSpace" => Some(14),
        "Tab" => Some(15),
        "q" | "Q" => Some(16), "w" | "W" => Some(17), "e" | "E" => Some(18), "r" | "R" => Some(19),
        "t" | "T" => Some(20), "y" | "Y" => Some(21), "u" | "U" => Some(22), "i" | "I" => Some(23),
        "o" | "O" => Some(24), "p" | "P" => Some(25),
        "Return" => Some(28),
        "a" | "A" => Some(30), "s" | "S" => Some(31), "d" | "D" => Some(32), "f" | "F" => Some(33),
        "g" | "G" => Some(34), "h" | "H" => Some(35), "j" | "J" => Some(36), "k" | "K" => Some(37),
        "l" | "L" => Some(38),
        "z" | "Z" => Some(44), "x" | "X" => Some(45), "c" | "C" => Some(46), "v" | "V" => Some(47),
        "b" | "B" => Some(48), "n" | "N" => Some(49), "m" | "M" => Some(50),
        "space" => Some(57),
        "F1" => Some(59), "F2" => Some(60), "F3" => Some(61), "F4" => Some(62),
        "F5" => Some(63), "F6" => Some(64), "F7" => Some(65), "F8" => Some(66),
        "F9" => Some(67), "F10" => Some(68), "F11" => Some(87), "F12" => Some(88),
        "Home" => Some(102), "Up" => Some(103), "Prior" => Some(104),
        "Left" => Some(105), "Right" => Some(106), "End" => Some(107),
        "Down" => Some(108), "Next" => Some(109), "Insert" => Some(110), "Delete" => Some(111),
        _ => None,
    }
}
