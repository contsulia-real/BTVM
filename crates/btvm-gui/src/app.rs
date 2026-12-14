use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{CursorIcon, Theme, Window, WindowId};

use crate::font::FontCache;
use crate::renderer::{Wgpu2dRenderer, configure_instance_descriptor, physical_to_guest_logical};
use crate::trusted_dialog::TrustedDialogState;
use crate::{
    GuiError, GuiEvent, GuiEventKind, HostRequest, HostSignal, SharedGuiState,
    TrustedPromptDecision, WindowSnapshot,
};

mod prompt_events;
mod requests;

pub(super) const TRUSTED_TARGET_ID: i64 = -1;
const RESIZE_SYNC_BUDGET: Duration = Duration::from_millis(40);

pub(super) struct GuestWindowEntry {
    pub window: Arc<Window>,
    pub pointer_pos: (i64, i64),
    pub mods: i64,
    pub fullscreen: bool,
    pub last_phys_size: (u32, u32),
    pub last_scale_milli: i64,
    pub staged_resize_seq: u64,
    pub consecutive_resize_timeouts: u8,
    pub pending_submit_replies: Vec<(mpsc::Sender<Result<i64, GuiError>>, i64)>,
}

pub(super) struct ActiveTrustedPrompt {
    pub target_win_id: i64,
    pub window: Arc<Window>,
    pub owns_bootstrap_window: bool,
    pub keep_window_on_allow: bool,
    pub saved_size: Option<(u32, u32)>,
    pub was_minimized: bool,
    pub was_armed: bool,
    pub last_appbar_click: Option<(Instant, f64, f64)>,
    pub state: TrustedDialogState,
    pub reply: mpsc::Sender<TrustedPromptDecision>,
    pub pointer_pos: (f64, f64),
}

impl ActiveTrustedPrompt {
    fn build_overlay_cmds(
        &self,
        sw: i64,
        sh: i64,
        is_dark: bool,
        now: Instant,
        fonts: &mut FontCache,
    ) -> Vec<crate::DrawCmd> {
        self.state
            .build_overlay_commands(sw, sh, is_dark, now, Some(fonts))
    }

