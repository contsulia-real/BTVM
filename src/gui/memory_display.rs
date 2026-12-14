use std::collections::{BTreeMap, VecDeque};

use super::{
    BackdropMode, CursorKind, DrawCmd, GuiEvent, GuiEventKind, ResizeDir, TextMetrics,
    TextureUpload, WindowConfig, WindowFlags, decode_text_style, encode_window_state,
};
use crate::host::{IoOpOutcome, SysError};

/// Deterministic, zero-dependency headless display embedded in `MemoryHost`.
#[derive(Clone, Debug)]
pub struct MemoryWindow {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub scale_milli: i64,
    pub focused: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    pub minimized: bool,
    pub prefers_dark: bool,
    pub reduced_motion: bool,
    pub min_size: Option<(u32, u32)>,
    pub max_size: Option<(u32, u32)>,
    pub backdrop: BackdropMode,
    pub corner_radius: u32,
    pub ime_cursor: (i64, i64),
    pub drag_count: u64,
    pub last_resize_dir: Option<ResizeDir>,
    pub cursor: CursorKind,
    pub flags: WindowFlags,
    pub events: VecDeque<GuiEvent>,
    pub frames: Vec<Vec<DrawCmd>>,
    pub textures: BTreeMap<i64, (u32, u32, Vec<u8>)>,
    next_tex_id: i64,
}

#[derive(Clone, Debug)]
pub struct MemoryDisplay {
    windows: BTreeMap<i64, MemoryWindow>,
    next_win_id: i64,
    clipboard: String,
}

impl Default for MemoryDisplay {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryDisplay {
    pub fn new() -> Self {
        Self {
            windows: BTreeMap::new(),
            next_win_id: 1,
            clipboard: String::new(),
        }
    }

    pub fn window(&self, win_id: i64) -> Option<&MemoryWindow> {
        self.windows.get(&win_id)
    }

    pub fn window_count(&self) -> usize {
        self.windows.len()
    }

    pub fn push_event(&mut self, win_id: i64, event: GuiEvent) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        if let GuiEventKind::FocusChanged = event.kind {
            win.focused = event.params[0] != 0;
        } else if let GuiEventKind::Resized = event.kind {
            win.width = u32::try_from(event.params[0]).unwrap_or(win.width);
            win.height = u32::try_from(event.params[1]).unwrap_or(win.height);
            if event.params[2] > 0 {
                win.scale_milli = event.params[2];
            }
        }
        win.events.push_back(event);
        Ok(())
    }

