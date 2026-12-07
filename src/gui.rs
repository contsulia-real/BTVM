//! Core zero-dependency GUI protocol types and headless `MemoryDisplay` for deterministic tests.

use std::collections::{BTreeMap, VecDeque};

use crate::host::{IoOpOutcome, SysError};

pub const MAX_TITLE_BYTES: i64 = 1024;
pub const MAX_DRAW_CMDS: i64 = 65_536;
pub const MAX_TEXT_BYTES: i64 = 65_536;
pub const MAX_TEXTURE_DIM: i64 = 4096;
pub const MAX_CLIPBOARD_BYTES: i64 = 1_048_576;
pub const DRAW_CMD_WORDS: usize = 10;
pub const GUI_EVENT_WORDS: usize = 8;

/// Ternary `3^k` window configuration flags for `SYS_GUI_OPEN_WINDOW`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowFlags {
    pub resizable: bool,
    pub vsync: bool,
    pub fullscreen: bool,
    pub borderless: bool,
}

impl WindowFlags {
    pub const RESIZABLE: i64 = 1;
    pub const VSYNC: i64 = 3;
    pub const FULLSCREEN: i64 = 9;
    pub const BORDERLESS: i64 = 27;

    pub fn from_word(mut word: i64) -> Result<Self, SysError> {
        if word < 0 {
            return Err(SysError::Einval);
        }
        let mut bits = [false; 4];
        for slot in &mut bits {
            let digit = word % 3;
            if digit > 1 {
                return Err(SysError::Einval);
            }
            *slot = digit == 1;
            word /= 3;
        }
        if word != 0 {
            return Err(SysError::Einval);
        }
        Ok(Self {
            resizable: bits[0],
            vsync: bits[1],
            fullscreen: bits[2],
            borderless: bits[3],
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowConfig {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub flags: WindowFlags,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum CursorKind {
    Default = 0,
    Pointer = 1,
    Text = 2,
    Crosshair = 3,
    NotAllowed = 4,
}

impl CursorKind {
    pub fn from_word(word: i64) -> Result<Self, SysError> {
        match word {
            0 => Ok(Self::Default),
            1 => Ok(Self::Pointer),
            2 => Ok(Self::Text),
            3 => Ok(Self::Crosshair),
            4 => Ok(Self::NotAllowed),
            _ => Err(SysError::Einval),
        }
    }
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

impl GuiEvent {
    pub fn close_requested(timestamp_ms: i64) -> Self {
        Self {
            kind: GuiEventKind::CloseRequested,
            params: [0; 6],
            timestamp_ms,
        }
    }

    pub fn resized(width: u32, height: u32, scale_milli: i64, timestamp_ms: i64) -> Self {
        Self {
            kind: GuiEventKind::Resized,
            params: [i64::from(width), i64::from(height), scale_milli, 0, 0, 0],
            timestamp_ms,
        }
    }

    pub fn focus_changed(focused: bool, timestamp_ms: i64) -> Self {
        Self {
            kind: GuiEventKind::FocusChanged,
            params: [i64::from(focused), 0, 0, 0, 0, 0],
            timestamp_ms,
        }
    }

    pub fn pointer_move(x: i64, y: i64, timestamp_ms: i64) -> Self {
        Self {
            kind: GuiEventKind::PointerMove,
            params: [x, y, 0, 0, 0, 0],
            timestamp_ms,
        }
    }

    pub fn pointer_button(
        button: i64,
        pressed: bool,
        x: i64,
        y: i64,
        mods: i64,
        timestamp_ms: i64,
    ) -> Self {
        Self {
            kind: GuiEventKind::PointerButton,
            params: [button, i64::from(pressed), x, y, mods, 0],
            timestamp_ms,
        }
    }

    pub fn key(code: i64, pressed: bool, repeat: bool, mods: i64, timestamp_ms: i64) -> Self {
        Self {
            kind: GuiEventKind::Key,
            params: [code, i64::from(pressed), i64::from(repeat), mods, 0, 0],
            timestamp_ms,
        }
    }

    pub fn to_words(self) -> [i64; GUI_EVENT_WORDS] {
        [
            self.kind as i64,
            self.params[0],
            self.params[1],
            self.params[2],
            self.params[3],
            self.params[4],
            self.params[5],
            self.timestamp_ms,
        ]
    }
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

/// Deterministic, zero-dependency headless display embedded in `MemoryHost`.
#[derive(Clone, Debug)]
pub struct MemoryWindow {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub scale_milli: i64,
    pub focused: bool,
    pub fullscreen: bool,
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
        self.windows.insert(
            win_id,
            MemoryWindow {
                title: cfg.title.clone(),
                width: cfg.width,
                height: cfg.height,
                scale_milli: 1000,
                focused: true,
                fullscreen: cfg.flags.fullscreen,
                cursor: CursorKind::Default,
                flags: cfg.flags,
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
        _style: u32,
    ) -> Result<TextMetrics, SysError> {
        if !self.windows.contains_key(&win_id) {
            return Err(SysError::Ebadf);
        }
        let chars = text.chars().count() as i64;
        let adv = ((i64::from(size_px) * 6 + 9) / 10).max(1);
        let height_px = ((i64::from(size_px) * 12 + 9) / 10).max(1);
        Ok(TextMetrics {
            width_px: chars * adv,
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
}
