use std::sync::mpsc;

use crate::gui::{
    BackdropMode, CursorKind, DrawCmd, GuiEvent, GuiEventKind, ResizeDir, TextMetrics,
    TextureUpload, WindowConfig,
};
use crate::host::{IoOpOutcome, SysError};
use crate::perm::{PermissionGrant, PermissionRequest};

/// Deferred `GuiWindow` elevation prompt state attached to an already-rendered window.
pub struct PendingWindowAuth {
    pub win_id: i64,
    pub deferred_fullscreen: bool,
    pub decision_rx: Option<mpsc::Receiver<btvm_gui::TrustedPromptDecision>>,
}

/// Bridge between `StdHost` (VM worker thread) and `btvm-gui` (OS main-thread event loop).
pub struct GuiBridge {
    handle: btvm_gui::GuiBackendHandle,
}

impl GuiBridge {
    pub fn new(handle: btvm_gui::GuiBackendHandle) -> Self {
        Self { handle }
    }

    pub fn is_session_in_use(&self) -> bool {
        self.handle.is_session_in_use()
    }

    pub fn wait_for_events(&self, timeout_ms: u64) -> bool {
        self.handle.wait_for_events(timeout_ms)
    }

    pub fn request_trusted_permission(&self, req: &PermissionRequest<'_>) -> PermissionGrant {
        let payload = convert_prompt_request(req);
        map_decision(self.handle.request_trusted_prompt(payload))
    }

    pub fn start_trusted_permission(
        &self,
        req: &PermissionRequest<'_>,
    ) -> mpsc::Receiver<btvm_gui::TrustedPromptDecision> {
        let payload = convert_prompt_request(req);
        self.handle.start_trusted_prompt(payload)
    }

    pub fn open_window(&self, cfg: &WindowConfig) -> Result<i64, SysError> {
        let spec = convert_window_config(cfg);
        self.handle.open_window(spec).map_err(map_gui_err)
    }

    pub fn close_window(&self, win_id: i64) -> Result<(), SysError> {
        self.handle.close_window(win_id).map_err(map_gui_err)
    }

    pub fn poll_events(
        &self,
        win_id: i64,
        max_events: usize,
        timeout_ms: i64,
    ) -> IoOpOutcome<(Vec<GuiEvent>, usize)> {
        match self.handle.poll_events(win_id, max_events) {
            Err(e) => IoOpOutcome::Ready(Err(map_gui_err(e))),
            Ok(None) => {
                if timeout_ms == 0 {
                    IoOpOutcome::Ready(Ok((Vec::new(), 0)))
                } else {
                    IoOpOutcome::WouldBlock {
                        timeout_ms: (timeout_ms >= 0).then_some(timeout_ms),
                    }
                }
            }
            Ok(Some((evs, rem))) => {
                let converted = evs.into_iter().map(convert_event).collect();
                IoOpOutcome::Ready(Ok((converted, rem)))
            }
        }
    }

    pub fn submit(&self, win_id: i64, cmds: Vec<DrawCmd>) -> Result<i64, SysError> {
        let converted = cmds.into_iter().map(convert_cmd).collect();
        self.handle
            .submit_frame(win_id, converted)
            .map_err(map_gui_err)
    }

    pub fn texture_upload(&self, win_id: i64, upload: TextureUpload) -> Result<i64, SysError> {
        let payload = btvm_gui::TextureUpload {
            tex_id: upload.tex_id,
            width: upload.width,
            height: upload.height,
            rgba8: upload.rgba8,
        };
        self.handle
            .upload_texture(win_id, payload)
            .map_err(map_gui_err)
    }

    pub fn texture_free(&self, win_id: i64, tex_id: i64) -> Result<(), SysError> {
        self.handle
            .free_texture(win_id, tex_id)
            .map_err(map_gui_err)
    }

    pub fn measure_text(
        &self,
        win_id: i64,
        text: &str,
        size_px: u32,
        style: u32,
    ) -> Result<TextMetrics, SysError> {
        self.handle
            .measure_text(win_id, text, size_px, style)
            .map(|m| TextMetrics {
                width_px: m.width_px,
                height_px: m.height_px,
            })
            .map_err(map_gui_err)
    }

