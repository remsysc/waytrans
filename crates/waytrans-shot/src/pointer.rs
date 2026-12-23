use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use crate::model::{MouseButton, ShotError};

fn wl_str(s: &str) -> Vec<u8> {
    let raw = s.as_bytes();
    let len_with_nul = raw.len() + 1;
    let pad = (4 - (len_with_nul % 4)) % 4;
    let mut out = Vec::with_capacity(4 + len_with_nul + pad);
    out.extend_from_slice(&(len_with_nul as u32).to_le_bytes());
    out.extend_from_slice(raw);
    out.push(0);
    out.resize(out.len() + pad, 0);
    out
}

fn wl_msg(oid: u32, op: u16, payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&oid.to_le_bytes());
    out.extend_from_slice(&((size << 16) | (op as u32)).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopBounds {
    pub min_x: i32,
    pub min_y: i32,
    pub width: u32,
    pub height: u32,
}

pub struct WlrVirtualPointer {
    stream: UnixStream,
    next_id: u32,
    ptr_id: u32,
    epoch: Instant,
}

impl WlrVirtualPointer {
    pub fn connect() -> Result<Self, ShotError> {
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
            .map_err(|_| ShotError::Compositor("XDG_RUNTIME_DIR is unset".to_string()))?;
        let display = std::env::var("WAYLAND_DISPLAY")
            .map_err(|_| ShotError::Compositor("WAYLAND_DISPLAY is unset".to_string()))?;
        let sock_path = PathBuf::from(runtime_dir).join(display);

        let stream = UnixStream::connect(&sock_path).map_err(|e| {
            ShotError::Compositor(format!(
                "failed to connect Wayland socket {}: {e}",
                sock_path.display()
            ))
        })?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;

        let mut vp = Self {
            stream,
            next_id: 2,
            ptr_id: 0,
            epoch: Instant::now(),
        };

        let reg_id = vp.alloc_id();
        let cb_id = vp.alloc_id();
        let mut init_buf = wl_msg(1, 1, &reg_id.to_le_bytes());
        init_buf.extend_from_slice(&wl_msg(1, 0, &cb_id.to_le_bytes()));
        vp.stream.write_all(&init_buf)?;

        let globals = vp.read_until_callback(Some(reg_id), cb_id)?;
        let &(mgr_name, mgr_ver) = globals
            .get("zwlr_virtual_pointer_manager_v1")
            .ok_or_else(|| {
                ShotError::Compositor(
                    "compositor does not advertise zwlr_virtual_pointer_manager_v1".to_string(),
                )
            })?;

        let mgr_id = vp.alloc_id();
        let mut bind_payload = Vec::new();
        bind_payload.extend_from_slice(&mgr_name.to_le_bytes());
        bind_payload.extend_from_slice(&wl_str("zwlr_virtual_pointer_manager_v1"));
        bind_payload.extend_from_slice(&mgr_ver.min(2).to_le_bytes());
        bind_payload.extend_from_slice(&mgr_id.to_le_bytes());

        let ptr_id = vp.alloc_id();
        let mut create_payload = Vec::with_capacity(8);
        create_payload.extend_from_slice(&0u32.to_le_bytes());
        create_payload.extend_from_slice(&ptr_id.to_le_bytes());

        let mut bind_buf = wl_msg(reg_id, 0, &bind_payload);
        bind_buf.extend_from_slice(&wl_msg(mgr_id, 0, &create_payload));
        vp.stream.write_all(&bind_buf)?;
        vp.ptr_id = ptr_id;
        vp.sync()?;
        Ok(vp)
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn ts_ms(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    fn sync(&mut self) -> Result<(), ShotError> {
        let cb_id = self.alloc_id();
        let msg = wl_msg(1, 0, &cb_id.to_le_bytes());
        self.stream.write_all(&msg)?;
        let _ = self.read_until_callback(None, cb_id)?;
        Ok(())
    }

    fn read_until_callback(
        &mut self,
        reg_id: Option<u32>,
        cb_id: u32,
    ) -> Result<HashMap<String, (u32, u32)>, ShotError> {
        let mut globals = HashMap::new();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];

        loop {
            let n = self.stream.read(&mut chunk)?;
            if n == 0 {
                return Err(ShotError::Compositor(
                    "Wayland socket closed before sync callback".to_string(),
                ));
            }
            buf.extend_from_slice(&chunk[..n]);

            let mut offset = 0;
            while buf.len().saturating_sub(offset) >= 8 {
                let oid = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap());
                let sz_op = u32::from_le_bytes(buf[offset + 4..offset + 8].try_into().unwrap());
                let size = (sz_op >> 16) as usize;
                let op = (sz_op & 0xFFFF) as u16;
                if size < 8 {
                    return Err(ShotError::Compositor(
                        "malformed Wayland wire message".to_string(),
                    ));
                }
                if buf.len() - offset < size {
                    break;
                }
                let payload = &buf[offset + 8..offset + size];
                offset += size;

                if reg_id == Some(oid) && op == 0 && payload.len() >= 12 {
                    let name = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                    let slen = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                    let str_end = 8 + slen;
                    let ver_off = 8 + ((slen + 3) & !3);
                    if slen > 0 && str_end <= payload.len() && ver_off + 4 <= payload.len() {
                        let iface =
                            String::from_utf8_lossy(&payload[8..str_end - 1]).into_owned();
                        let ver =
                            u32::from_le_bytes(payload[ver_off..ver_off + 4].try_into().unwrap());
                        globals.insert(iface, (name, ver));
                    }
                } else if oid == cb_id && op == 0 {
                    return Ok(globals);
                }
            }
            if offset > 0 {
                buf.drain(..offset);
            }
        }
    }

    pub fn move_abs(&mut self, abs_x: i32, abs_y: i32, bounds: DesktopBounds) -> Result<(), ShotError> {
        let w = bounds.width.max(1);
        let h = bounds.height.max(1);
        let lx = (abs_x - bounds.min_x).clamp(0, (w - 1) as i32) as u32;
        let ly = (abs_y - bounds.min_y).clamp(0, (h - 1) as i32) as u32;

        let mut payload = Vec::with_capacity(20);
        payload.extend_from_slice(&self.ts_ms().to_le_bytes());
        payload.extend_from_slice(&lx.to_le_bytes());
        payload.extend_from_slice(&ly.to_le_bytes());
        payload.extend_from_slice(&w.to_le_bytes());
        payload.extend_from_slice(&h.to_le_bytes());

        let mut buf = wl_msg(self.ptr_id, 1, &payload);
        buf.extend_from_slice(&wl_msg(self.ptr_id, 4, &[]));
        self.stream.write_all(&buf)?;
        self.sync()
    }

    pub fn click(
        &mut self,
        abs_x: i32,
        abs_y: i32,
        bounds: DesktopBounds,
        button: MouseButton,
        double: bool,
    ) -> Result<(), ShotError> {
        self.move_abs(abs_x, abs_y, bounds)?;
        thread::sleep(Duration::from_millis(40));
        self.press_and_release(button)?;
        if double {
            thread::sleep(Duration::from_millis(70));
            self.press_and_release(button)?;
        }
        Ok(())
    }

    fn press_and_release(&mut self, button: MouseButton) -> Result<(), ShotError> {
        let code = button.linux_code();
        self.send_button(code, true)?;
        thread::sleep(Duration::from_millis(35));
        self.send_button(code, false)
    }

    fn send_button(&mut self, code: u32, pressed: bool) -> Result<(), ShotError> {
        let mut payload = Vec::with_capacity(12);
        payload.extend_from_slice(&self.ts_ms().to_le_bytes());
        payload.extend_from_slice(&code.to_le_bytes());
        payload.extend_from_slice(&(if pressed { 1u32 } else { 0u32 }).to_le_bytes());
        let mut buf = wl_msg(self.ptr_id, 2, &payload);
        buf.extend_from_slice(&wl_msg(self.ptr_id, 4, &[]));
        self.stream.write_all(&buf)?;
        self.sync()
    }

    pub fn scroll(&mut self, dx: i32, dy: i32) -> Result<(), ShotError> {
        for (axis, delta) in [(0u32, dy), (1u32, dx)] {
            if delta == 0 {
                continue;
            }
            let steps = delta.unsigned_abs().clamp(1, 20);
            let step_px: i32 = if delta > 0 { 15 } else { -15 };
            let discrete: i32 = if delta > 0 { 1 } else { -1 };
            let val_fixed: i32 = step_px * 256;

            for _ in 0..steps {
                let mut axis_payload = Vec::with_capacity(16);
                axis_payload.extend_from_slice(&self.ts_ms().to_le_bytes());
                axis_payload.extend_from_slice(&axis.to_le_bytes());
                axis_payload.extend_from_slice(&val_fixed.to_le_bytes());
                axis_payload.extend_from_slice(&discrete.to_le_bytes());

                let mut buf = wl_msg(self.ptr_id, 5, &0u32.to_le_bytes());
                buf.extend_from_slice(&wl_msg(self.ptr_id, 7, &axis_payload));
                buf.extend_from_slice(&wl_msg(self.ptr_id, 4, &[]));
                self.stream.write_all(&buf)?;
                self.sync()?;
                thread::sleep(Duration::from_millis(25));
            }
        }
        Ok(())
    }
}
