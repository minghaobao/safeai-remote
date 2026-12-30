//! A headless remote-desktop viewer: connects to one peer and hands the decoded picture to
//! the program that started it, which draws it in its own window. SafeAI addition to
//! RustDesk; same licence (AGPL-3.0). The protocol is described in docs/VIEWER.md.
//!
//! stdin: one JSON command per line. stdout: one JSON event per line. Pictures go through
//! shared memory (POSIX on macOS, a named file mapping on Windows). The password only ever
//! arrives on stdin.

use crate::{
    client::*,
    input::*,
    ui_session_interface::{io_loop, InvokeUiSession, Session},
};
use base::message_proto::*;
#[cfg(not(windows))]
use hbb_common::libc;
use hbb_common::{base64::Engine, config, log, rendezvous_proto::ConnType};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    ffi::CString,
    io::{BufRead, Write},
    sync::{atomic::AtomicUsize, Arc, Mutex, RwLock},
    time::Duration,
};

pub const PROTOCOL: u32 = 1;
const BUFFERS: usize = 2;
const MAX_RETRIES: u32 = 8;

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum Command {
    Connect {
        id: String,
        password: String,
        server: String,
        #[serde(default)]
        relay: Option<String>,
        key: String,
    },
    /// the window has copied this buffer: it may be written again
    Shown { surface: u32, buf: usize },
    /// position as a fraction (0..1) of the picture
    Mouse {
        kind: MouseKind,
        #[serde(default)]
        button: i32,
        x: f64,
        y: f64,
        #[serde(default)]
        mods: u8,
    },
    Scroll {
        dx: i32,
        dy: i32,
        #[serde(default)]
        precise: bool,
        #[serde(default)]
        mods: u8,
    },
    /// a key by this platform's virtual key code (macOS key code; Windows VK with the
    /// scan code in `scan`, 0xE0xx for extended keys)
    Key {
        code: i32,
        #[serde(default)]
        scan: i32,
        down: bool,
        #[serde(default)]
        caps: bool,
    },
    /// the window lost the keyboard: let go of every key
    ReleaseKeys,
    Display { index: i32 },
    /// "best", "balanced" or "low"
    Quality { value: String },
    Refresh,
    Close,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
enum MouseKind {
    Move,
    Down,
    Up,
}

fn emit(v: Value) {
    let mut out = std::io::stdout().lock();
    // nobody is reading any more: the program that started us is gone
    if writeln!(out, "{v}").and_then(|_| out.flush()).is_err() {
        std::process::exit(0);
    }
}

/// One shared memory segment with BUFFERS pictures of the same size.
struct Surface {
    no: u32,
    name: CString,
    ptr: *mut u8,
    len: usize,
    w: usize,
    h: usize,
    /// the mapping's handle on Windows
    handle: usize,
}
unsafe impl Send for Surface {}

impl Surface {
    fn new(no: u32, w: usize, h: usize) -> std::io::Result<Self> {
        let one = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(4))
            .filter(|n| *n > 0)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        let len = one * BUFFERS;
        let (name, ptr, handle) = shm::create(no, len)?;
        Ok(Self { no, name, ptr, len, w, h, handle })
    }

    fn write(&mut self, buf: usize, raw: &[u8]) {
        let one = self.len / BUFFERS;
        assert!(buf < BUFFERS && raw.len() == one);
        unsafe { std::ptr::copy_nonoverlapping(raw.as_ptr(), self.ptr.add(buf * one), one) };
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        shm::remove(&self.name, self.ptr, self.len, self.handle);
    }
}

#[cfg(not(windows))]
mod shm {
    use super::*;