    pub fn get_size(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.handle.get_size(win_id).map_err(map_gui_err)
    }

    pub fn get_scale_and_focus(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.handle.get_scale_and_focus(win_id).map_err(map_gui_err)
    }

    pub fn set_title(&self, win_id: i64, title: &str) -> Result<(), SysError> {
        self.handle
            .set_title(win_id, title.to_string())
            .map_err(map_gui_err)
    }

    pub fn set_cursor(&self, win_id: i64, cursor: CursorKind) -> Result<(), SysError> {
        let style = match cursor {
            CursorKind::Default => btvm_gui::CursorStyle::Default,
            CursorKind::Pointer => btvm_gui::CursorStyle::Pointer,
            CursorKind::Text => btvm_gui::CursorStyle::Text,
            CursorKind::Crosshair => btvm_gui::CursorStyle::Crosshair,
            CursorKind::NotAllowed => btvm_gui::CursorStyle::NotAllowed,
            CursorKind::Move => btvm_gui::CursorStyle::Move,
            CursorKind::Grab => btvm_gui::CursorStyle::Grab,
            CursorKind::Grabbing => btvm_gui::CursorStyle::Grabbing,
            CursorKind::ResizeN => btvm_gui::CursorStyle::ResizeN,
            CursorKind::ResizeS => btvm_gui::CursorStyle::ResizeS,
            CursorKind::ResizeE => btvm_gui::CursorStyle::ResizeE,
            CursorKind::ResizeW => btvm_gui::CursorStyle::ResizeW,
            CursorKind::ResizeNE => btvm_gui::CursorStyle::ResizeNE,
            CursorKind::ResizeNW => btvm_gui::CursorStyle::ResizeNW,
            CursorKind::ResizeSE => btvm_gui::CursorStyle::ResizeSE,
            CursorKind::ResizeSW => btvm_gui::CursorStyle::ResizeSW,
            CursorKind::Wait => btvm_gui::CursorStyle::Wait,
        };
        self.handle.set_cursor(win_id, style).map_err(map_gui_err)
    }

    pub fn set_fullscreen(&self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.handle
            .set_fullscreen(win_id, enable)
            .map_err(map_gui_err)
    }

    pub fn clipboard_get(&self, win_id: i64) -> Result<String, SysError> {
        self.handle.clipboard_get(win_id).map_err(map_gui_err)
    }

    pub fn clipboard_set(&self, win_id: i64, text: &str) -> Result<(), SysError> {
        self.handle
            .clipboard_set(win_id, text.to_string())
            .map_err(map_gui_err)
    }

    pub fn drag_window(&self, win_id: i64) -> Result<(), SysError> {
        self.handle.drag_window(win_id).map_err(map_gui_err)
    }

    pub fn drag_resize(&self, win_id: i64, dir: ResizeDir) -> Result<(), SysError> {
        let mapped = match dir {
            ResizeDir::North => btvm_gui::ResizeDirection::North,
            ResizeDir::South => btvm_gui::ResizeDirection::South,
            ResizeDir::East => btvm_gui::ResizeDirection::East,
            ResizeDir::West => btvm_gui::ResizeDirection::West,
            ResizeDir::NorthEast => btvm_gui::ResizeDirection::NorthEast,
            ResizeDir::NorthWest => btvm_gui::ResizeDirection::NorthWest,
            ResizeDir::SouthEast => btvm_gui::ResizeDirection::SouthEast,
            ResizeDir::SouthWest => btvm_gui::ResizeDirection::SouthWest,
        };
        self.handle.drag_resize(win_id, mapped).map_err(map_gui_err)
    }

    pub fn set_minimized(&self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.handle
            .set_minimized(win_id, enable)
            .map_err(map_gui_err)
    }

    pub fn set_maximized(&self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.handle
            .set_maximized(win_id, enable)
            .map_err(map_gui_err)
    }

