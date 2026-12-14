use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use winit::dpi::LogicalSize;
use winit::event_loop::ActiveEventLoop;
#[cfg(target_os = "windows")]
use winit::platform::windows::{CornerPreference, WindowAttributesExtWindows, WindowExtWindows};
use winit::window::{
    CursorIcon, Fullscreen, ResizeDirection as WinitResizeDir, Theme, Window, WindowAttributes,
    WindowLevel,
};

use super::{ActiveTrustedPrompt, GuestWindowEntry, GuiApp, TRUSTED_TARGET_ID};
use crate::renderer::physical_to_guest_logical;
use crate::trusted_dialog::{
    DIALOG_HEIGHT, DIALOG_WIDTH, TRUSTED_WINDOW_TITLE, TrustedDialogState,
};
use crate::{
    BackdropMode, CursorStyle, GuiError, HostRequest, ResizeDirection, TrustedPromptDecision,
    WindowSnapshot, WindowSpec,
};

const MIN_OVERLAY_W: u32 = 400;
const MIN_OVERLAY_H: u32 = 260;

#[cfg(target_os = "windows")]
pub(super) fn apply_window_corner_preference(win: &Window, maximized: bool, fullscreen: bool) {
    win.set_corner_preference(if maximized || fullscreen {
        CornerPreference::DoNotRound
    } else {
        CornerPreference::Round
    });
}

#[cfg(not(target_os = "windows"))]
pub(super) fn apply_window_corner_preference(_win: &Window, _maximized: bool, _fullscreen: bool) {}

fn build_window_attrs(
    title: &str,
    width: u32,
    height: u32,
    resizable: bool,
    transparent: bool,
    fullscreen: bool,
) -> WindowAttributes {
    let attrs = WindowAttributes::default()
        .with_title(title)
        .with_inner_size(LogicalSize::new(width, height))
        .with_resizable(resizable)
        .with_decorations(false)
        .with_fullscreen(fullscreen.then_some(Fullscreen::Borderless(None)));
    #[cfg(target_os = "windows")]
    {
        let _ = transparent;
        attrs
            .with_transparent(false)
            .with_no_redirection_bitmap(true)
            .with_undecorated_shadow(true)
            .with_corner_preference(if fullscreen {
                CornerPreference::DoNotRound
            } else {
                CornerPreference::Round
            })
    }
    #[cfg(not(target_os = "windows"))]
    {
        attrs.with_transparent(transparent)
    }
}

