#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowFlags {
    pub resizable: bool,
    pub vsync: bool,
    pub fullscreen: bool,
    pub borderless: bool,
    pub transparent: bool,
    pub backdrop_acrylic: bool,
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
    Move,
    Grab,
    Grabbing,
    ResizeN,
    ResizeS,
    ResizeE,
    ResizeW,
    ResizeNE,
    ResizeNW,
    ResizeSE,
    ResizeSW,
    Wait,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResizeDirection {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BackdropMode {
    #[default]
    None,
    Acrylic,
    Mica,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuiError {
    BadHandle,
    InvalidArg,
    Io,
}

/// Strictly objective prompt payload passed to the In-Window Trusted Host Overlay.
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
