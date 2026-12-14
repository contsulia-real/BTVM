use std::time::{Duration, Instant};

use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::{CursorIcon, Theme, Window, WindowId};

use super::{GuiApp, requests};
use crate::TrustedPromptDecision;
use crate::trusted_dialog::{
    APPBAR_HEIGHT, AppBarButton, AppBarHit, hit_test_appbar, hit_test_resize_border,
    resize_dir_cursor,
};

fn toggle_prompt_maximize(win: &Window) {
    if win.is_resizable() {
        let next = !win.is_maximized();
        win.set_maximized(next);
        requests::apply_window_corner_preference(win, next, false);
        win.request_redraw();
    }
}

impl GuiApp {
    /// Handles window events directed at a window currently hosting the trusted overlay.
    /// Returns `true` if the event was consumed and should not reach guest dispatch.
    pub(super) fn handle_trusted_prompt_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: &WindowEvent,
    ) -> bool {
        // While mounted on a live guest window, forward resize/DPI/theme updates to guest in real time.
        if let Some((owns_bootstrap, target_win_id, scale, inner_size)) = self
            .trusted_prompt
            .as_ref()
            .filter(|p| p.window.id() == window_id)
            .map(|p| {
                (
                    p.owns_bootstrap_window,
                    p.target_win_id,
                    p.window.scale_factor().max(0.1),
                    p.window.inner_size(),
                )
            })
            && !owns_bootstrap
        {
            match event {
                WindowEvent::Resized(size) => {
                    self.handle_guest_resize(
                        event_loop,
                        target_win_id,
                        size.width,
                        size.height,
                        scale,
                    );
                    return true;
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    self.handle_guest_resize(
                        event_loop,
                        target_win_id,
                        inner_size.width,
                        inner_size.height,
                        *scale_factor,
                    );
                    return true;
                }
                WindowEvent::ThemeChanged(theme) => {
                    let dark = *theme == Theme::Dark;
                    self.update_snapshot_and_notify(target_win_id, |snap| snap.prefers_dark = dark);
                    if let Some(p) = &self.trusted_prompt {
                        p.window.request_redraw();
                    }
                    return true;
                }
                _ => {}
            }
        }

        // In-Window Trusted Host Overlay intercepts all input on the target window out-of-band.
        let Some(prompt) = self.trusted_prompt.as_mut() else {
            return false;
        };
        if prompt.window.id() != window_id {
            return false;
        }

        let now = Instant::now();
        let owns_bootstrap = prompt.owns_bootstrap_window;
        let target_win_id = prompt.target_win_id;
        match event {
            WindowEvent::CloseRequested => {
                self.resolve_trusted_prompt(TrustedPromptDecision::Deny);
            }
            WindowEvent::RedrawRequested => {
                if owns_bootstrap {
                    self.render_bootstrap_trusted_prompt();
                } else {
                    self.present_guest_or_overlay(target_win_id);
                }
            }
            WindowEvent::Resized(size) => {
                let scale = prompt.window.scale_factor().max(0.1);
                if let Some(r) = &mut self.renderer {
                    r.resize_target(target_win_id, size.width, size.height, scale);
                }
                requests::apply_window_corner_preference(
                    &prompt.window,
                    prompt.window.is_maximized(),
                    false,
                );
                prompt.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let inner = prompt.window.inner_size();
                if let Some(r) = &mut self.renderer {
                    r.resize_target(target_win_id, inner.width, inner.height, *scale_factor);
                }
                prompt.window.request_redraw();
            }
            WindowEvent::ThemeChanged(_) => {
                prompt.window.request_redraw();
            }
            WindowEvent::CursorLeft { .. } => {
                let changed = prompt.state.clear_hover();
                prompt.window.set_cursor(CursorIcon::Default);
                if changed {
                    prompt.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale = prompt.window.scale_factor().max(0.1);
                let px = position.x / scale;
                let py = position.y / scale;
                let inner = prompt.window.inner_size();
                let sw = (f64::from(inner.width) / scale).max(1.0);
                let sh = (f64::from(inner.height) / scale).max(1.0);
                prompt.pointer_pos = (px, py);

                let can_resize = prompt.window.is_resizable() && !prompt.window.is_maximized();
                let resize_dir = can_resize
                    .then(|| hit_test_resize_border(px, py, sw, sh))
                    .flatten();
                let appbar_btn = (!owns_bootstrap && resize_dir.is_none())
                    .then(|| hit_test_appbar(px, py, sw))
                    .is_some_and(|hit| matches!(hit, AppBarHit::Button(_)));

                let dialog_changed =
                    if resize_dir.is_none() && (owns_bootstrap || py >= APPBAR_HEIGHT as f64) {
                        prompt.state.set_hover_in_surface(px, py, sw, sh)
                    } else {
                        prompt.state.clear_hover()
                    };

                let cursor = if let Some(dir) = resize_dir {
                    resize_dir_cursor(dir)
                } else if appbar_btn
                    || ((owns_bootstrap || py >= APPBAR_HEIGHT as f64)
                        && prompt.state.is_interactive_at(px, py, sw, sh))
                {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::Default
                };
                prompt.window.set_cursor(cursor);
                if dialog_changed {
                    prompt.window.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                let scale = prompt.window.scale_factor().max(0.1);
                let inner = prompt.window.inner_size();
                let sw = (f64::from(inner.width) / scale).max(1.0);
                let sh = (f64::from(inner.height) / scale).max(1.0);
                let (px, py) = prompt.pointer_pos;
                let can_resize = prompt.window.is_resizable() && !prompt.window.is_maximized();
                if can_resize && let Some(dir) = hit_test_resize_border(px, py, sw, sh) {
                    let _ = prompt.window.drag_resize_window(dir);
                    return true;
                }
                if !owns_bootstrap {
                    match hit_test_appbar(px, py, sw) {
                        AppBarHit::Button(AppBarButton::Close) => {
                            self.resolve_trusted_prompt(TrustedPromptDecision::Deny);
                            return true;
                        }
                        AppBarHit::Button(AppBarButton::Minimize) => {
                            prompt.window.set_minimized(true);
                            return true;
                        }
                        AppBarHit::Button(AppBarButton::Maximize) => {
                            toggle_prompt_maximize(&prompt.window);
                            return true;
                        }
                        AppBarHit::Drag => {
                            let is_double = prompt.last_appbar_click.is_some_and(|(t, lx, ly)| {
                                now.saturating_duration_since(t) <= Duration::from_millis(400)
                                    && (px - lx).abs() <= 6.0
                                    && (py - ly).abs() <= 6.0
                            });
                            if is_double && prompt.window.is_resizable() {
                                prompt.last_appbar_click = None;
                                toggle_prompt_maximize(&prompt.window);
                            } else {
                                prompt.last_appbar_click = Some((now, px, py));
                                let _ = prompt.window.drag_window();
                            }
                            return true;
                        }
                        AppBarHit::None => {}
                    }
                }
                if let Some(decision) = prompt.state.handle_click_in_surface(px, py, sw, sh, now) {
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
                if let Some(decision) = prompt.state.handle_key(logical_key, now) {
                    self.resolve_trusted_prompt(decision);
                } else {
                    prompt.window.request_redraw();
                }
            }
            _ => {}
        }
        true
    }
}