    pub fn create(no: u32, len: usize) -> std::io::Result<(CString, *mut u8, usize)> {
        // unguessable, and O_EXCL: nobody else can have prepared this name
        let name = CString::new(format!("/srv.{:x}.{:08x}", no, hbb_common::rand::random::<u32>()))?;
        unsafe {
            let fd = libc::shm_open(
                name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600 as libc::c_uint,
            );
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut ptr = libc::MAP_FAILED;
            if libc::ftruncate(fd, len as _) == 0 {
                ptr = libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
            }
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            if ptr == libc::MAP_FAILED {
                libc::shm_unlink(name.as_ptr());
                return Err(err);
            }
            Ok((name, ptr as _, 0))
        }
    }

    pub fn remove(name: &CString, ptr: *mut u8, len: usize, _handle: usize) {
        unsafe {
            libc::munmap(ptr as _, len);
            // the window normally removed the name already, once it had it open
            libc::shm_unlink(name.as_ptr());
        }
    }
}

/// A named file mapping in this session's namespace; it goes when the last handle closes.
#[cfg(windows)]
mod shm {
    use super::*;
    use winapi::shared::winerror::ERROR_ALREADY_EXISTS;
    use winapi::um::{
        errhandlingapi::GetLastError,
        handleapi::{CloseHandle, INVALID_HANDLE_VALUE},
        memoryapi::{CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS},
        winnt::PAGE_READWRITE,
    };

    pub fn create(no: u32, len: usize) -> std::io::Result<(CString, *mut u8, usize)> {
        // unguessable, and refused if it exists: nobody else can have prepared this name
        let text = format!(
            "Local\\safeai-remote.{:x}.{:x}.{:016x}",
            std::process::id(),
            no,
            hbb_common::rand::random::<u64>()
        );
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let size = len as u64;
        unsafe {
            let h = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null_mut(),
                PAGE_READWRITE,
                (size >> 32) as u32,
                size as u32,
                wide.as_ptr(),
            );
            if h.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            let ptr = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, len);
            if ptr.is_null() {
                let err = std::io::Error::last_os_error();
                CloseHandle(h);
                return Err(err);
            }
            Ok((CString::new(text)?, ptr as _, h as usize))
        }
    }

    pub fn remove(_name: &CString, ptr: *mut u8, _len: usize, handle: usize) {
        unsafe {
            UnmapViewOfFile(ptr as _);
            CloseHandle(handle as _);
        }
    }
}

#[derive(Default)]
struct Picture {
    surface: Option<Surface>,
    count: u32,
    busy: [bool; BUFFERS],
    /// the newest picture, while the window still reads both buffers
    pending: Option<Vec<u8>>,
}

impl Picture {
    fn show(&mut self, raw: &mut Vec<u8>, w: usize, h: usize) {
        if w == 0 || h == 0 || raw.len() != w * h * 4 {
            log::warn!("picture of {}x{} with {} bytes skipped", w, h, raw.len());
            return;
        }
        if self.surface.as_ref().map(|s| (s.w, s.h)) != Some((w, h)) {
            self.count += 1;
            self.pending = None;
            self.busy = Default::default();
            match Surface::new(self.count, w, h) {
                Ok(s) => {
                    emit(json!({"ev": "surface", "surface": s.no, "shm": s.name.to_str().unwrap_or(""),
                        "width": w, "height": h, "stride": w * 4, "buffers": BUFFERS}));
                    self.surface = Some(s);
                }
                Err(e) => {
                    self.surface = None;
                    emit(json!({"ev": "error", "code": "memory", "text": e.to_string()}));
                    return;
                }
            }
        }
        if !self.put(raw) {
            // a slow window skips pictures, but always gets the last one
            self.pending = Some(std::mem::take(raw));
        }
    }

    fn put(&mut self, raw: &[u8]) -> bool {
        let Some(buf) = self.busy.iter().position(|b| !b) else {
            return false;
        };
        let Some(s) = self.surface.as_mut() else {
            return false;
        };
        s.write(buf, raw);
        self.busy[buf] = true;
        self.pending = None;
        emit(json!({"ev": "frame", "surface": s.no, "buf": buf}));
        true
    }

