use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{CursorIcon, Fullscreen, Window, WindowAttributes, WindowId, WindowLevel};

use crate::renderer::Wgpu2dRenderer;
use crate::trusted_dialog::{
    ARMING_DELAY, DIALOG_HEIGHT, DIALOG_WIDTH, TRUSTED_WINDOW_TITLE, TrustedDialogState,
};
use crate::{
    CursorStyle, GuiError, GuiEvent, GuiEventKind, HostRequest, HostSignal, SharedGuiState,
    TrustedPromptDecision, WindowSnapshot,
};

const TRUSTED_TARGET_ID: i64 = -1;

struct GuestWindowEntry {
    window: Arc<Window>,
    pointer_pos: (i64, i64),
    mods: i64,
    fullscreen: bool,
}

struct ActiveTrustedPrompt {
    window: Arc<Window>,
    state: TrustedDialogState,
    reply: mpsc::Sender<TrustedPromptDecision>,
    pointer_pos: (f64, f64),
}

pub(crate) struct GuiApp {
    req_rx: mpsc::Receiver<HostRequest>,
    shared: Arc<SharedGuiState>,
    renderer: Option<Wgpu2dRenderer>,
    clipboard: Option<arboard::Clipboard>,
    guest_windows: BTreeMap<i64, GuestWindowEntry>,
    id_by_winit: BTreeMap<WindowId, i64>,
    next_win_id: i64,
    trusted_prompt: Option<ActiveTrustedPrompt>,
    started_at: Instant,
    worker_exit_code: Option<i32>,
}

impl GuiApp {
    pub fn new(req_rx: mpsc::Receiver<HostRequest>, shared: Arc<SharedGuiState>) -> Self {
        Self {
            req_rx,
            shared,
            renderer: None,
            clipboard: arboard::Clipboard::new().ok(),
            guest_windows: BTreeMap::new(),
            id_by_winit: BTreeMap::new(),
            next_win_id: 1,
            trusted_prompt: None,
            started_at: Instant::now(),
            worker_exit_code: None,
        }
    }

    pub fn worker_exit_code(&self) -> Option<i32> {
        self.worker_exit_code
    }

    fn timestamp_ms(&self) -> i64 {
        self.started_at.elapsed().as_millis() as i64
    }

