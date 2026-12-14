#![forbid(unsafe_code)]
//! Native `winit` + `wgpu` 2D command compositor and In-Window Trusted Elevation Overlay for BTVM.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use winit::event_loop::{EventLoop, EventLoopProxy};

mod app;
mod font;
mod protocol;
mod renderer;
#[cfg(test)]
mod tests;
mod trusted_dialog;

pub use protocol::{
    BackdropMode, CursorStyle, DrawCmd, GuiError, GuiEvent, GuiEventKind, ResizeDirection,
    TextMetrics, TextureUpload, TrustedPromptDecision, TrustedPromptRequest, WindowFlags,
    WindowSpec,
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowSnapshot {
    pub width: u32,
    pub height: u32,
    pub scale_milli: i64,
    pub focused: bool,
    pub maximized: bool,
    pub minimized: bool,
    pub fullscreen: bool,
    pub prefers_dark: bool,
    pub reduced_motion: bool,
}

impl WindowSnapshot {
    pub fn state_bits(self) -> i64 {
        i64::from(self.maximized)
            + i64::from(self.minimized) * 3
            + i64::from(self.fullscreen) * 9
            + i64::from(self.focused) * 27
            + i64::from(self.prefers_dark) * 81
            + i64::from(self.reduced_motion) * 243
    }
}

pub(crate) struct EventMailbox {
    pub queues: BTreeMap<i64, VecDeque<GuiEvent>>,
    pub snapshots: BTreeMap<i64, WindowSnapshot>,
    pub closed: HashSet<i64>,
    pub latest_resize_seq: BTreeMap<i64, u64>,
    pub polled_resize_seq: BTreeMap<i64, u64>,
}

impl EventMailbox {
    fn new() -> Self {
        Self {
            queues: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            closed: HashSet::new(),
            latest_resize_seq: BTreeMap::new(),
            polled_resize_seq: BTreeMap::new(),
        }
    }
}

pub(crate) struct SharedGuiState {
    pub session_in_use: AtomicBool,
    pub prompt_wake: AtomicBool,
    pub mailbox: Mutex<EventMailbox>,
    pub event_cv: Condvar,
    pub fonts: Mutex<font::FontCache>,
}

impl SharedGuiState {
    fn new() -> Self {
        Self {
            session_in_use: AtomicBool::new(true),
            prompt_wake: AtomicBool::new(false),
            mailbox: Mutex::new(EventMailbox::new()),
            event_cv: Condvar::new(),
            fonts: Mutex::new(font::FontCache::new()),
        }
    }

    pub(crate) fn push_event(&self, win_id: i64, event: GuiEvent) {
        let mut guard = self.mailbox.lock().unwrap();
        if let Some(q) = guard.queues.get_mut(&win_id) {
            if event.kind == GuiEventKind::PointerMove
                && let Some(back) = q.back_mut()
                && back.kind == GuiEventKind::PointerMove
            {
                *back = event;
            } else {
                q.push_back(event);
            }
            self.event_cv.notify_all();
        }
    }

    pub(crate) fn push_resize_event(&self, win_id: i64, event: GuiEvent) -> u64 {
        let mut guard = self.mailbox.lock().unwrap();
        let next_seq = guard.latest_resize_seq.get(&win_id).copied().unwrap_or(0) + 1;
        guard.latest_resize_seq.insert(win_id, next_seq);
        if let Some(q) = guard.queues.get_mut(&win_id) {
            q.retain(|ev| ev.kind != GuiEventKind::Resized);
            q.push_back(event);
            self.event_cv.notify_all();
        }
        next_seq
    }

    pub(crate) fn polled_resize_seq(&self, win_id: i64) -> u64 {
        self.mailbox
            .lock()
            .unwrap()
            .polled_resize_seq
            .get(&win_id)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn poll_events(
        &self,
        win_id: i64,
        max_events: usize,
    ) -> Result<Option<(Vec<GuiEvent>, usize)>, GuiError> {
        let mut guard = self.mailbox.lock().unwrap();
        let Some(queue) = guard.queues.get_mut(&win_id) else {
            return Err(GuiError::BadHandle);
        };
        if queue.is_empty() {
            return Ok(None);
        }
        let count = max_events.min(queue.len());
        let mut out = Vec::with_capacity(count);
        let mut popped_resize = false;
        for _ in 0..count {
            if let Some(ev) = queue.pop_front() {
                if ev.kind == GuiEventKind::Resized {
                    popped_resize = true;
                }
                out.push(ev);
            }
        }
        let remaining = queue.len();
        let has_remaining_resize = queue.iter().any(|ev| ev.kind == GuiEventKind::Resized);
        if popped_resize && !has_remaining_resize {
            let latest = guard.latest_resize_seq.get(&win_id).copied().unwrap_or(0);
            guard.polled_resize_seq.insert(win_id, latest);
        }
        Ok(Some((out, remaining)))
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
    DragWindow {
        win_id: i64,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    DragResize {
        win_id: i64,
        dir: ResizeDirection,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetMinimized {
        win_id: i64,
        enable: bool,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetMaximized {
        win_id: i64,
        enable: bool,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetMinSize {
        win_id: i64,
        min_w: u32,
        min_h: u32,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetMaxSize {
        win_id: i64,
        max_w: u32,
        max_h: u32,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetBackdrop {
        win_id: i64,
        mode: BackdropMode,
        #[allow(dead_code)]
        corner_radius: u32,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    SetImeCursor {
        win_id: i64,
        x: i64,
        y: i64,
        reply: mpsc::Sender<Result<(), GuiError>>,
    },
    OpenTrustedPrompt {
        req: TrustedPromptRequest,
        target_spec: Option<WindowSpec>,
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
        if self.shared.prompt_wake.swap(false, Ordering::AcqRel)
            || guard.queues.values().any(|q| !q.is_empty())
        {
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
        self.shared.prompt_wake.swap(false, Ordering::AcqRel)
            || guard.queues.values().any(|q| !q.is_empty())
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
        self.shared.poll_events(win_id, max_events)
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

    pub fn get_window_state(&self, win_id: i64) -> Result<i64, GuiError> {
        let guard = self.shared.mailbox.lock().unwrap();
        let snap = guard.snapshots.get(&win_id).ok_or(GuiError::BadHandle)?;
        Ok(snap.state_bits())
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

    pub fn drag_window(&self, win_id: i64) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::DragWindow { win_id, reply })
            .unwrap_or(Err(GuiError::Io))
    }

    pub fn drag_resize(&self, win_id: i64, dir: ResizeDirection) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::DragResize { win_id, dir, reply })
            .unwrap_or(Err(GuiError::Io))
    }

    pub fn set_minimized(&self, win_id: i64, enable: bool) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetMinimized {
            win_id,
            enable,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn set_maximized(&self, win_id: i64, enable: bool) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetMaximized {
            win_id,
            enable,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn set_min_size(&self, win_id: i64, min_w: u32, min_h: u32) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetMinSize {
            win_id,
            min_w,
            min_h,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn set_max_size(&self, win_id: i64, max_w: u32, max_h: u32) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetMaxSize {
            win_id,
            max_w,
            max_h,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn set_backdrop(
        &self,
        win_id: i64,
        mode: BackdropMode,
        corner_radius: u32,
    ) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetBackdrop {
            win_id,
            mode,
            corner_radius,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn set_ime_cursor(&self, win_id: i64, x: i64, y: i64) -> Result<(), GuiError> {
        self.send_and_recv(|reply| HostRequest::SetImeCursor {
            win_id,
            x,
            y,
            reply,
        })
        .unwrap_or(Err(GuiError::Io))
    }

    pub fn request_trusted_prompt(&self, req: TrustedPromptRequest) -> TrustedPromptDecision {
        self.send_and_recv(|reply| HostRequest::OpenTrustedPrompt {
            req,
            target_spec: None,
            reply,
        })
        .unwrap_or(TrustedPromptDecision::Deny)
    }

    pub fn start_trusted_prompt(
        &self,
        req: TrustedPromptRequest,
    ) -> mpsc::Receiver<TrustedPromptDecision> {
        let (reply, rx) = mpsc::channel();
        if self
            .req_tx
            .send(HostRequest::OpenTrustedPrompt {
                req,
                target_spec: None,
                reply,
            })
            .is_ok()
        {
            let _ = self.proxy.send_event(HostSignal::Wake);
        }
        rx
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