    fn shown(&mut self, surface: u32, buf: usize) {
        if buf >= BUFFERS || self.surface.as_ref().map(|s| s.no) != Some(surface) {
            return;
        }
        self.busy[buf] = false;
        if let Some(p) = self.pending.take() {
            self.put(&p);
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Default)]
struct State {
    picture: Picture,
    display: Rect,
    retries: u32,
    /// closed on purpose, or an error that a retry cannot fix
    ended: bool,
}

#[derive(Clone, Default)]
struct Viewer {
    state: Arc<Mutex<State>>,
    /// set once the session exists, to start it again after a lost connection
    session: Arc<Mutex<Option<Session<Viewer>>>>,
}

impl Viewer {
    fn set_rect(&self, x: i32, y: i32, w: i32, h: i32) {
        self.state.lock().unwrap().display = Rect { x, y, w, h };
    }

    fn retry(&self) -> bool {
        let n = {
            let mut s = self.state.lock().unwrap();
            if s.ended || s.retries >= MAX_RETRIES {
                return false;
            }
            s.retries += 1;
            s.retries
        };
        emit(json!({"ev": "reconnecting", "attempt": n}));
        let me = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(u64::from(n.min(5))));
            if me.state.lock().unwrap().ended {
                return;
            }
            let s = me.session.lock().unwrap().clone();
            if let Some(s) = s {
                s.reconnect(false);
            }
        });
        true
    }

    fn end(&self) {
        self.state.lock().unwrap().ended = true;
    }
}

/// What the program that started us can act on; anything else is "failed" with the text.
fn error_code(msgtype: &str, title: &str, text: &str) -> &'static str {
    let t = text.to_lowercase();
    if msgtype.contains("password") {
        "password"
    } else if msgtype.contains("2fa") {
        "2fa"
    } else if msgtype.starts_with("insecure-connection") || t.contains("mismatch") {
        "insecure"
    } else if t.contains("offline") {
        "offline"
    } else if t.contains("not exist") {
        "unknown_id"
    } else if t.contains("no displays") {
        "no_display"
    } else if title == "Connection Error" {
        "connection"
    } else {
        "failed"
    }
}

