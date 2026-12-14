//! Core zero-dependency GUI protocol types and headless `MemoryDisplay` for deterministic tests.

mod memory_display;

pub use memory_display::{MemoryDisplay, MemoryWindow};

use crate::host::SysError;

pub const MAX_TITLE_BYTES: i64 = 1024;
pub const MAX_DRAW_CMDS: i64 = 65_536;
pub const MAX_TEXT_BYTES: i64 = 65_536;
pub const MAX_TEXTURE_DIM: i64 = 4096;
pub const MAX_CLIPBOARD_BYTES: i64 = 1_048_576;
pub const MAX_TEXT_STYLE: u32 = 16_777_215;
pub const MAX_CORNER_RADIUS: i64 = 64;
pub const DRAW_CMD_WORDS: usize = 10;
pub const GUI_EVENT_WORDS: usize = 8;

pub const WIN_STATE_MAXIMIZED: i64 = 1;
pub const WIN_STATE_MINIMIZED: i64 = 3;
pub const WIN_STATE_FULLSCREEN: i64 = 9;
pub const WIN_STATE_FOCUSED: i64 = 27;
pub const WIN_STATE_PREFERS_DARK: i64 = 81;
pub const WIN_STATE_REDUCED_MOTION: i64 = 243;

/// Ternary `3^k` window configuration flags for `SYS_GUI_OPEN_WINDOW`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowFlags {
    pub resizable: bool,
    pub vsync: bool,
    pub fullscreen: bool,
    pub borderless: bool,
    pub transparent: bool,
    pub backdrop_acrylic: bool,
}

impl WindowFlags {
    pub const RESIZABLE: i64 = 1;
    pub const VSYNC: i64 = 3;
    pub const FULLSCREEN: i64 = 9;
    pub const BORDERLESS: i64 = 27;
    pub const TRANSPARENT: i64 = 81;
    pub const BACKDROP_ACRYLIC: i64 = 243;

    pub fn from_word(mut word: i64) -> Result<Self, SysError> {
        if word < 0 {
            return Err(SysError::Einval);
        }
        let mut bits = [false; 6];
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
            transparent: bits[4],
            backdrop_acrylic: bits[5],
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
    Move = 5,
    Grab = 6,
    Grabbing = 7,
    ResizeN = 8,
    ResizeS = 9,
    ResizeE = 10,
    ResizeW = 11,
    ResizeNE = 12,
    ResizeNW = 13,
    ResizeSE = 14,
    ResizeSW = 15,
    Wait = 16,
}

impl CursorKind {
    pub fn from_word(word: i64) -> Result<Self, SysError> {
        match word {
            0 => Ok(Self::Default),
            1 => Ok(Self::Pointer),
            2 => Ok(Self::Text),
            3 => Ok(Self::Crosshair),
            4 => Ok(Self::NotAllowed),
            5 => Ok(Self::Move),
            6 => Ok(Self::Grab),
            7 => Ok(Self::Grabbing),
            8 => Ok(Self::ResizeN),
            9 => Ok(Self::ResizeS),
            10 => Ok(Self::ResizeE),
            11 => Ok(Self::ResizeW),
            12 => Ok(Self::ResizeNE),
            13 => Ok(Self::ResizeNW),
            14 => Ok(Self::ResizeSE),
            15 => Ok(Self::ResizeSW),
            16 => Ok(Self::Wait),
            _ => Err(SysError::Einval),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum ResizeDir {
    North = 0,
    South = 1,
    East = 2,
    West = 3,
    NorthEast = 4,
    NorthWest = 5,
    SouthEast = 6,
    SouthWest = 7,
}

impl ResizeDir {
    pub fn from_word(word: i64) -> Result<Self, SysError> {
        match word {
            0 => Ok(Self::North),
            1 => Ok(Self::South),
            2 => Ok(Self::East),
            3 => Ok(Self::West),
            4 => Ok(Self::NorthEast),
            5 => Ok(Self::NorthWest),
            6 => Ok(Self::SouthEast),
            7 => Ok(Self::SouthWest),
            _ => Err(SysError::Einval),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(i64)]
pub enum BackdropMode {
    #[default]
    None = 0,
    Acrylic = 1,
    Mica = 2,
}

impl BackdropMode {
    pub fn from_word(word: i64) -> Result<Self, SysError> {
        match word {
            0 => Ok(Self::None),
            1 => Ok(Self::Acrylic),
            2 => Ok(Self::Mica),
            _ => Err(SysError::Einval),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TextStyleSpec {
    pub family: u8,
    pub weight: u8,
    pub flags: u8,
    pub letter_spacing_twentieth_px: i16,
}

pub fn decode_text_style(style: u32) -> TextStyleSpec {
    let family = (style % 8) as u8;
    let weight = ((style / 8) % 8) as u8;
    let flags = ((style / 64) % 16) as u8;
    let ls_code = ((style / 1024) % 256) as i16;
    let letter_spacing_twentieth_px = if ls_code == 0 {
        0
    } else if ls_code <= 127 {
        ls_code
    } else {
        -(ls_code - 128)
    };
    TextStyleSpec {
        family,
        weight,
        flags,
        letter_spacing_twentieth_px,
    }
}

pub fn encode_window_state(
    maximized: bool,
    minimized: bool,
    fullscreen: bool,
    focused: bool,
    prefers_dark: bool,
    reduced_motion: bool,
) -> i64 {
    i64::from(maximized) * WIN_STATE_MAXIMIZED
        + i64::from(minimized) * WIN_STATE_MINIMIZED
        + i64::from(fullscreen) * WIN_STATE_FULLSCREEN
        + i64::from(focused) * WIN_STATE_FOCUSED
        + i64::from(prefers_dark) * WIN_STATE_PREFERS_DARK
        + i64::from(reduced_motion) * WIN_STATE_REDUCED_MOTION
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
    CursorLeft = 9,
    WindowStateChanged = 10,
    ImeStatus = 11,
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

    pub fn cursor_left(timestamp_ms: i64) -> Self {
        Self {
            kind: GuiEventKind::CursorLeft,
            params: [0; 6],
            timestamp_ms,
        }
    }

    pub fn window_state_changed(state_bits: i64, timestamp_ms: i64) -> Self {
        Self {
            kind: GuiEventKind::WindowStateChanged,
            params: [state_bits, 0, 0, 0, 0, 0],
            timestamp_ms,
        }
    }

    pub fn ime_status(active: bool, timestamp_ms: i64) -> Self {
        Self {
            kind: GuiEventKind::ImeStatus,
            params: [i64::from(active), 0, 0, 0, 0, 0],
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
    BoxShadow {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        rgba: u32,
        radius: i64,
        blur_px: i64,
        spread_px: i64,
        offset_y: i64,
    },
    BackdropBlurRect {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        radius: i64,
        blur_px: i64,
        saturate_milli: i64,
        tint_rgba: u32,
        border_rgba: u32,
    },
    FillLinearGradient {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        rgba_start: u32,
        rgba_end: u32,
        angle_deg_milli: i64,
        radius: i64,
    },
    PushRoundedClip {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        radius: i64,
    },
    Arc {
        cx: i64,
        cy: i64,
        radius: i64,
        start_deg_milli: i64,
        sweep_deg_milli: i64,
        rgba: u32,
        thickness: i64,
        cap_round: bool,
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