    fn ensure_renderer(&mut self, event_loop: &ActiveEventLoop) -> &mut Wgpu2dRenderer {
        if self.renderer.is_none() {
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle(
                Box::new(event_loop.owned_display_handle()),
            ));
            self.renderer = Some(Wgpu2dRenderer::new(instance));
        }
        self.renderer.as_mut().unwrap()
    }

    fn refresh_session_focus(&self) {
        let mailbox = self.shared.mailbox.lock().unwrap();
        let any_focused =
            mailbox.snapshots.is_empty() || mailbox.snapshots.values().any(|snap| snap.focused);
        let prompt_open = self.trusted_prompt.is_some();
        self.shared
            .session_in_use
            .store(any_focused && !prompt_open, Ordering::Relaxed);
        drop(mailbox);
    }

    fn drain_requests(&mut self, event_loop: &ActiveEventLoop) {
        while let Ok(req) = self.req_rx.try_recv() {
            match req {
                HostRequest::OpenWindow { spec, reply } => {
                    let attrs = WindowAttributes::default()
                        .with_title(&spec.title)
                        .with_inner_size(LogicalSize::new(spec.width, spec.height))
                        .with_resizable(spec.flags.resizable)
                        .with_decorations(!spec.flags.borderless)
                        .with_fullscreen(
                            spec.flags
                                .fullscreen
                                .then_some(Fullscreen::Borderless(None)),
                        );
                    let res = match event_loop.create_window(attrs) {
                        Ok(w) => {
                            let win = Arc::new(w);
                            let win_id = self.next_win_id;
                            self.next_win_id += 1;
                            let winit_id = win.id();
                            let init_res = self.ensure_renderer(event_loop).create_window_target(
                                win_id,
                                Arc::clone(&win),
                                spec.flags.vsync,
                            );
                            match init_res {
                                Ok(()) => {
                                    let scale = (win.scale_factor() * 1000.0).round() as i64;
                                    let inner = win.inner_size();
                                    {
                                        let mut mb = self.shared.mailbox.lock().unwrap();
                                        mb.queues.insert(win_id, VecDeque::new());
                                        mb.snapshots.insert(
                                            win_id,
                                            WindowSnapshot {
                                                width: inner.width.max(1),
                                                height: inner.height.max(1),
                                                scale_milli: scale.max(100),
                                                focused: true,
                                            },
                                        );
                                    }
                                    self.id_by_winit.insert(winit_id, win_id);
                                    self.guest_windows.insert(
                                        win_id,
                                        GuestWindowEntry {
                                            window: win,
                                            pointer_pos: (0, 0),
                                            mods: 0,
                                            fullscreen: spec.flags.fullscreen,
                                        },
                                    );
                                    self.refresh_session_focus();
                                    Ok(win_id)
                                }
                                Err(e) => Err(e),
                            }
                        }
                        Err(_) => Err(GuiError::Io),
                    };
                    let _ = reply.send(res);
                }
                HostRequest::CloseWindow { win_id, reply } => {
                    let res = if let Some(entry) = self.guest_windows.remove(&win_id) {
                        self.id_by_winit.remove(&entry.window.id());
                        if let Some(r) = &mut self.renderer {
                            r.remove_target(win_id);
                        }
                        let mut mb = self.shared.mailbox.lock().unwrap();
                        mb.queues.remove(&win_id);
                        mb.snapshots.remove(&win_id);
                        mb.closed.insert(win_id);
                        self.shared.event_cv.notify_all();
                        drop(mb);
                        self.refresh_session_focus();
                        Ok(())
                    } else {
                        Err(GuiError::BadHandle)
                    };
                    let _ = reply.send(res);
                }
                HostRequest::SubmitFrame {
                    win_id,
                    cmds,
                    reply,
                } => {
                    let res = if let Some(r) = &mut self.renderer {
                        let mut fonts = self.shared.fonts.lock().unwrap();
                        r.submit_frame(win_id, &cmds, &mut fonts)
                    } else {
                        Err(GuiError::BadHandle)
                    };
                    let _ = reply.send(res);
                }
                HostRequest::UploadTexture {
                    win_id,
                    upload,
                    reply,
                } => {
                    let res = if let Some(r) = &mut self.renderer {
                        r.upload_texture(win_id, upload)
                    } else {
                        Err(GuiError::BadHandle)
                    };
                    let _ = reply.send(res);
                }
                HostRequest::FreeTexture {
                    win_id,
                    tex_id,
                    reply,
                } => {
                    let res = if let Some(r) = &mut self.renderer {
                        r.free_texture(win_id, tex_id)
                    } else {
                        Err(GuiError::BadHandle)
                    };
                    let _ = reply.send(res);
                }
                HostRequest::SetTitle {
                    win_id,
                    title,
                    reply,
                } => {
                    let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                        entry.window.set_title(&title);
                        Ok(())
                    } else {
                        Err(GuiError::BadHandle)
                    };
                    let _ = reply.send(res);
                }
                HostRequest::SetCursor {
                    win_id,
                    cursor,
                    reply,
                } => {
                    let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                        entry.window.set_cursor(map_cursor(cursor));
                        Ok(())
                    } else {
                        Err(GuiError::BadHandle)
                    };
                    let _ = reply.send(res);
                }
                HostRequest::SetFullscreen {
                    win_id,
                    enable,
                    reply,
                } => {
                    let res = if let Some(entry) = self.guest_windows.get_mut(&win_id) {
                        entry.fullscreen = enable;
                        entry
                            .window
                            .set_fullscreen(enable.then_some(Fullscreen::Borderless(None)));
                        Ok(())
                    } else {
                        Err(GuiError::BadHandle)
                    };
                    let _ = reply.send(res);
                }
                HostRequest::ClipboardGet { win_id, reply } => {
                    let res = if !self.guest_windows.contains_key(&win_id) {
                        Err(GuiError::BadHandle)
                    } else if let Some(cb) = &mut self.clipboard {
                        Ok(cb.get_text().unwrap_or_default())
                    } else {
                        Ok(String::new())
                    };
                    let _ = reply.send(res);
                }
                HostRequest::ClipboardSet {
                    win_id,
                    text,
                    reply,
                } => {
                    let res = if !self.guest_windows.contains_key(&win_id) {
                        Err(GuiError::BadHandle)
                    } else if let Some(cb) = &mut self.clipboard {
                        cb.set_text(text).map_err(|_| GuiError::Io)
                    } else {
                        Err(GuiError::Io)
                    };
                    let _ = reply.send(res);
                }
                HostRequest::OpenTrustedPrompt { req, reply } => {
                    // Anti-hijacking invariant: force-exit guest fullscreen & AlwaysOnTop, suppress guest inputs.
                    for entry in self.guest_windows.values_mut() {
                        if entry.fullscreen {
                            entry.fullscreen = false;
                            entry.window.set_fullscreen(None);
                        }
                        entry.window.set_window_level(WindowLevel::Normal);
                    }
                    let attrs = WindowAttributes::default()
                        .with_title(TRUSTED_WINDOW_TITLE)
                        .with_inner_size(LogicalSize::new(DIALOG_WIDTH, DIALOG_HEIGHT))
                        .with_resizable(false)
                        .with_window_level(WindowLevel::AlwaysOnTop);
                    match event_loop.create_window(attrs) {
                        Ok(w) => {
                            let win = Arc::new(w);
                            if self
                                .ensure_renderer(event_loop)
                                .create_window_target(TRUSTED_TARGET_ID, Arc::clone(&win), true)
                                .is_ok()
                            {
                                let state = TrustedDialogState::new(req, Instant::now());
                                self.trusted_prompt = Some(ActiveTrustedPrompt {
                                    window: Arc::clone(&win),
                                    state,
                                    reply,
                                    pointer_pos: (0.0, 0.0),
                                });
                                self.refresh_session_focus();
                                win.request_redraw();
                            } else {
                                let _ = reply.send(TrustedPromptDecision::Deny);
                            }
                        }
                        Err(_) => {
                            let _ = reply.send(TrustedPromptDecision::Deny);
                        }
                    }
                }
            }
        }
    }

    fn resolve_trusted_prompt(&mut self, decision: TrustedPromptDecision) {
        if let Some(prompt) = self.trusted_prompt.take() {
            if let Some(r) = &mut self.renderer {
                r.remove_target(TRUSTED_TARGET_ID);
            }
            let _ = prompt.reply.send(decision);
            self.refresh_session_focus();
        }
    }

    fn render_trusted_prompt(&mut self) {
        let Some(prompt) = self.trusted_prompt.as_ref() else {
            return;
        };
        let cmds = prompt.state.build_draw_commands(Instant::now());
        if let Some(r) = &mut self.renderer {
            let mut fonts = self.shared.fonts.lock().unwrap();
            let _ = r.submit_frame(TRUSTED_TARGET_ID, &cmds, &mut fonts);
        }
        if !prompt.state.is_armed(Instant::now()) {
            prompt.window.request_redraw();
        }
    }
}