    fn build_bootstrap_cmds(&self, now: Instant, fonts: &mut FontCache) -> Vec<crate::DrawCmd> {
        let scale = self.window.scale_factor().max(0.1);
        let inner = self.window.inner_size();
        let sw = i64::from(physical_to_guest_logical(inner.width, scale));
        let sh = i64::from(physical_to_guest_logical(inner.height, scale));
        let is_dark = self.window.theme() == Some(Theme::Dark);
        let mut cmds = vec![crate::DrawCmd::FillRect {
            x: 0,
            y: 0,
            w: sw,
            h: sh,
            rgba: if is_dark { 0x1412_18FF } else { 0xFEF7_FFFF },
            radius: 0,
        }];
        cmds.extend(self.build_overlay_cmds(sw, sh, is_dark, now, fonts));
        cmds
    }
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
    staged_window: Option<(Arc<Window>, i64)>,
    syncing_resize_win: Option<i64>,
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
            staged_window: None,
            syncing_resize_win: None,
            started_at: Instant::now(),
            worker_exit_code: None,
        }
    }

    pub fn worker_exit_code(&self) -> Option<i32> {
        self.worker_exit_code
    }

    pub(super) fn timestamp_ms(&self) -> i64 {
        self.started_at.elapsed().as_millis() as i64
    }

    pub(super) fn ensure_renderer(&mut self, event_loop: &ActiveEventLoop) -> &mut Wgpu2dRenderer {
        if self.renderer.is_none() {
            let mut desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
                event_loop.owned_display_handle(),
            ));
            let dx12_visual = configure_instance_descriptor(&mut desc);
            let instance = wgpu::Instance::new(desc);
            self.renderer = Some(Wgpu2dRenderer::new(instance, dx12_visual));
        }
        self.renderer.as_mut().unwrap()
    }

    pub(super) fn refresh_session_focus(&self) {
        let mailbox = self.shared.mailbox.lock().unwrap();
        let any_focused =
            mailbox.snapshots.is_empty() || mailbox.snapshots.values().any(|snap| snap.focused);
        let prompt_open = self.trusted_prompt.is_some();
        self.shared
            .session_in_use
            .store(any_focused && !prompt_open, Ordering::Relaxed);
        drop(mailbox);
    }

    pub(super) fn update_snapshot_and_notify(
        &self,
        win_id: i64,
        update: impl FnOnce(&mut WindowSnapshot),
    ) {
        let ts = self.timestamp_ms();
        let changed = {
            let mut mb = self.shared.mailbox.lock().unwrap();
            if let Some(snap) = mb.snapshots.get_mut(&win_id) {
                let prev = snap.state_bits();
                update(snap);
                let next = snap.state_bits();
                (prev != next).then_some(next)
            } else {
                None
            }
        };
        if let Some(bits) = changed {
            self.shared.push_event(
                win_id,
                GuiEvent {
                    kind: GuiEventKind::WindowStateChanged,
                    params: [bits, 0, 0, 0, 0, 0],
                    timestamp_ms: ts,
                },
            );
        }
    }

    fn drain_requests(&mut self, event_loop: &ActiveEventLoop) {
        while let Ok(req) = self.req_rx.try_recv() {
            self.handle_request(event_loop, req);
        }
    }

    fn flush_submit_replies(&mut self, win_id: i64, res: Result<(), GuiError>) {
        if let Some(entry) = self.guest_windows.get_mut(&win_id) {
            for (tx, seq) in entry.pending_submit_replies.drain(..) {
                let _ = tx.send(res.map(|()| seq));
            }
        }
    }

    fn handle_guest_resize(
        &mut self,
        event_loop: &ActiveEventLoop,
        win_id: i64,
        width: u32,
        height: u32,
        scale_factor: f64,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let scale = scale_factor.max(0.1);
        let scale_milli = (scale * 1000.0).round().max(100.0) as i64;
        let is_maximized = self
            .guest_windows
            .get(&win_id)
            .is_some_and(|e| e.window.is_maximized());
        let same_size = self.guest_windows.get(&win_id).is_some_and(|e| {
            e.last_phys_size == (width, height) && e.last_scale_milli == scale_milli
        });
        let same_max = self
            .shared
            .mailbox
            .lock()
            .unwrap()
            .snapshots
            .get(&win_id)
            .is_some_and(|s| s.maximized == is_maximized);
        if same_size && same_max {
            return;
        }

        if let Some(entry) = self.guest_windows.get_mut(&win_id) {
            entry.last_phys_size = (width, height);
            entry.last_scale_milli = scale_milli;
        }
        self.flush_submit_replies(win_id, Ok(()));
        if let Some(r) = &mut self.renderer {
            r.resize_target(win_id, width, height, scale);
        }
        let logical_w = physical_to_guest_logical(width, scale);
        let logical_h = physical_to_guest_logical(height, scale);
        if !same_max && let Some(entry) = self.guest_windows.get(&win_id) {
            requests::apply_window_corner_preference(&entry.window, is_maximized, entry.fullscreen);
        }
        {
            let mut mb = self.shared.mailbox.lock().unwrap();
            if let Some(snap) = mb.snapshots.get_mut(&win_id) {
                snap.width = logical_w;
                snap.height = logical_h;
                snap.scale_milli = scale_milli;
            }
        }
        self.update_snapshot_and_notify(win_id, |s| s.maximized = is_maximized);

        let seq = self.shared.push_resize_event(
            win_id,
            GuiEvent {
                kind: GuiEventKind::Resized,
                params: [
                    i64::from(logical_w),
                    i64::from(logical_h),
                    scale_milli,
                    0,
                    0,
                    0,
                ],
                timestamp_ms: self.timestamp_ms(),
            },
        );

        let should_wait = self
            .guest_windows
            .get(&win_id)
            .is_some_and(|e| e.consecutive_resize_timeouts < 4);
        if should_wait {
            let prev_sync = self.syncing_resize_win;
            self.syncing_resize_win = Some(win_id);
            let deadline = Instant::now() + RESIZE_SYNC_BUDGET;
            while self
                .guest_windows
                .get(&win_id)
                .is_some_and(|e| e.staged_resize_seq < seq)
            {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.req_rx.recv_timeout(remaining) {
                    Ok(req) => self.handle_request(event_loop, req),
                    Err(_) => break,
                }
            }
            self.syncing_resize_win = prev_sync;
            if let Some(entry) = self.guest_windows.get_mut(&win_id) {
                if entry.staged_resize_seq >= seq {
                    entry.consecutive_resize_timeouts = 0;
                } else {
                    entry.consecutive_resize_timeouts =
                        entry.consecutive_resize_timeouts.saturating_add(1);
                }
            }
        }

        self.present_guest_or_overlay(win_id);
    }

    fn present_guest_or_overlay(&mut self, win_id: i64) {
        if let Some(r) = &mut self.renderer {
            let is_dark = r.target_is_dark(win_id).unwrap_or(false);
            let overlay_cmds = self
                .trusted_prompt
                .as_ref()
                .filter(|p| p.target_win_id == win_id)
                .map(|p| {
                    let (sw, sh) = r.target_logical_size(win_id).unwrap_or_else(|| {
                        let scale = p.window.scale_factor().max(0.1);
                        let inner = p.window.inner_size();
                        (
                            i64::from(physical_to_guest_logical(inner.width, scale)),
                            i64::from(physical_to_guest_logical(inner.height, scale)),
                        )
                    });
                    let mut fonts = self.shared.fonts.lock().unwrap();
                    p.build_overlay_cmds(sw, sh, is_dark, Instant::now(), &mut fonts)
                });
            let res =
                r.present_frame_with_overlay(win_id, overlay_cmds.as_deref(), &self.shared.fonts);
            self.flush_submit_replies(win_id, res);
        }
    }

    fn resolve_trusted_prompt(&mut self, decision: TrustedPromptDecision) {
        if let Some(prompt) = self.trusted_prompt.take() {
            prompt.window.set_cursor(CursorIcon::Default);
            if prompt.keep_window_on_allow && decision != TrustedPromptDecision::Deny {
                self.staged_window = Some((Arc::clone(&prompt.window), prompt.target_win_id));
            } else if prompt.owns_bootstrap_window {
                if let Some(r) = &mut self.renderer {
                    r.remove_target(prompt.target_win_id);
                }
            } else {
                if let Some(r) = &mut self.renderer {
                    r.mark_dirty(prompt.target_win_id);
                }
                if let Some((w, h)) = prompt.saved_size {
                    let _ = prompt.window.request_inner_size(LogicalSize::new(w, h));
                }
                if prompt.was_minimized {
                    prompt.window.set_minimized(true);
                } else if decision != TrustedPromptDecision::Deny && prompt.saved_size.is_none() {
                    self.present_guest_or_overlay(prompt.target_win_id);
                }
                prompt.window.request_redraw();
            }
            let _ = prompt.reply.send(decision);
            {
                let _guard = self.shared.mailbox.lock().unwrap();
                self.shared.prompt_wake.store(true, Ordering::Release);
                self.shared.event_cv.notify_all();
            }
            self.refresh_session_focus();
        }
    }

    fn render_bootstrap_trusted_prompt(&mut self) {
        let Some(prompt) = self.trusted_prompt.as_ref() else {
            return;
        };
        let now = Instant::now();
        if let Some(r) = &mut self.renderer {
            let cmds = {
                let mut fonts = self.shared.fonts.lock().unwrap();
                prompt.build_bootstrap_cmds(now, &mut fonts)
            };
            let _ =
                r.present_frame_with_overlay(prompt.target_win_id, Some(&cmds), &self.shared.fonts);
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
                if let Some((_, staged_id)) = self.staged_window.take()
                    && let Some(r) = &mut self.renderer
                {
                    r.remove_target(staged_id);
                }
                for mut entry in std::mem::take(&mut self.guest_windows).into_values() {
                    for (tx, _) in entry.pending_submit_replies.drain(..) {
                        let _ = tx.send(Err(GuiError::BadHandle));
                    }
                }
                self.id_by_winit.clear();
                event_loop.exit();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.drain_requests(event_loop);
        if let Some(prompt) = self.trusted_prompt.as_mut() {
            let now = Instant::now();
            if !prompt.state.is_armed(now) {
                event_loop.set_control_flow(ControlFlow::WaitUntil(prompt.state.armed_at()));
            } else if !prompt.was_armed {
                prompt.was_armed = true;
                let target_id = prompt.target_win_id;
                let win = Arc::clone(&prompt.window);
                if let Some(r) = &mut self.renderer {
                    r.mark_dirty(target_id);
                }
                win.request_redraw();
                event_loop.set_control_flow(ControlFlow::Wait);
            } else {
                event_loop.set_control_flow(ControlFlow::Wait);
            }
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

        if self.handle_trusted_prompt_window_event(event_loop, window_id, &event) {
            return;
        }

        let Some(&win_id) = self.id_by_winit.get(&window_id) else {
            return;
        };
        let prompt_active = self.trusted_prompt.is_some();

        match event {
            WindowEvent::CloseRequested => {
                if !prompt_active {
                    self.shared.push_event(
                        win_id,
                        GuiEvent {
                            kind: GuiEventKind::CloseRequested,
                            params: [0; 6],
                            timestamp_ms: ts,
                        },
                    );
                }
            }
            WindowEvent::Resized(size) => {
                let scale = self
                    .guest_windows
                    .get(&win_id)
                    .map(|e| e.window.scale_factor().max(0.1))
                    .unwrap_or(1.0);
                self.handle_guest_resize(event_loop, win_id, size.width, size.height, scale);
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(inner) = self
                    .guest_windows
                    .get(&win_id)
                    .map(|e| e.window.inner_size())
                {
                    self.handle_guest_resize(
                        event_loop,
                        win_id,
                        inner.width,
                        inner.height,
                        scale_factor,
                    );
                }
            }
            WindowEvent::RedrawRequested => {
                self.drain_requests(event_loop);
                if self
                    .renderer
                    .as_ref()
                    .is_some_and(|r| r.needs_present(win_id))
                {
                    self.present_guest_or_overlay(win_id);
                } else {
                    self.flush_submit_replies(win_id, Ok(()));
                }
            }
            WindowEvent::Focused(focused) => {
                self.update_snapshot_and_notify(win_id, |snap| snap.focused = focused);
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
            WindowEvent::ThemeChanged(theme) => {
                let dark = theme == Theme::Dark;
                self.update_snapshot_and_notify(win_id, |snap| snap.prefers_dark = dark);
            }
            // While Trusted Elevation Overlay is open, suppress ALL guest input events!
            _ if prompt_active => {}
            WindowEvent::CursorLeft { .. } => {
                self.shared.push_event(
                    win_id,
                    GuiEvent {
                        kind: GuiEventKind::CursorLeft,
                        params: [0; 6],
                        timestamp_ms: ts,
                    },
                );
            }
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
            WindowEvent::Ime(ime) => match ime {
                Ime::Enabled => {
                    self.shared.push_event(
                        win_id,
                        GuiEvent {
                            kind: GuiEventKind::ImeStatus,
                            params: [1, 0, 0, 0, 0, 0],
                            timestamp_ms: ts,
                        },
                    );
                }
                Ime::Disabled => {
                    self.shared.push_event(
                        win_id,
                        GuiEvent {
                            kind: GuiEventKind::ImeStatus,
                            params: [0, 0, 0, 0, 0, 0],
                            timestamp_ms: ts,
                        },
                    );
                }
                Ime::Commit(text) => {
                    let mods = self.guest_windows.get(&win_id).map(|e| e.mods).unwrap_or(0);
                    for ch in text.chars() {
                        self.shared.push_event(
                            win_id,
                            GuiEvent {
                                kind: GuiEventKind::TextInput,
                                params: [i64::from(ch as u32), mods, 0, 0, 0, 0],
                                timestamp_ms: ts,
                            },
                        );
                    }
                }
                Ime::Preedit(_, _) => {}
            },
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