    pub fn get_window_state(&self, win_id: i64) -> Result<i64, SysError> {
        self.handle.get_window_state(win_id).map_err(map_gui_err)
    }

    pub fn set_min_size(&self, win_id: i64, min_w: u32, min_h: u32) -> Result<(), SysError> {
        self.handle
            .set_min_size(win_id, min_w, min_h)
            .map_err(map_gui_err)
    }

    pub fn set_max_size(&self, win_id: i64, max_w: u32, max_h: u32) -> Result<(), SysError> {
        self.handle
            .set_max_size(win_id, max_w, max_h)
            .map_err(map_gui_err)
    }

    pub fn set_backdrop(
        &self,
        win_id: i64,
        mode: BackdropMode,
        corner_radius: u32,
    ) -> Result<(), SysError> {
        let mapped = match mode {
            BackdropMode::None => btvm_gui::BackdropMode::None,
            BackdropMode::Acrylic => btvm_gui::BackdropMode::Acrylic,
            BackdropMode::Mica => btvm_gui::BackdropMode::Mica,
        };
        self.handle
            .set_backdrop(win_id, mapped, corner_radius)
            .map_err(map_gui_err)
    }

    pub fn set_ime_cursor(&self, win_id: i64, x: i64, y: i64) -> Result<(), SysError> {
        self.handle
            .set_ime_cursor(win_id, x, y)
            .map_err(map_gui_err)
    }
}

fn convert_prompt_request(req: &PermissionRequest<'_>) -> btvm_gui::TrustedPromptRequest {
    btvm_gui::TrustedPromptRequest {
        pkg_name: req.pkg_name.map(str::to_string),
        pkg_version: req.pkg_version.map(str::to_string),
        content_hash_short: req.content_hash_short.map(str::to_string),
        display_scope: req.display_scope(),
    }
}

fn convert_window_config(cfg: &WindowConfig) -> btvm_gui::WindowSpec {
    btvm_gui::WindowSpec {
        title: cfg.title.clone(),
        width: cfg.width,
        height: cfg.height,
        flags: btvm_gui::WindowFlags {
            resizable: cfg.flags.resizable,
            vsync: cfg.flags.vsync,
            fullscreen: cfg.flags.fullscreen,
            borderless: true,
            transparent: cfg.flags.transparent,
            backdrop_acrylic: cfg.flags.backdrop_acrylic,
        },
    }
}

pub fn map_decision(decision: btvm_gui::TrustedPromptDecision) -> PermissionGrant {
    match decision {
        btvm_gui::TrustedPromptDecision::Always => PermissionGrant::Always,
        btvm_gui::TrustedPromptDecision::WhileInUse => PermissionGrant::WhileInUse,
        btvm_gui::TrustedPromptDecision::Once => PermissionGrant::Once,
        btvm_gui::TrustedPromptDecision::Deny => PermissionGrant::Deny,
    }
}

fn map_gui_err(err: btvm_gui::GuiError) -> SysError {
    match err {
        btvm_gui::GuiError::BadHandle => SysError::Ebadf,
        btvm_gui::GuiError::InvalidArg => SysError::Einval,
        btvm_gui::GuiError::Io => SysError::Eio,
    }
}

fn convert_event(ev: btvm_gui::GuiEvent) -> GuiEvent {
    let kind = match ev.kind {
        btvm_gui::GuiEventKind::CloseRequested => GuiEventKind::CloseRequested,
        btvm_gui::GuiEventKind::Resized => GuiEventKind::Resized,
        btvm_gui::GuiEventKind::FocusChanged => GuiEventKind::FocusChanged,
        btvm_gui::GuiEventKind::PointerMove => GuiEventKind::PointerMove,
        btvm_gui::GuiEventKind::PointerButton => GuiEventKind::PointerButton,
        btvm_gui::GuiEventKind::Scroll => GuiEventKind::Scroll,
        btvm_gui::GuiEventKind::Key => GuiEventKind::Key,
        btvm_gui::GuiEventKind::TextInput => GuiEventKind::TextInput,
        btvm_gui::GuiEventKind::CursorLeft => GuiEventKind::CursorLeft,
        btvm_gui::GuiEventKind::WindowStateChanged => GuiEventKind::WindowStateChanged,
        btvm_gui::GuiEventKind::ImeStatus => GuiEventKind::ImeStatus,
    };
    GuiEvent {
        kind,
        params: ev.params,
        timestamp_ms: ev.timestamp_ms,
    }
}