    pub fn set_focus(&mut self, win_id: i64, focused: bool) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.focused = focused;
        Ok(())
    }

    pub fn set_clipboard_host(&mut self, text: impl Into<String>) {
        self.clipboard = text.into();
    }

    pub fn clipboard_host(&self) -> &str {
        &self.clipboard
    }

    pub fn has_pending_events(&self) -> bool {
        self.windows.values().any(|w| !w.events.is_empty())
    }

    pub fn any_window_focused_or_no_windows(&self) -> bool {
        self.windows.is_empty() || self.windows.values().any(|w| w.focused)
    }

    pub fn open_window(&mut self, cfg: &WindowConfig) -> Result<i64, SysError> {
        let win_id = self.next_win_id;
        self.next_win_id += 1;
        let mut flags = cfg.flags;
        flags.borderless = true;
        let backdrop = if flags.backdrop_acrylic {
            BackdropMode::Acrylic
        } else {
            BackdropMode::None
        };
        self.windows.insert(
            win_id,
            MemoryWindow {
                title: cfg.title.clone(),
                width: cfg.width,
                height: cfg.height,
                scale_milli: 1000,
                focused: true,
                fullscreen: flags.fullscreen,
                maximized: false,
                minimized: false,
                prefers_dark: false,
                reduced_motion: false,
                min_size: None,
                max_size: None,
                backdrop,
                corner_radius: 16,
                ime_cursor: (0, 0),
                drag_count: 0,
                last_resize_dir: None,
                cursor: CursorKind::Default,
                flags,
                events: VecDeque::new(),
                frames: Vec::new(),
                textures: BTreeMap::new(),
                next_tex_id: 1,
            },
        );
        Ok(win_id)
    }

    pub fn close_window(&mut self, win_id: i64) -> Result<(), SysError> {
        self.windows
            .remove(&win_id)
            .map(|_| ())
            .ok_or(SysError::Ebadf)
    }

    pub fn poll_events(
        &mut self,
        win_id: i64,
        max_events: usize,
        timeout_ms: i64,
    ) -> IoOpOutcome<(Vec<GuiEvent>, usize)> {
        let Some(win) = self.windows.get_mut(&win_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        if win.events.is_empty() {
            if timeout_ms == 0 {
                return IoOpOutcome::Ready(Ok((Vec::new(), 0)));
            }
            return IoOpOutcome::WouldBlock {
                timeout_ms: (timeout_ms >= 0).then_some(timeout_ms),
            };
        }
        let count = max_events.min(win.events.len());
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(ev) = win.events.pop_front() {
                out.push(ev);
            }
        }
        let remaining = win.events.len();
        IoOpOutcome::Ready(Ok((out, remaining)))
    }

    pub fn submit(
        &mut self,
        win_id: i64,
        cmds: Vec<DrawCmd>,
        _flags: i64,
    ) -> Result<i64, SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        for cmd in &cmds {
            if let DrawCmd::BlitTexture { tex_id, .. } = cmd
                && !win.textures.contains_key(tex_id)
            {
                return Err(SysError::Ebadf);
            }
        }
        win.frames.push(cmds);
        Ok(win.frames.len() as i64)
    }

    pub fn texture_upload(&mut self, win_id: i64, upload: TextureUpload) -> Result<i64, SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        let tex_id = if upload.tex_id == 0 {
            let id = win.next_tex_id;
            win.next_tex_id += 1;
            id
        } else if upload.tex_id > 0 && win.textures.contains_key(&upload.tex_id) {
            upload.tex_id
        } else {
            return Err(SysError::Ebadf);
        };
        win.textures
            .insert(tex_id, (upload.width, upload.height, upload.rgba8));
        Ok(tex_id)
    }

    pub fn texture_free(&mut self, win_id: i64, tex_id: i64) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.textures
            .remove(&tex_id)
            .map(|_| ())
            .ok_or(SysError::Ebadf)
    }

    pub fn measure_text(
        &mut self,
        win_id: i64,
        text: &str,
        size_px: u32,
        style: u32,
    ) -> Result<TextMetrics, SysError> {
        if !self.windows.contains_key(&win_id) {
            return Err(SysError::Ebadf);
        }
        let chars = text.chars().count() as i64;
        let adv = ((i64::from(size_px) * 6 + 9) / 10).max(1);
        let spec = decode_text_style(style);
        let extra_ls = if chars > 1 {
            ((chars - 1) * i64::from(spec.letter_spacing_twentieth_px) + 10) / 20
        } else {
            0
        };
        let height_px = ((i64::from(size_px) * 12 + 9) / 10).max(1);
        Ok(TextMetrics {
            width_px: (chars * adv + extra_ls).max(0),
            height_px,
        })
    }

    pub fn get_size(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        let win = self.windows.get(&win_id).ok_or(SysError::Ebadf)?;
        Ok((i64::from(win.width), i64::from(win.height)))
    }

    pub fn get_scale_and_focus(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        let win = self.windows.get(&win_id).ok_or(SysError::Ebadf)?;
        Ok((win.scale_milli, i64::from(win.focused)))
    }

    pub fn set_title(&mut self, win_id: i64, title: &str) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.title = title.to_string();
        Ok(())
    }

    pub fn set_cursor(&mut self, win_id: i64, cursor: CursorKind) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.cursor = cursor;
        Ok(())
    }

    pub fn set_fullscreen(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.fullscreen = enable;
        Ok(())
    }

    pub fn clipboard_get(&self, win_id: i64) -> Result<String, SysError> {
        if !self.windows.contains_key(&win_id) {
            return Err(SysError::Ebadf);
        }
        Ok(self.clipboard.clone())
    }

    pub fn clipboard_set(&mut self, win_id: i64, text: &str) -> Result<(), SysError> {
        if !self.windows.contains_key(&win_id) {
            return Err(SysError::Ebadf);
        }
        self.clipboard = text.to_string();
        Ok(())
    }

    pub fn drag_window(&mut self, win_id: i64) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.drag_count += 1;
        Ok(())
    }

    pub fn drag_resize(&mut self, win_id: i64, dir: ResizeDir) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.last_resize_dir = Some(dir);
        Ok(())
    }

    pub fn set_minimized(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.minimized = enable;
        Ok(())
    }

    pub fn set_maximized(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.maximized = enable;
        Ok(())
    }

    pub fn get_window_state(&self, win_id: i64) -> Result<i64, SysError> {
        let win = self.windows.get(&win_id).ok_or(SysError::Ebadf)?;
        Ok(encode_window_state(
            win.maximized,
            win.minimized,
            win.fullscreen,
            win.focused,
            win.prefers_dark,
            win.reduced_motion,
        ))
    }

    pub fn set_min_size(&mut self, win_id: i64, min_w: u32, min_h: u32) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.min_size = if min_w == 0 && min_h == 0 {
            None
        } else {
            Some((min_w, min_h))
        };
        Ok(())
    }

    pub fn set_max_size(&mut self, win_id: i64, max_w: u32, max_h: u32) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.max_size = if max_w == 0 && max_h == 0 {
            None
        } else {
            Some((max_w, max_h))
        };
        Ok(())
    }

    pub fn set_backdrop(
        &mut self,
        win_id: i64,
        mode: BackdropMode,
        corner_radius: u32,
    ) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.backdrop = mode;
        win.corner_radius = corner_radius;
        Ok(())
    }

    pub fn set_ime_cursor(&mut self, win_id: i64, x: i64, y: i64) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.ime_cursor = (x, y);
        Ok(())
    }

    pub fn set_system_prefs(
        &mut self,
        win_id: i64,
        prefers_dark: bool,
        reduced_motion: bool,
        timestamp_ms: i64,
    ) -> Result<(), SysError> {
        let win = self.windows.get_mut(&win_id).ok_or(SysError::Ebadf)?;
        win.prefers_dark = prefers_dark;
        win.reduced_motion = reduced_motion;
        let bits = encode_window_state(
            win.maximized,
            win.minimized,
            win.fullscreen,
            win.focused,
            win.prefers_dark,
            win.reduced_motion,
        );
        win.events
            .push_back(GuiEvent::window_state_changed(bits, timestamp_ms));
        Ok(())
    }
}