impl InvokeUiSession for Viewer {
    fn set_cursor_data(&self, cd: CursorData) {
        let (w, h) = (cd.width, cd.height);
        if w <= 0 || h <= 0 || w > 512 || h > 512 || cd.colors.len() != (w * h * 4) as usize {
            return;
        }
        let rgba = hbb_common::base64::engine::general_purpose::STANDARD.encode(&cd.colors);
        emit(json!({"ev": "cursor", "id": cd.id.to_string(), "hotx": cd.hotx, "hoty": cd.hoty,
            "width": w, "height": h, "rgba": rgba}));
    }
    fn set_cursor_id(&self, id: String) {
        emit(json!({"ev": "cursor_id", "id": id}));
    }
    fn set_cursor_position(&self, _cp: CursorPosition) {}
    fn set_display(&self, x: i32, y: i32, w: i32, h: i32, _embedded: bool, _scale: f64) {
        self.set_rect(x, y, w, h);
    }
    fn switch_display(&self, d: &SwitchDisplay) {
        self.set_rect(d.x, d.y, d.width, d.height);
        emit(json!({"ev": "display", "index": d.display}));
    }
    fn set_peer_info(&self, pi: &PeerInfo) {
        self.displays(&pi.displays, pi.current_display);
    }
    fn set_displays(&self, displays: &Vec<DisplayInfo>) {
        self.displays(displays, -1);
    }
    fn set_platform_additions(&self, _data: &str) {}
    fn on_connected(&self, _conn_type: ConnType) {
        self.state.lock().unwrap().retries = 0;
        emit(json!({"ev": "connected"}));
    }
    fn update_privacy_mode(&self) {}
    fn set_permission(&self, name: &str, value: bool) {
        emit(json!({"ev": "permission", "name": name, "value": value}));
    }
    fn close_success(&self) {}
    fn update_quality_status(&self, q: QualityStatus) {
        if let Some(d) = q.delay {
            emit(json!({"ev": "delay", "ms": d}));
        }
    }
    fn set_connection_type(&self, is_secured: bool, direct: bool, stream_type: &str) {
        emit(json!({"ev": "link", "secured": is_secured, "direct": direct, "type": stream_type}));
    }
    fn set_fingerprint(&self, _fingerprint: String) {}
    fn job_error(&self, _id: i32, _err: String, _file_num: i32) {}
    fn job_done(&self, _id: i32, _file_num: i32) {}
    fn clear_all_jobs(&self) {}
    fn new_message(&self, _msg: String) {}
    fn update_transfer_list(&self) {}
    fn load_last_job(&self, _cnt: i32, _job_json: &str, _auto_start: bool) {}
    fn update_folder_files(
        &self,
        _id: i32,
        _entries: &Vec<FileEntry>,
        _path: String,
        _is_local: bool,
        _only_count: bool,
    ) {
    }
    fn confirm_delete_files(&self, _id: i32, _i: i32, _name: String) {}
    fn override_file_confirm(
        &self,
        _id: i32,
        _file_num: i32,
        _to: String,
        _is_upload: bool,
        _is_identical: bool,
    ) {
    }
    fn update_block_input_state(&self, _on: bool) {}
    fn job_progress(&self, _id: i32, _file_num: i32, _speed: f64, _finished_size: f64) {}
    fn adapt_size(&self) {}
    fn on_rgba(&self, _display: usize, rgba: &mut scrap::ImageRgb) {
        let (w, h) = (rgba.w, rgba.h);
        self.state.lock().unwrap().picture.show(&mut rgba.raw, w, h);
    }
    fn msgbox(&self, msgtype: &str, title: &str, text: &str, _link: &str, retry: bool) {
        log::info!("message {}: {}: {} (retry {})", msgtype, title, text, retry);
        let failed = msgtype.contains("error")
            || msgtype.contains("password")
            || msgtype.contains("2fa")
            || msgtype.starts_with("insecure-connection");
        if !failed || self.state.lock().unwrap().ended {
            return;
        }
        if (retry || msgtype.starts_with("restarting")) && self.retry() {
            return;
        }
        self.end();
        emit(json!({"ev": "error", "code": error_code(msgtype, title, text),
            "text": format!("{title}: {text}")}));
        // never go on without end-to-end encryption, never ask for a password here
        if let Some(s) = self.session.lock().unwrap().as_ref() {
            s.continue_insecure_connection(false);
            s.close();
        }
    }
    fn cancel_msgbox(&self, _tag: &str) {}
    fn switch_back(&self, _id: &str) {}
    fn portable_service_running(&self, _running: bool) {}
    fn on_voice_call_started(&self) {}
    fn on_voice_call_closed(&self, _reason: &str) {}
    fn on_voice_call_waiting(&self) {}
    fn on_voice_call_incoming(&self) {}
    fn get_rgba(&self, _display: usize) -> *const u8 {
        std::ptr::null()
    }
    fn next_rgba(&self, _display: usize) {}
    fn set_multiple_windows_session(&self, _sessions: Vec<WindowsSession>) {}
    fn set_current_display(&self, _disp_idx: i32) {}
    fn update_record_status(&self, _start: bool) {}
    fn printer_request(&self, _id: i32, _path: String) {}
    fn handle_screenshot_resp(&self, _sid: String, _msg: String) {}
    fn handle_terminal_response(&self, _response: TerminalResponse) {}
}

impl Viewer {
    fn displays(&self, displays: &[DisplayInfo], current: i32) {
        let list: Vec<Value> = displays
            .iter()
            .map(|d| json!({"name": d.name, "width": d.width, "height": d.height}))
            .collect();
        emit(json!({"ev": "displays", "displays": list, "current": current}));
    }
}

fn mods(m: u8) -> (bool, bool, bool, bool) {
    // alt, ctrl, shift, command
    (m & 1 != 0, m & 2 != 0, m & 4 != 0, m & 8 != 0)
}