impl GuiApp {
    fn register_guest_window(&mut self, win: Arc<Window>, win_id: i64, fullscreen: bool) {
        let scale = win.scale_factor().max(0.1);
        let scale_milli = (scale * 1000.0).round() as i64;
        let inner = win.inner_size();
        let logical_w = physical_to_guest_logical(inner.width, scale);
        let logical_h = physical_to_guest_logical(inner.height, scale);
        let prefers_dark = win.theme() == Some(Theme::Dark);
        let winit_id = win.id();
        {
            let mut mb = self.shared.mailbox.lock().unwrap();
            mb.queues.insert(win_id, VecDeque::new());
            mb.snapshots.insert(
                win_id,
                WindowSnapshot {
                    width: logical_w,
                    height: logical_h,
                    scale_milli: scale_milli.max(100),
                    focused: true,
                    maximized: win.is_maximized(),
                    minimized: win.is_minimized().unwrap_or(false),
                    fullscreen,
                    prefers_dark,
                    reduced_motion: false,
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
                fullscreen,
                last_phys_size: (inner.width, inner.height),
                last_scale_milli: scale_milli.max(100),
                staged_resize_seq: 0,
                consecutive_resize_timeouts: 0,
                pending_submit_replies: Vec::new(),
            },
        );
        self.refresh_session_focus();
    }

    pub(super) fn handle_request(&mut self, event_loop: &ActiveEventLoop, req: HostRequest) {
        match req {
            HostRequest::OpenWindow { spec, reply } => {
                if let Some((win, staged_id)) = self.staged_window.take() {
                    let win_id = self.next_win_id;
                    self.next_win_id += 1;
                    win.set_title(&spec.title);
                    win.set_resizable(spec.flags.resizable);
                    win.set_fullscreen(
                        spec.flags
                            .fullscreen
                            .then_some(Fullscreen::Borderless(None)),
                    );
                    apply_window_corner_preference(&win, win.is_maximized(), spec.flags.fullscreen);
                    let renamed = self
                        .ensure_renderer(event_loop)
                        .rename_target(staged_id, win_id);
                    let res = if renamed {
                        self.register_guest_window(win, win_id, spec.flags.fullscreen);
                        Ok(win_id)
                    } else {
                        Err(GuiError::Io)
                    };
                    let _ = reply.send(res);
                    return;
                }

                // All BTVM guest windows disable OS native decorations; custom chrome is drawn in btvm_ui.
                let attrs = build_window_attrs(
                    &spec.title,
                    spec.width,
                    spec.height,
                    spec.flags.resizable,
                    spec.flags.transparent,
                    spec.flags.fullscreen,
                );
                let res = match event_loop.create_window(attrs) {
                    Ok(w) => {
                        let win = Arc::new(w);
                        let win_id = self.next_win_id;
                        self.next_win_id += 1;
                        let transparent_surface =
                            cfg!(not(target_os = "windows")) && spec.flags.transparent;
                        let init_res = self.ensure_renderer(event_loop).create_window_target(
                            win_id,
                            Arc::clone(&win),
                            spec.flags.vsync,
                            transparent_surface,
                        );
                        match init_res {
                            Ok(()) => {
                                self.register_guest_window(win, win_id, spec.flags.fullscreen);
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
                let res = if let Some(mut entry) = self.guest_windows.remove(&win_id) {
                    for (tx, _) in entry.pending_submit_replies.drain(..) {
                        let _ = tx.send(Err(GuiError::BadHandle));
                    }
                    self.id_by_winit.remove(&entry.window.id());
                    if let Some(r) = &mut self.renderer {
                        r.remove_target(win_id);
                    }
                    let mut mb = self.shared.mailbox.lock().unwrap();
                    mb.queues.remove(&win_id);
                    mb.snapshots.remove(&win_id);
                    mb.latest_resize_seq.remove(&win_id);
                    mb.polled_resize_seq.remove(&win_id);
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
                let (already_unpresented, stage_res) = if let Some(r) = &mut self.renderer {
                    let already = r.has_unpresented_submit(win_id);
                    (already, r.stage_frame(win_id, cmds))
                } else {
                    (false, Err(GuiError::BadHandle))
                };
                match stage_res {
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                    Ok(seq) => {
                        let polled_seq = self.shared.polled_resize_seq(win_id);
                        if let Some(entry) = self.guest_windows.get_mut(&win_id) {
                            entry.staged_resize_seq = polled_seq;
                            entry.consecutive_resize_timeouts = 0;
                            let inner = entry.window.inner_size();
                            let minimized = inner.width == 0 || inner.height == 0;
                            if !already_unpresented
                                || minimized
                                || self.syncing_resize_win == Some(win_id)
                            {
                                let _ = reply.send(Ok(seq));
                            } else {
                                entry.pending_submit_replies.push((reply, seq));
                            }
                            if self.syncing_resize_win != Some(win_id) && !minimized {
                                entry.window.request_redraw();
                            }
                        } else {
                            let _ = reply.send(Err(GuiError::BadHandle));
                        }
                    }
                }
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
                    apply_window_corner_preference(
                        &entry.window,
                        entry.window.is_maximized(),
                        enable,
                    );
                    Ok(())
                } else {
                    Err(GuiError::BadHandle)
                };
                if res.is_ok() {
                    self.update_snapshot_and_notify(win_id, |s| s.fullscreen = enable);
                }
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
            HostRequest::DragWindow { win_id, reply } => {
                let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                    entry.window.drag_window().map_err(|_| GuiError::Io)
                } else {
                    Err(GuiError::BadHandle)
                };
                let _ = reply.send(res);
            }
            HostRequest::DragResize { win_id, dir, reply } => {
                let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                    entry
                        .window
                        .drag_resize_window(map_resize_dir(dir))
                        .map_err(|_| GuiError::Io)
                } else {
                    Err(GuiError::BadHandle)
                };
                let _ = reply.send(res);
            }
            HostRequest::SetMinimized {
                win_id,
                enable,
                reply,
            } => {
                let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                    entry.window.set_minimized(enable);
                    Ok(())
                } else {
                    Err(GuiError::BadHandle)
                };
                if res.is_ok() {
                    self.update_snapshot_and_notify(win_id, |s| s.minimized = enable);
                }
                let _ = reply.send(res);
            }
            HostRequest::SetMaximized {
                win_id,
                enable,
                reply,
            } => {
                let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                    entry.window.set_maximized(enable);
                    apply_window_corner_preference(&entry.window, enable, entry.fullscreen);
                    Ok(())
                } else {
                    Err(GuiError::BadHandle)
                };
                if res.is_ok() {
                    self.update_snapshot_and_notify(win_id, |s| s.maximized = enable);
                }
                let _ = reply.send(res);
            }
            HostRequest::SetMinSize {
                win_id,
                min_w,
                min_h,
                reply,
            } => {
                let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                    let size = (min_w > 0 && min_h > 0).then(|| LogicalSize::new(min_w, min_h));
                    entry.window.set_min_inner_size(size);
                    Ok(())
                } else {
                    Err(GuiError::BadHandle)
                };
                let _ = reply.send(res);
            }
            HostRequest::SetMaxSize {
                win_id,
                max_w,
                max_h,
                reply,
            } => {
                let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                    let size = (max_w > 0 && max_h > 0).then(|| LogicalSize::new(max_w, max_h));
                    entry.window.set_max_inner_size(size);
                    Ok(())
                } else {
                    Err(GuiError::BadHandle)
                };
                let _ = reply.send(res);
            }
            HostRequest::SetBackdrop {
                win_id,
                mode,
                corner_radius: _,
                reply,
            } => {
                let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                    entry.window.set_blur(!matches!(mode, BackdropMode::None));
                    Ok(())
                } else {
                    Err(GuiError::BadHandle)
                };
                let _ = reply.send(res);
            }
            HostRequest::SetImeCursor {
                win_id,
                x,
                y,
                reply,
            } => {
                let res = if let Some(entry) = self.guest_windows.get(&win_id) {
                    entry.window.set_ime_cursor_area(
                        winit::dpi::LogicalPosition::new(x as f64, y as f64),
                        LogicalSize::new(2, 20),
                    );
                    Ok(())
                } else {
                    Err(GuiError::BadHandle)
                };
                let _ = reply.send(res);
            }
            HostRequest::OpenTrustedPrompt {
                req,
                target_spec,
                reply,
            } => {
                self.open_trusted_overlay(event_loop, req, target_spec, reply);
            }
        }
    }

    fn open_trusted_overlay(
        &mut self,
        event_loop: &ActiveEventLoop,
        req: crate::TrustedPromptRequest,
        target_spec: Option<WindowSpec>,
        reply: std::sync::mpsc::Sender<TrustedPromptDecision>,
    ) {
        // Anti-hijacking invariant: force-exit guest fullscreen & AlwaysOnTop, suppress all guest inputs.
        for entry in self.guest_windows.values_mut() {
            if entry.fullscreen {
                entry.fullscreen = false;
                entry.window.set_fullscreen(None);
            }
            entry.window.set_window_level(WindowLevel::Normal);
        }

        // Pick an existing guest window (preferring focused) to host the In-Window Trusted Overlay.
        let target_win_id = {
            let mb = self.shared.mailbox.lock().unwrap();
            mb.snapshots
                .iter()
                .find(|(_, s)| s.focused)
                .or_else(|| mb.snapshots.iter().next())
                .map(|(&id, _)| id)
        };

        if let Some(win_id) = target_win_id
            && let Some(entry) = self.guest_windows.get(&win_id)
        {
            let win = Arc::clone(&entry.window);
            let was_minimized = win.is_minimized().unwrap_or(false);
            if was_minimized {
                win.set_minimized(false);
            }
            let scale = win.scale_factor().max(0.1);
            let inner = win.inner_size();
            let logical_w = physical_to_guest_logical(inner.width, scale);
            let logical_h = physical_to_guest_logical(inner.height, scale);
            let saved_size = if logical_w < DIALOG_WIDTH || logical_h < 240 {
                let new_w = logical_w.max(MIN_OVERLAY_W);
                let new_h = logical_h.max(MIN_OVERLAY_H);
                let _ = win.request_inner_size(LogicalSize::new(new_w, new_h));
                Some((logical_w.max(1), logical_h.max(1)))
            } else {
                None
            };
            win.focus_window();
            let state = TrustedDialogState::new(req, Instant::now());
            self.trusted_prompt = Some(ActiveTrustedPrompt {
                target_win_id: win_id,
                window: Arc::clone(&win),
                owns_bootstrap_window: false,
                keep_window_on_allow: false,
                saved_size,
                was_minimized,
                was_armed: false,
                last_appbar_click: None,
                state,
                reply,
                pointer_pos: (0.0, 0.0),
            });
            self.refresh_session_focus();
            if let Some(r) = &mut self.renderer {
                r.mark_dirty(win_id);
            }
            win.request_redraw();
            return;
        }

        // Reuse an already-staged target window if multiple prompts trigger prior to OpenWindow.
        if let Some((win, staged_id)) = self.staged_window.take() {
            win.focus_window();
            let state = TrustedDialogState::new(req, Instant::now());
            self.trusted_prompt = Some(ActiveTrustedPrompt {
                target_win_id: staged_id,
                window: Arc::clone(&win),
                owns_bootstrap_window: true,
                keep_window_on_allow: true,
                saved_size: None,
                was_minimized: false,
                was_armed: false,
                last_appbar_click: None,
                state,
                reply,
                pointer_pos: (0.0, 0.0),
            });
            self.refresh_session_focus();
            win.request_redraw();
            return;
        }

        // If opening a new window, create the actual target window now and attach the modal inside it.
        if let Some(spec) = target_spec {
            let win_w = spec.width.max(MIN_OVERLAY_W);
            let win_h = spec.height.max(MIN_OVERLAY_H);
            let attrs = build_window_attrs(
                &spec.title,
                win_w,
                win_h,
                spec.flags.resizable,
                spec.flags.transparent,
                false,
            );
            let transparent_surface = cfg!(not(target_os = "windows")) && spec.flags.transparent;
            match event_loop.create_window(attrs) {
                Ok(w) => {
                    let win = Arc::new(w);
                    if self
                        .ensure_renderer(event_loop)
                        .create_window_target(
                            TRUSTED_TARGET_ID,
                            Arc::clone(&win),
                            spec.flags.vsync,
                            transparent_surface,
                        )
                        .is_ok()
                    {
                        let state = TrustedDialogState::new(req, Instant::now());
                        self.trusted_prompt = Some(ActiveTrustedPrompt {
                            target_win_id: TRUSTED_TARGET_ID,
                            window: Arc::clone(&win),
                            owns_bootstrap_window: true,
                            keep_window_on_allow: true,
                            saved_size: None,
                            was_minimized: false,
                            was_armed: false,
                            last_appbar_click: None,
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
            return;
        }

        // Fallback when no target window exists yet (e.g. non-window permission before opening any window).
        let attrs = build_window_attrs(
            TRUSTED_WINDOW_TITLE,
            DIALOG_WIDTH,
            DIALOG_HEIGHT,
            false,
            true,
            false,
        )
        .with_window_level(WindowLevel::AlwaysOnTop);
        let transparent_surface = cfg!(not(target_os = "windows"));
        match event_loop.create_window(attrs) {
            Ok(w) => {
                let win = Arc::new(w);
                if self
                    .ensure_renderer(event_loop)
                    .create_window_target(
                        TRUSTED_TARGET_ID,
                        Arc::clone(&win),
                        true,
                        transparent_surface,
                    )
                    .is_ok()
                {
                    let state = TrustedDialogState::new(req, Instant::now());
                    self.trusted_prompt = Some(ActiveTrustedPrompt {
                        target_win_id: TRUSTED_TARGET_ID,
                        window: Arc::clone(&win),
                        owns_bootstrap_window: true,
                        keep_window_on_allow: false,
                        saved_size: None,
                        was_minimized: false,
                        was_armed: false,
                        last_appbar_click: None,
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

fn map_cursor(cursor: CursorStyle) -> CursorIcon {
    match cursor {
        CursorStyle::Default => CursorIcon::Default,
        CursorStyle::Pointer => CursorIcon::Pointer,
        CursorStyle::Text => CursorIcon::Text,
        CursorStyle::Crosshair => CursorIcon::Crosshair,
        CursorStyle::NotAllowed => CursorIcon::NotAllowed,
        CursorStyle::Move => CursorIcon::Move,
        CursorStyle::Grab => CursorIcon::Grab,
        CursorStyle::Grabbing => CursorIcon::Grabbing,
        CursorStyle::ResizeN => CursorIcon::NResize,
        CursorStyle::ResizeS => CursorIcon::SResize,
        CursorStyle::ResizeE => CursorIcon::EResize,
        CursorStyle::ResizeW => CursorIcon::WResize,
        CursorStyle::ResizeNE => CursorIcon::NeResize,
        CursorStyle::ResizeNW => CursorIcon::NwResize,
        CursorStyle::ResizeSE => CursorIcon::SeResize,
        CursorStyle::ResizeSW => CursorIcon::SwResize,
        CursorStyle::Wait => CursorIcon::Wait,
    }
}

fn map_resize_dir(dir: ResizeDirection) -> WinitResizeDir {
    match dir {
        ResizeDirection::North => WinitResizeDir::North,
        ResizeDirection::South => WinitResizeDir::South,
        ResizeDirection::East => WinitResizeDir::East,
        ResizeDirection::West => WinitResizeDir::West,
        ResizeDirection::NorthEast => WinitResizeDir::NorthEast,
        ResizeDirection::NorthWest => WinitResizeDir::NorthWest,
        ResizeDirection::SouthEast => WinitResizeDir::SouthEast,
        ResizeDirection::SouthWest => WinitResizeDir::SouthWest,
    }
}
