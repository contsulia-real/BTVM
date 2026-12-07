#![forbid(unsafe_code)]
//! Native `winit` + `wgpu` 2D command compositor and out-of-band Trusted Elevation UI for BTVM.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use winit::event_loop::{EventLoop, EventLoopProxy};

mod app;
mod font;
mod renderer;
#[cfg(test)]
mod tests;
mod trusted_dialog;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowFlags {
    pub resizable: bool,
    pub vsync: bool,
    pub fullscreen: bool,
    pub borderless: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowSpec {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub flags: WindowFlags,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorStyle {
    Default,
    Pointer,
    Text,
    Crosshair,
    NotAllowed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum GuiEventKind {
    CloseRequested = 1,
    Resized = 2,
    FocusChanged = 3,
    PointerMove = 4,
    PointerButton = 5,
    Scroll = 6,
    Key = 7,
    TextInput = 8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GuiEvent {
    pub kind: GuiEventKind,
    pub params: [i64; 6],
    pub timestamp_ms: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DrawCmd {
    Clear {
        rgba: u32,
    },
    FillRect {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        rgba: u32,
        radius: i64,
    },
    StrokeRect {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        rgba: u32,
        thickness: i64,
        radius: i64,
    },
    Line {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
        rgba: u32,
        thickness: i64,
    },
    PushClip {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
    },
    PopClip,
    DrawText {
        x: i64,
        y: i64,
        text: String,
        size_px: u32,
        rgba: u32,
        style: u32,
    },
    BlitTexture {
        tex_id: i64,
        dst_x: i64,
        dst_y: i64,
        dst_w: i64,
        dst_h: i64,
        src_x: i64,
        src_y: i64,
        src_w: i64,
        src_h: i64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextureUpload {
    pub tex_id: i64,
    pub width: u32,
    pub height: u32,
    pub rgba8: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextMetrics {
    pub width_px: i64,
    pub height_px: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuiError {
    BadHandle,
    InvalidArg,
    Io,
}

/// Strictly objective prompt payload passed to the out-of-band Trusted Elevation Dialog.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrustedPromptRequest {
    pub pkg_name: Option<String>,
    pub pkg_version: Option<String>,
    pub content_hash_short: Option<String>,
    pub display_scope: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrustedPromptDecision {
    Always,
    WhileInUse,
    Once,
    Deny,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowSnapshot {
    pub width: u32,
    pub height: u32,
    pub scale_milli: i64,
    pub focused: bool,
}

pub(crate) struct EventMailbox {
    pub queues: BTreeMap<i64, VecDeque<GuiEvent>>,
    pub snapshots: BTreeMap<i64, WindowSnapshot>,
    pub closed: HashSet<i64>,
}

impl EventMailbox {
    fn new() -> Self {
        Self {
            queues: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            closed: HashSet::new(),
        }
    }
}

pub(crate) struct SharedGuiState {
    pub session_in_use: AtomicBool,
    pub mailbox: Mutex<EventMailbox>,
    pub event_cv: Condvar,
    pub fonts: Mutex<font::FontCache>,
}

impl SharedGuiState {
    fn new() -> Self {
        Self {
            session_in_use: AtomicBool::new(true),
            mailbox: Mutex::new(EventMailbox::new()),
            event_cv: Condvar::new(),
            fonts: Mutex::new(font::FontCache::new()),
        }
    }

    pub(crate) fn push_event(&self, win_id: i64, event: GuiEvent) {
        let mut guard = self.mailbox.lock().unwrap();
        if let Some(q) = guard.queues.get_mut(&win_id) {
            q.push_back(event);
            self.event_cv.notify_all();
        }
    }
}

pub(crate) enum HostRequest {
    OpenWindow {
        spec: WindowSpec,
        reply: mpsc::Sender<Result<i64, GuiError>>,
    },
    CloseWindow {
        win_id: i64,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SubmitFrame {
        win_id: i64,
        cmds: Vec<DrawCmd>,
        reply: mpsc::Sender<Result<i64, GuiError>>,
    },
    UploadTexture {
        win_id: i64,
        upload: TextureUpload,
        reply: mpsc::Sender<Result<i64, GuiError>>,
    },
    FreeTexture {
        win_id: i64,
        tex_id: i64,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetTitle {
        win_id: i64,
        title: String,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetCursor {
        win_id: i64,
        cursor: CursorStyle,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetFullscreen {
        win_id: i64,
        enable: bool,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    ClipboardGet {
        win_id: i64,
        reply: mpsc::Sender<Result<String, GuiError>>,
    },
    ClipboardSet {
        win_id: i64,
        text: String,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    OpenTrustedPrompt {
        req: TrustedPromptRequest,
        reply: mpsc::Sender<TrustedPromptDecision>,
    },
}

#[derive(Debug)]
pub(crate) enum HostSignal {
    Wake,
    WorkerFinished(i32),
}

/// Thread-safe handle held by the VM host on a background worker thread.
#[derive(Clone)]
pub struct GuiBackendHandle {
    req_tx: mpsc::Sender<HostRequest>,
    proxy: EventLoopProxy<HostSignal>,
    shared: Arc<SharedGuiState>,
}

impl GuiBackendHandle {
    fn send_and_recv<T>(&self, build: impl FnOnce(mpsc::Sender<T>) -> HostRequest) -> Option<T> {
        let (tx, rx) = mpsc::channel();
        self.req_tx.send(build(tx)).ok()?;
        let _ = self.proxy.send_event(HostSignal::Wake);
        rx.recv().ok()
    }

    pub fn is_session_in_use(&self) -> bool {
        self.shared.session_in_use.load(Ordering::Relaxed)
    }

    pub fn wait_for_events(&self, timeout_ms: u64) -> bool {
        let mut guard = self.shared.mailbox.lock().unwrap();
        if guard.queues.values().any(|q| !q.is_empty()) {
            return true;
        }
        if timeout_ms == 0 {
            return false;
        }
        let (after, _) = self
            .shared
            .event_cv
            .wait_timeout(guard, Duration::from_millis(timeout_ms))
            .unwrap();
        guard = after;
        guard.queues.values().any(|q| !q.is_empty())
    }

    pub fn open_window(&self, spec: WindowSpec) -> Result<i64, GuiError> {
        self.send_and_recv(|reply| HostRequest::OpenWindow { spec, reply })
            .unwrap_or(Err(GuiError::Io))
    }

    pub fn close_window(&self, win_id: i64) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::CloseWindow { win_id, reply })
            .unwrap_or(Err(GuiError::Io))
    }

    pub fn poll_events(
        &self,
        win_id: i64,
        max_events: usize,
    ) -> Result<Option<(Vec<GuiEvent>, usize)>, GuiError> {
        let mut guard = self.shared.mailbox.lock().unwrap();
        let Some(queue) = guard.queues.get_mut(&win_id) else {
            return Err(GuiError::BadHandle);
        };
        if queue.is_empty() {
            return Ok(None);
        }
        let count = max_events.min(queue.len());
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(ev) = queue.pop_front() {
                out.push(ev);
            }
        }
        let remaining = queue.len();
        Ok(Some((out, remaining)))
    }

    pub fn submit_frame(&self, win_id: i64, cmds: Vec<DrawCmd>) -> Result<i64, GuiError> {
        self.send_and_recv(|reply| HostRequest::SubmitFrame {
            win_id,
            cmds,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn upload_texture(&self, win_id: i64, upload: TextureUpload) -> Result<i64, GuiError> {
        self.send_and_recv(|reply| HostRequest::UploadTexture {
            win_id,
            upload,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn free_texture(&self, win_id: i64, tex_id: i64) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::FreeTexture {
            win_id,
            tex_id,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn measure_text(
        &self,
        win_id: i64,
        text: &str,
        size_px: u32,
        style: u32,
    ) -> Result<TextMetrics, GuiError> {
        {
            let guard = self.shared.mailbox.lock().unwrap();
            if !guard.snapshots.contains_key(&win_id) {
                return Err(GuiError::BadHandle);
            }
        }
        let mut fonts = self.shared.fonts.lock().unwrap();
        Ok(fonts.measure_text(text, size_px, style))
    }

    pub fn get_size(&self, win_id: i64) -> Result<(i64, i64), GuiError> {
        let guard = self.shared.mailbox.lock().unwrap();
        let snap = guard.snapshots.get(&win_id).ok_or(GuiError::BadHandle)?;
        Ok((i64::from(snap.width), i64::from(snap.height)))
    }

    pub fn get_scale_and_focus(&self, win_id: i64) -> Result<(i64, i64), GuiError> {
        let guard = self.shared.mailbox.lock().unwrap();
        let snap = guard.snapshots.get(&win_id).ok_or(GuiError::BadHandle)?;
        Ok((snap.scale_milli, i64::from(snap.focused)))
    }

    pub fn set_title(&self, win_id: i64, title: String) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetTitle {
            win_id,
            title,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn set_cursor(&self, win_id: i64, cursor: CursorStyle) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetCursor {
            win_id,
            cursor,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn set_fullscreen(&self, win_id: i64, enable: bool) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetFullscreen {
            win_id,
            enable,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn clipboard_get(&self, win_id: i64) -> Result<String, GuiError> {
        self.send_and_recv(|reply| HostRequest::ClipboardGet { win_id, reply })
            .unwrap_or(Err(GuiError::Io))
    }

    pub fn clipboard_set(&self, win_id: i64, text: String) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::ClipboardSet {
            win_id,
            text,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn request_trusted_prompt(&self, req: TrustedPromptRequest) -> TrustedPromptDecision {
        self.send_and_recv(|reply| HostRequest::OpenTrustedPrompt { req, reply })
            .unwrap_or(TrustedPromptDecision::Deny)
    }
}

/// Hosts the OS `winit` event loop on the calling (main) thread while running `worker` in parallel.
pub fn run_gui_main_thread<F>(worker: F) -> Result<i32, String>
where
    F: FnOnce(GuiBackendHandle) -> i32 + Send + 'static,
{
    let event_loop = EventLoop::<HostSignal>::with_user_event()
        .build()
        .map_err(|e| format!("failed to initialize GUI event loop: {e}"))?;
    let proxy = event_loop.create_proxy();
    let worker_proxy = proxy.clone();
    let (req_tx, req_rx) = mpsc::channel();
    let shared = Arc::new(SharedGuiState::new());

    let handle = GuiBackendHandle {
        req_tx,
        proxy,
        shared: Arc::clone(&shared),
    };

    let join = thread::spawn(move || {
        let code = worker(handle);
        let _ = worker_proxy.send_event(HostSignal::WorkerFinished(code));
        code
    });

    let mut gui_app = app::GuiApp::new(req_rx, shared);
    event_loop
        .run_app(&mut gui_app)
        .map_err(|e| format!("GUI event loop exited with error: {e}"))?;

    let app_exit = gui_app.worker_exit_code();
    let joined_code = join.join().unwrap_or(1);
    Ok(app_exit.unwrap_or(joined_code))
}