impl ApplicationHandler<HostSignal> for GuiApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.drain_requests(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: HostSignal) {
        match event {
            HostSignal::Wake => self.drain_requests(event_loop),
            HostSignal::WorkerFinished(code) => {
                self.worker_exit_code = Some(code);
                self.resolve_trusted_prompt(TrustedPromptDecision::Deny);
                self.guest_windows.clear();
                self.id_by_winit.clear();
                event_loop.exit();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.drain_requests(event_loop);
        if let Some(prompt) = &self.trusted_prompt
            && !prompt.state.is_armed(Instant::now())
        {
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + ARMING_DELAY));
            prompt.window.request_redraw();
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        self.drain_requests(event_loop);
        let ts = self.timestamp_ms();

        // Trusted Host Window events are handled strictly out-of-band.
        if let Some(prompt) = self.trusted_prompt.as_mut()
            && prompt.window.id() == window_id
        {
            let now = Instant::now();
            match event {
                WindowEvent::CloseRequested => {
                    self.resolve_trusted_prompt(TrustedPromptDecision::Deny);
                }
                WindowEvent::RedrawRequested => {
                    self.render_trusted_prompt();
                }
                WindowEvent::Resized(size) => {
                    if let Some(r) = &mut self.renderer {
                        r.resize_target(TRUSTED_TARGET_ID, size.width, size.height);
                    }
                    prompt.window.request_redraw();
                }
                WindowEvent::CursorMoved { position, .. } => {
                    let scale = prompt.window.scale_factor().max(0.1);
                    prompt.pointer_pos = (position.x / scale, position.y / scale);
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                } => {
                    let (px, py) = prompt.pointer_pos;
                    if let Some(decision) = prompt.state.handle_click(px, py, now) {
                        self.resolve_trusted_prompt(decision);
                    }
                }
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            logical_key,
                            state: ElementState::Pressed,
                            ..
                        },
                    ..
                } => {
                    if let Some(decision) = prompt.state.handle_key(&logical_key, now) {
                        self.resolve_trusted_prompt(decision);
                    } else {
                        prompt.window.request_redraw();
                    }
                }
                _ => {}
            }
            return;
        }

        let Some(&win_id) = self.id_by_winit.get(&window_id) else {
            return;
        };
        let prompt_active = self.trusted_prompt.is_some();

        match event {
            WindowEvent::CloseRequested => {
                self.shared.push_event(
                    win_id,
                    GuiEvent {
                        kind: GuiEventKind::CloseRequested,
                        params: [0; 6],
                        timestamp_ms: ts,
                    },
                );
            }
            WindowEvent::Resized(size) => {
                if let Some(r) = &mut self.renderer {
                    r.resize_target(win_id, size.width, size.height);
                }
                let scale_milli = self
                    .guest_windows
                    .get(&win_id)
                    .map(|e| (e.window.scale_factor() * 1000.0).round() as i64)
                    .unwrap_or(1000);
                {
                    let mut mb = self.shared.mailbox.lock().unwrap();
                    if let Some(snap) = mb.snapshots.get_mut(&win_id) {
                        snap.width = size.width.max(1);
                        snap.height = size.height.max(1);
                        snap.scale_milli = scale_milli;
                    }
                }
                self.shared.push_event(
                    win_id,
                    GuiEvent {
                        kind: GuiEventKind::Resized,
                        params: [
                            i64::from(size.width),
                            i64::from(size.height),
                            scale_milli,
                            0,
                            0,
                            0,
                        ],
                        timestamp_ms: ts,
                    },
                );
            }
            WindowEvent::Focused(focused) => {
                {
                    let mut mb = self.shared.mailbox.lock().unwrap();
                    if let Some(snap) = mb.snapshots.get_mut(&win_id) {
                        snap.focused = focused;
                    }
                }
                self.refresh_session_focus();
                self.shared.push_event(
                    win_id,
                    GuiEvent {
                        kind: GuiEventKind::FocusChanged,
                        params: [i64::from(focused), 0, 0, 0, 0, 0],
                        timestamp_ms: ts,
                    },
                );
            }
            // While Trusted Elevation Dialog is open, suppress ALL guest input events!
            _ if prompt_active => {}
            WindowEvent::ModifiersChanged(mods) => {
                if let Some(entry) = self.guest_windows.get_mut(&win_id) {
                    let s = mods.state();
                    entry.mods = i64::from(s.shift_key())
                        + i64::from(s.control_key()) * 3
                        + i64::from(s.alt_key()) * 9
                        + i64::from(s.super_key()) * 27;
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(entry) = self.guest_windows.get_mut(&win_id) {
                    let scale = entry.window.scale_factor().max(0.1);
                    let x = (position.x / scale).round() as i64;
                    let y = (position.y / scale).round() as i64;
                    entry.pointer_pos = (x, y);
                    self.shared.push_event(
                        win_id,
                        GuiEvent {
                            kind: GuiEventKind::PointerMove,
                            params: [x, y, 0, 0, 0, 0],
                            timestamp_ms: ts,
                        },
                    );
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(entry) = self.guest_windows.get(&win_id) {
                    let btn = match button {
                        MouseButton::Left => 0,
                        MouseButton::Right => 1,
                        MouseButton::Middle => 2,
                        MouseButton::Back => 3,
                        MouseButton::Forward => 4,
                        MouseButton::Other(n) => 10 + i64::from(n),
                    };
                    let pressed = i64::from(state == ElementState::Pressed);
                    let (x, y) = entry.pointer_pos;
                    self.shared.push_event(
                        win_id,
                        GuiEvent {
                            kind: GuiEventKind::PointerButton,
                            params: [btn, pressed, x, y, entry.mods, 0],
                            timestamp_ms: ts,
                        },
                    );
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(entry) = self.guest_windows.get(&win_id) {
                    let (dx, dy) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => (
                            (f64::from(x) * 1000.0) as i64,
                            (f64::from(y) * 1000.0) as i64,
                        ),
                        MouseScrollDelta::PixelDelta(pos) => {
                            ((pos.x * 1000.0) as i64, (pos.y * 1000.0) as i64)
                        }
                    };
                    let (x, y) = entry.pointer_pos;
                    self.shared.push_event(
                        win_id,
                        GuiEvent {
                            kind: GuiEventKind::Scroll,
                            params: [dx, dy, x, y, 0, 0],
                            timestamp_ms: ts,
                        },
                    );
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let Some(entry) = self.guest_windows.get(&win_id) {
                    let code = match event.physical_key {
                        winit::keyboard::PhysicalKey::Code(c) => c as i64,
                        winit::keyboard::PhysicalKey::Unidentified(_) => -1,
                    };
                    let pressed = i64::from(event.state == ElementState::Pressed);
                    let repeat = i64::from(event.repeat);
                    self.shared.push_event(
                        win_id,
                        GuiEvent {
                            kind: GuiEventKind::Key,
                            params: [code, pressed, repeat, entry.mods, 0, 0],
                            timestamp_ms: ts,
                        },
                    );
                    if event.state == ElementState::Pressed
                        && let Some(text) = event.text
                    {
                        for ch in text.chars() {
                            self.shared.push_event(
                                win_id,
                                GuiEvent {
                                    kind: GuiEventKind::TextInput,
                                    params: [i64::from(ch as u32), entry.mods, 0, 0, 0, 0],
                                    timestamp_ms: ts,
                                },
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn map_cursor(cursor: CursorStyle) -> CursorIcon {
    match cursor {
        CursorStyle::Default => CursorIcon::Default,
        CursorStyle::Pointer => CursorIcon::Pointer,
        CursorStyle::Text => CursorIcon::Text,
        CursorStyle::Crosshair => CursorIcon::Crosshair,
        CursorStyle::NotAllowed => CursorIcon::NotAllowed,
    }
}

// Keep Arc/Mutex imported cleanly if future features need it; avoid unused warning.
#[allow(dead_code)]
fn _unused_sync_marker(_: Mutex<()>) {}
