use std::time::{Duration, Instant};

use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorIcon, ResizeDirection as WinitResizeDir};

use crate::font::FontCache;
use crate::{DrawCmd, TrustedPromptDecision, TrustedPromptRequest};

pub const APPBAR_HEIGHT: i64 = 40;
pub const DIALOG_WIDTH: u32 = 360;
pub const DIALOG_HEIGHT: u32 = 172;
pub const ARMING_DELAY: Duration = Duration::from_millis(400);
pub const TRUSTED_WINDOW_TITLE: &str = "[BTVM Security] 权限确认";

const RESIZE_BORDER_PX: f64 = 6.0;
const RESIZE_CORNER_PX: f64 = 10.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppBarButton {
    Minimize,
    Maximize,
    Close,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppBarHit {
    None,
    Drag,
    Button(AppBarButton),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FocusTarget {
    WhileInUse,
    Deny,
}

#[derive(Clone, Copy, Debug)]
struct LocalRect {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

impl LocalRect {
    fn contains(self, lx: f64, ly: f64) -> bool {
        lx >= self.x as f64
            && lx <= (self.x + self.w) as f64
            && ly >= self.y as f64
            && ly <= (self.y + self.h) as f64
    }
}

const WHILE_IN_USE_BTN_RECT: LocalRect = LocalRect {
    x: 20,
    y: 112,
    w: 154,
    h: 40,
};
const DENY_BTN_RECT: LocalRect = LocalRect {
    x: 186,
    y: 112,
    w: 154,
    h: 40,
};

pub fn format_permission_label(scope: &str) -> String {
    match scope {
        "gui:window" => "创建并显示应用窗口".to_string(),
        "gui:clipboard:read" => "读取剪贴板内容".to_string(),
        "gui:clipboard:write" => "写入剪贴板内容".to_string(),
        "gui:fullscreen" => "进入全屏显示模式".to_string(),
        _ if scope.starts_with("fs:read ") => {
            format!("读取文件：{}", &scope["fs:read ".len()..])
        }
        _ if scope.starts_with("fs:rw ") => {
            format!("读写文件：{}", &scope["fs:rw ".len()..])
        }
        _ if scope.starts_with("net:connect ") => {
            format!("访问网络：{}", &scope["net:connect ".len()..])
        }
        _ if scope.starts_with("net:listen ") => {
            format!("监听网络端口：{}", &scope["net:listen ".len()..])
        }
        _ if scope.starts_with("net:dns ") => {
            format!("解析网络域名：{}", &scope["net:dns ".len()..])
        }
        _ => scope.to_string(),
    }
}

pub fn hit_test_resize_border(x: f64, y: f64, surf_w: f64, surf_h: f64) -> Option<WinitResizeDir> {
    if surf_w <= 0.0 || surf_h <= 0.0 || x < 0.0 || y < 0.0 || x >= surf_w || y >= surf_h {
        return None;
    }
    let near_left = x < RESIZE_BORDER_PX;
    let near_right = x >= surf_w - RESIZE_BORDER_PX;
    let near_top = y < RESIZE_BORDER_PX;
    let near_bottom = y >= surf_h - RESIZE_BORDER_PX;
    if !(near_left || near_right || near_top || near_bottom) {
        return None;
    }

    let corner_left = x < RESIZE_CORNER_PX;
    let corner_right = x >= surf_w - RESIZE_CORNER_PX;
    let corner_top = y < RESIZE_CORNER_PX;
    let corner_bottom = y >= surf_h - RESIZE_CORNER_PX;

    if corner_top && corner_left {
        Some(WinitResizeDir::NorthWest)
    } else if corner_top && corner_right {
        Some(WinitResizeDir::NorthEast)
    } else if corner_bottom && corner_left {
        Some(WinitResizeDir::SouthWest)
    } else if corner_bottom && corner_right {
        Some(WinitResizeDir::SouthEast)
    } else if near_top {
        Some(WinitResizeDir::North)
    } else if near_bottom {
        Some(WinitResizeDir::South)
    } else if near_left {
        Some(WinitResizeDir::West)
    } else {
        Some(WinitResizeDir::East)
    }
}

pub fn resize_dir_cursor(dir: WinitResizeDir) -> CursorIcon {
    match dir {
        WinitResizeDir::North => CursorIcon::NResize,
        WinitResizeDir::South => CursorIcon::SResize,
        WinitResizeDir::East => CursorIcon::EResize,
        WinitResizeDir::West => CursorIcon::WResize,
        WinitResizeDir::NorthEast => CursorIcon::NeResize,
        WinitResizeDir::NorthWest => CursorIcon::NwResize,
        WinitResizeDir::SouthEast => CursorIcon::SeResize,
        WinitResizeDir::SouthWest => CursorIcon::SwResize,
    }
}

pub fn hit_test_appbar(x: f64, y: f64, surf_w: f64) -> AppBarHit {
    if y < 0.0 || y >= APPBAR_HEIGHT as f64 || x < 0.0 || x >= surf_w {
        return AppBarHit::None;
    }
    if (6.0..=34.0).contains(&y) {
        if x >= surf_w - 36.0 && x <= surf_w - 8.0 {
            return AppBarHit::Button(AppBarButton::Close);
        }
        if x >= surf_w - 68.0 && x <= surf_w - 40.0 {
            return AppBarHit::Button(AppBarButton::Maximize);
        }
        if x >= surf_w - 100.0 && x <= surf_w - 72.0 {
            return AppBarHit::Button(AppBarButton::Minimize);
        }
    }
    AppBarHit::Drag
}

fn measure_text_dims(
    fonts: &mut Option<&mut FontCache>,
    text: &str,
    size_px: u32,
    style: u32,
) -> (i64, i64) {
    if let Some(cache) = fonts.as_deref_mut() {
        let m = cache.measure_text(text, size_px, style);
        (m.width_px, m.height_px)
    } else {
        let est_w = (text.chars().count() as i64) * i64::from((size_px * 3) / 5).max(6);
        (est_w, i64::from(size_px) + 4)
    }
}

fn draw_centered_text(
    cmds: &mut Vec<DrawCmd>,
    rect: LocalRect,
    text: &str,
    size_px: u32,
    rgba: u32,
    style: u32,
    fonts: &mut Option<&mut FontCache>,
) {
    let (tw, th) = measure_text_dims(fonts, text, size_px, style);
    let tx = rect.x + ((rect.w - tw) / 2).max(4);
    let ty = rect.y + ((rect.h - th) / 2).max(0);
    cmds.push(DrawCmd::DrawText {
        x: tx,
        y: ty,
        text: text.to_string(),
        size_px,
        rgba,
        style,
    });
}

/// Pure state machine for the In-Window Host-Composited Trusted Elevation Overlay.
pub struct TrustedDialogState {
    req: TrustedPromptRequest,
    opened_at: Instant,
    focused: FocusTarget,
    hovered: Option<FocusTarget>,
}

impl TrustedDialogState {
    pub fn new(req: TrustedPromptRequest, opened_at: Instant) -> Self {
        Self {
            req,
            opened_at,
            // Default focus MUST stay on Deny.
            focused: FocusTarget::Deny,
            hovered: None,
        }
    }

    pub fn is_armed(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.opened_at) >= ARMING_DELAY
    }

    pub fn armed_at(&self) -> Instant {
        self.opened_at + ARMING_DELAY
    }

    #[cfg(test)]
    pub fn focused_target(&self) -> FocusTarget {
        self.focused
    }

    fn card_origin(&self, surf_w: i64, surf_h: i64) -> (i64, i64) {
        let cw = i64::from(DIALOG_WIDTH);
        let ch = i64::from(DIALOG_HEIGHT);
        let ox = ((surf_w - cw) / 2).max(0);
        let oy = if surf_h > APPBAR_HEIGHT + ch {
            APPBAR_HEIGHT + (((surf_h - APPBAR_HEIGHT) - ch) / 2).max(0)
        } else {
            ((surf_h - ch) / 2).max(0)
        };
        (ox, oy)
    }

    fn hit_target_local(&self, lx: f64, ly: f64) -> Option<FocusTarget> {
        if WHILE_IN_USE_BTN_RECT.contains(lx, ly) {
            return Some(FocusTarget::WhileInUse);
        }
        if DENY_BTN_RECT.contains(lx, ly) {
            return Some(FocusTarget::Deny);
        }
        None
    }

    pub fn set_hover_in_surface(&mut self, x: f64, y: f64, surf_w: f64, surf_h: f64) -> bool {
        let (ox, oy) = self.card_origin(surf_w.round() as i64, surf_h.round() as i64);
        let next = self.hit_target_local(x - ox as f64, y - oy as f64);
        let changed = self.hovered != next;
        self.hovered = next;
        changed
    }

    pub fn clear_hover(&mut self) -> bool {
        let changed = self.hovered.is_some();
        self.hovered = None;
        changed
    }

    pub fn is_interactive_at(&self, x: f64, y: f64, surf_w: f64, surf_h: f64) -> bool {
        let (ox, oy) = self.card_origin(surf_w.round() as i64, surf_h.round() as i64);
        self.hit_target_local(x - ox as f64, y - oy as f64)
            .is_some()
    }

    #[cfg(test)]
    pub fn handle_click(&self, x: f64, y: f64, now: Instant) -> Option<TrustedPromptDecision> {
        self.handle_click_in_surface(x, y, f64::from(DIALOG_WIDTH), f64::from(DIALOG_HEIGHT), now)
    }

    pub fn handle_click_in_surface(
        &self,
        x: f64,
        y: f64,
        surf_w: f64,
        surf_h: f64,
        now: Instant,
    ) -> Option<TrustedPromptDecision> {
        let (ox, oy) = self.card_origin(surf_w.round() as i64, surf_h.round() as i64);
        let target = self.hit_target_local(x - ox as f64, y - oy as f64)?;
        let armed = self.is_armed(now);
        match target {
            FocusTarget::Deny => Some(TrustedPromptDecision::Deny),
            FocusTarget::WhileInUse => armed.then_some(TrustedPromptDecision::WhileInUse),
        }
    }

    pub fn handle_key(&mut self, key: &Key, now: Instant) -> Option<TrustedPromptDecision> {
        let armed = self.is_armed(now);
        match key {
            Key::Named(NamedKey::Escape) => Some(TrustedPromptDecision::Deny),
            Key::Named(NamedKey::Tab)
            | Key::Named(NamedKey::ArrowLeft)
            | Key::Named(NamedKey::ArrowRight) => {
                self.focused = match self.focused {
                    FocusTarget::WhileInUse => FocusTarget::Deny,
                    FocusTarget::Deny => FocusTarget::WhileInUse,
                };
                None
            }
            Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Space) => match self.focused {
                FocusTarget::Deny => Some(TrustedPromptDecision::Deny),
                FocusTarget::WhileInUse => armed.then_some(TrustedPromptDecision::WhileInUse),
            },
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn build_draw_commands(&self, now: Instant) -> Vec<DrawCmd> {
        self.build_overlay_commands(
            i64::from(DIALOG_WIDTH),
            i64::from(DIALOG_HEIGHT),
            false,
            now,
            None,
        )
    }

    /// Renders the 2-button host-composited security dialog over `(surf_w, surf_h)`.
    pub fn build_overlay_commands(
        &self,
        surf_w: i64,
        surf_h: i64,
        is_dark: bool,
        now: Instant,
        mut fonts: Option<&mut FontCache>,
    ) -> Vec<DrawCmd> {
        let armed = self.is_armed(now);
        let cw = i64::from(DIALOG_WIDTH);
        let ch = i64::from(DIALOG_HEIGHT);
        let (ox, oy) = self.card_origin(surf_w, surf_h);
        let mounted_on_guest = surf_h > APPBAR_HEIGHT + ch;
        let scrim_y = if mounted_on_guest { APPBAR_HEIGHT } else { 0 };
        let scrim_h = (surf_h.max(ch) - scrim_y).max(0);

        let pkg_label = self.req.pkg_name.as_deref().unwrap_or("<anonymous>");
        let headline = format!("允许 {pkg_label} 获取以下权限？");
        let perm_label = format_permission_label(&self.req.display_scope);

        const SANS_SEMIBOLD: u32 = 16;

        let (
            scrim_rgba,
            card_bg,
            card_border,
            pill_bg,
            pill_border,
            on_surf,
            accent_fg,
            primary_fill,
            primary_hover,
            primary_fg,
            disabled_fill,
            disabled_fg,
            deny_fill,
            deny_hover,
            deny_fg,
            focus_ring,
        ) = if is_dark {
            (
                0x0F0D_1388,
                0x2B29_30FF,
                0x4945_4FCC,
                0x1D1B_20FF,
                0x4945_4F99,
                0xE6E0_E9FF,
                0xD0BC_FFFF,
                0xD0BC_FFFF,
                0xDCCD_FFFF,
                0x381E_72FF,
                0x211F_26FF,
                0x938F_99FF,
                0x8C1D_18FF,
                0xA323_1DFF,
                0xF9DE_DCFF,
                0xD0BC_FFFF,
            )
        } else {
            (
                0x1D1B_2048,
                0xFEF7_FFFF,
                0xCAC4_D0CC,
                0xF3ED_F7FF,
                0xCAC4_D099,
                0x1D1B_20FF,
                0x4F37_8BFF,
                0x6750_A4FF,
                0x5A44_96FF,
                0xFFFF_FFFF,
                0xECE6_F0FF,
                0x7974_7EFF,
                0xF9DE_DCFF,
                0xF2CE_CBFF,
                0x410E_0BFF,
                0x6750_A4FF,
            )
        };

        let (_, perm_h) = measure_text_dims(&mut fonts, &perm_label, 13, SANS_SEMIBOLD);
        let perm_text_y = oy + 52 + ((42 - perm_h) / 2).max(4);

        let mut cmds = vec![
            DrawCmd::FillRect {
                x: 0,
                y: scrim_y,
                w: surf_w.max(cw),
                h: scrim_h,
                rgba: scrim_rgba,
                radius: 0,
            },
            DrawCmd::BoxShadow {
                x: ox,
                y: oy,
                w: cw,
                h: ch,
                rgba: 0x0000_0055,
                radius: 24,
                blur_px: 24,
                spread_px: -2,
                offset_y: 8,
            },
            DrawCmd::FillRect {
                x: ox,
                y: oy,
                w: cw,
                h: ch,
                rgba: card_bg,
                radius: 24,
            },
            DrawCmd::StrokeRect {
                x: ox,
                y: oy,
                w: cw,
                h: ch,
                rgba: card_border,
                thickness: 1,
                radius: 24,
            },
            DrawCmd::DrawText {
                x: ox + 20,
                y: oy + 20,
                text: headline,
                size_px: 15,
                rgba: on_surf,
                style: SANS_SEMIBOLD,
            },
            DrawCmd::FillRect {
                x: ox + 20,
                y: oy + 52,
                w: cw - 40,
                h: 42,
                rgba: pill_bg,
                radius: 12,
            },
            DrawCmd::StrokeRect {
                x: ox + 20,
                y: oy + 52,
                w: cw - 40,
                h: 42,
                rgba: pill_border,
                thickness: 1,
                radius: 12,
            },
            DrawCmd::DrawText {
                x: ox + 34,
                y: perm_text_y,
                text: perm_label,
                size_px: 13,
                rgba: accent_fg,
                style: SANS_SEMIBOLD,
            },
        ];

        // Action 1: 使用时允许 (WhileInUse, 400ms armed)
        let while_abs = LocalRect {
            x: ox + WHILE_IN_USE_BTN_RECT.x,
            y: oy + WHILE_IN_USE_BTN_RECT.y,
            w: WHILE_IN_USE_BTN_RECT.w,
            h: WHILE_IN_USE_BTN_RECT.h,
        };
        let while_fill = if !armed {
            disabled_fill
        } else if self.hovered == Some(FocusTarget::WhileInUse) {
            primary_hover
        } else {
            primary_fill
        };
        cmds.push(DrawCmd::FillRect {
            x: while_abs.x,
            y: while_abs.y,
            w: while_abs.w,
            h: while_abs.h,
            rgba: while_fill,
            radius: 20,
        });
        if self.focused == FocusTarget::WhileInUse {
            cmds.push(DrawCmd::StrokeRect {
                x: while_abs.x,
                y: while_abs.y,
                w: while_abs.w,
                h: while_abs.h,
                rgba: focus_ring,
                thickness: 2,
                radius: 20,
            });
        }
        draw_centered_text(
            &mut cmds,
            while_abs,
            "使用时允许",
            13,
            if armed { primary_fg } else { disabled_fg },
            SANS_SEMIBOLD,
            &mut fonts,
        );

        // Action 2: 不允许 (Deny, default focus, immediate)
        let deny_abs = LocalRect {
            x: ox + DENY_BTN_RECT.x,
            y: oy + DENY_BTN_RECT.y,
            w: DENY_BTN_RECT.w,
            h: DENY_BTN_RECT.h,
        };
        let deny_hovered = self.hovered == Some(FocusTarget::Deny);
        cmds.push(DrawCmd::FillRect {
            x: deny_abs.x,
            y: deny_abs.y,
            w: deny_abs.w,
            h: deny_abs.h,
            rgba: if deny_hovered { deny_hover } else { deny_fill },
            radius: 20,
        });
        if self.focused == FocusTarget::Deny {
            cmds.push(DrawCmd::StrokeRect {
                x: deny_abs.x,
                y: deny_abs.y,
                w: deny_abs.w,
                h: deny_abs.h,
                rgba: focus_ring,
                thickness: 2,
                radius: 20,
            });
        }
        draw_centered_text(
            &mut cmds,
            deny_abs,
            "不允许",
            13,
            deny_fg,
            SANS_SEMIBOLD,
            &mut fonts,
        );

        cmds
    }
}