fn start(id: String, password: String) -> Session<Viewer> {
    let session: Session<Viewer> = Session {
        password,
        server_keyboard_enabled: Arc::new(RwLock::new(true)),
        server_file_transfer_enabled: Arc::new(RwLock::new(true)),
        server_clipboard_enabled: Arc::new(RwLock::new(true)),
        reconnect_count: Arc::new(AtomicUsize::new(0)),
        ..Default::default()
    };
    session.lc.write().unwrap().initialize(
        id,
        ConnType::DEFAULT_CONN,
        None,
        false,
        None,
        None,
        None,
        "",
    );
    *session.ui_handler.session.lock().unwrap() = Some(session.clone());
    let round = session.connection_round_state.lock().unwrap().new_round();
    let s = session.clone();
    *session.thread.lock().unwrap() = Some(std::thread::spawn(move || io_loop(s, round)));
    session
}

fn configure(server: &str, relay: Option<&str>, key: &str) {
    // in memory only: nothing about the server is left on this computer
    let mut o = config::OVERWRITE_SETTINGS.write().unwrap();
    o.insert("custom-rendezvous-server".into(), server.into());
    o.insert("relay-server".into(), relay.unwrap_or(server).into());
    o.insert("key".into(), key.into());
    drop(o);
    // Direct paths besides the TCP punch. With a private ID server RustDesk leaves UDP and
    // IPv6 punching off unless they are set (common.rs get_local_option); the peer answers
    // both without a setting of its own. All are raced with the relay as the fallback.
    // WebRTC stays off: its default STUN servers are third parties.
    let mut l = config::OVERWRITE_LOCAL_SETTINGS.write().unwrap();
    l.insert(base::config::keys::OPTION_ENABLE_UDP_PUNCH.into(), "Y".into());
    l.insert(base::config::keys::OPTION_ENABLE_IPV6_PUNCH.into(), "Y".into());
}