fn convert_cmd(cmd: DrawCmd) -> btvm_gui::DrawCmd {
    match cmd {
        DrawCmd::Clear { rgba } => btvm_gui::DrawCmd::Clear { rgba },
        DrawCmd::FillRect {
            x,
            y,
            w,
            h,
            rgba,
            radius,
        } => btvm_gui::DrawCmd::FillRect {
            x,
            y,
            w,
            h,
            rgba,
            radius,
        },
        DrawCmd::StrokeRect {
            x,
            y,
            w,
            h,
            rgba,
            thickness,
            radius,
        } => btvm_gui::DrawCmd::StrokeRect {
            x,
            y,
            w,
            h,
            rgba,
            thickness,
            radius,
        },
        DrawCmd::Line {
            x1,
            y1,
            x2,
            y2,
            rgba,
            thickness,
        } => btvm_gui::DrawCmd::Line {
            x1,
            y1,
            x2,
            y2,
            rgba,
            thickness,
        },
        DrawCmd::PushClip { x, y, w, h } => btvm_gui::DrawCmd::PushClip { x, y, w, h },
        DrawCmd::PopClip => btvm_gui::DrawCmd::PopClip,
        DrawCmd::DrawText {
            x,
            y,
            text,
            size_px,
            rgba,
            style,
        } => btvm_gui::DrawCmd::DrawText {
            x,
            y,
            text,
            size_px,
            rgba,
            style,
        },
        DrawCmd::BlitTexture {
            tex_id,
            dst_x,
            dst_y,
            dst_w,
            dst_h,
            src_x,
            src_y,
            src_w,
            src_h,
        } => btvm_gui::DrawCmd::BlitTexture {
            tex_id,
            dst_x,
            dst_y,
            dst_w,
            dst_h,
            src_x,
            src_y,
            src_w,
            src_h,
        },
        DrawCmd::BoxShadow {
            x,
            y,
            w,
            h,
            rgba,
            radius,
            blur_px,
            spread_px,
            offset_y,
        } => btvm_gui::DrawCmd::BoxShadow {
            x,
            y,
            w,
            h,
            rgba,
            radius,
            blur_px,
            spread_px,
            offset_y,
        },
        DrawCmd::BackdropBlurRect {
            x,
            y,
            w,
            h,
            radius,
            blur_px,
            saturate_milli,
            tint_rgba,
            border_rgba,
        } => btvm_gui::DrawCmd::BackdropBlurRect {
            x,
            y,
            w,
            h,
            radius,
            blur_px,
            saturate_milli,
            tint_rgba,
            border_rgba,
        },
        DrawCmd::FillLinearGradient {
            x,
            y,
            w,
            h,
            rgba_start,
            rgba_end,
            angle_deg_milli,
            radius,
        } => btvm_gui::DrawCmd::FillLinearGradient {
            x,
            y,
            w,
            h,
            rgba_start,
            rgba_end,
            angle_deg_milli,
            radius,
        },
        DrawCmd::PushRoundedClip { x, y, w, h, radius } => {
            btvm_gui::DrawCmd::PushRoundedClip { x, y, w, h, radius }
        }
        DrawCmd::Arc {
            cx,
            cy,
            radius,
            start_deg_milli,
            sweep_deg_milli,
            rgba,
            thickness,
            cap_round,
        } => btvm_gui::DrawCmd::Arc {
            cx,
            cy,
            radius,
            start_deg_milli,
            sweep_deg_milli,
            rgba,
            thickness,
            cap_round,
        },
    }
}