pub fn main() {
    // before anything reads the configuration: never the settings of an installed RustDesk
    *config::APP_NAME.write().unwrap() = "SafeAI Remote".to_owned();
    #[cfg(target_os = "macos")]
    {
        *config::ORG.write().unwrap() = "my.safeai".to_owned();
    }
    let _log = hbb_common::init_log(false, "viewer");
    if !crate::common::global_init() {
        emit(json!({"ev": "error", "code": "failed", "text": "init"}));
        return;
    }
    emit(json!({"ev": "ready", "protocol": PROTOCOL, "version": crate::VERSION}));

    let mut session: Option<Session<Viewer>> = None;
    let mut down: HashSet<(i32, i32)> = HashSet::new();
    let mut buttons = 0;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let c = match serde_json::from_str::<Command>(&line) {
            Ok(c) => c,
            Err(e) => {
                // the kind of error only: the line may hold the password
                log::warn!("command not understood: {:?}", e.classify());
                continue;
            }
        };
        let c = match c {
            Command::Connect { id, password, server, relay, key } => {
                if session.is_some() {
                    continue;
                }
                if id.is_empty() || server.is_empty() || key.is_empty() {
                    emit(json!({"ev": "error", "code": "failed", "text": "id, server, key"}));
                    continue;
                }
                configure(&server, relay.as_deref(), &key);
                crate::common::test_nat_type();
                session = Some(start(id, password));
                continue;
            }
            Command::Close => break,
            c => c,
        };
        let Some(s) = session.as_ref() else { continue };
        match c {
            Command::Shown { surface, buf } => {
                s.state.lock().unwrap().picture.shown(surface, buf)
            }
            Command::Mouse { kind, button, x, y, mods: m } => {
                let r = s.state.lock().unwrap().display;
                let at = |o: i32, len: i32, f: f64| {
                    o + ((f.clamp(0.0, 1.0) * f64::from(len)) as i32).min(len.max(1) - 1)
                };
                let (px, py) = (at(r.x, r.w, x), at(r.y, r.h, y));
                let b = button & 0x1f;
                let mask = match kind {
                    MouseKind::Move => MOUSE_TYPE_MOVE | (buttons << 3),
                    MouseKind::Down => {
                        buttons |= b;
                        MOUSE_TYPE_DOWN | (b << 3)
                    }
                    MouseKind::Up => {
                        buttons &= !b;
                        MOUSE_TYPE_UP | (b << 3)
                    }
                };
                let (alt, ctrl, shift, command) = mods(m);
                s.send_mouse(mask, px, py, alt, ctrl, shift, command);
            }
            Command::Scroll { dx, dy, precise, mods: m } => {
                let t = if precise { MOUSE_TYPE_TRACKPAD } else { MOUSE_TYPE_WHEEL };
                let (alt, ctrl, shift, command) = mods(m);
                s.send_mouse(t, dx, dy, alt, ctrl, shift, command);
            }
            Command::Key { code, scan, down: d, caps } => {
                if d {
                    down.insert((code, scan));
                } else {
                    down.remove(&(code, scan));
                }
                key(s, code, scan, d, caps);
            }
            Command::ReleaseKeys => {
                for (code, scan) in down.drain() {
                    key(s, code, scan, false, false);
                }
            }
            Command::Display { index } => s.switch_display(index),
            Command::Quality { value } => {
                if matches!(value.as_str(), "best" | "balanced" | "low") {
                    s.save_image_quality(value);
                }
            }
            Command::Refresh => s.refresh_video(0),
            Command::Connect { .. } | Command::Close => {}
        }
    }
    if let Some(s) = session {
        s.ui_handler.end();
        for (code, scan) in down {
            key(&s, code, scan, false, false);
        }
        s.close();
        // time for the goodbye to leave
        std::thread::sleep(Duration::from_millis(300));
        s.state.lock().unwrap().picture.surface = None;
    }
    std::process::exit(0);
}

fn key(s: &Session<Viewer>, code: i32, scan: i32, down: bool, caps: bool) {
    const CAPS_LOCK: i32 = 1 << 1;
    // macOS: the key code is also the position; Windows: the scan code is the position
    let position = if cfg!(windows) { scan } else { code };
    s.handle_flutter_raw_key_event(
        Default::default(),
        &s.get_keyboard_mode(),
        "",
        code,
        position,
        if caps { CAPS_LOCK } else { 0 },
        down,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_read() {
        let c: Command =
            serde_json::from_str(r#"{"cmd":"mouse","kind":"down","button":1,"x":0.5,"y":0.25}"#)
                .unwrap();
        assert!(matches!(c, Command::Mouse { kind: MouseKind::Down, button: 1, .. }));
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"release_keys"}"#).is_ok());
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"other"}"#).is_err());
    }

    #[test]
    fn a_slow_window_still_gets_the_last_picture() {
        let mut p = Picture::default();
        for n in 1..=4u8 {
            p.show(&mut vec![n; 16], 2, 2);
        }
        assert_eq!(p.busy, [true, true]);
        assert_eq!(p.pending.as_deref(), Some(&[4u8; 16][..]));
        let no = p.surface.as_ref().unwrap().no;
        p.shown(no, 0);
        assert!(p.pending.is_none());
        let first = unsafe { std::slice::from_raw_parts(p.surface.as_ref().unwrap().ptr, 16) };
        assert_eq!(first, &[4u8; 16]);
        // an old surface's answer changes nothing
        p.shown(no + 1, 1);
        assert_eq!(p.busy, [true, true]);
    }

    #[test]
    fn errors_have_codes() {
        assert_eq!(error_code("re-input-password", "Wrong Password", ""), "password");
        assert_eq!(error_code("error", "Connection Error", "Remote desktop is offline"), "offline");
        assert_eq!(error_code("error", "Connection Error", "ID does not exist"), "unknown_id");
    }
}
