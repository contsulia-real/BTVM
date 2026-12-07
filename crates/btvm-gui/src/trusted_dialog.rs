use std::time::{Duration, Instant};

use winit::keyboard::{Key, NamedKey};

use crate::{DrawCmd, TrustedPromptDecision, TrustedPromptRequest};

pub const DIALOG_WIDTH: u32 = 520;
pub const DIALOG_HEIGHT: u32 = 260;
pub const ARMING_DELAY: Duration = Duration::from_millis(400);
pub const TRUSTED_WINDOW_TITLE: &str = "[BTVM Security] 权限确认";

#[derive(Clone, Copy, Debug)]
struct ButtonRect {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
    decision: TrustedPromptDecision,
    label: &'static str,
}

const BUTTONS: [ButtonRect; 4] = [
    ButtonRect {
        x: 20,
        y: 196,
        w: 112,
        h: 40,
        decision: TrustedPromptDecision::Always,
        label: "[1] 一直允许",
    },
    ButtonRect {
        x: 142,
        y: 196,
        w: 122,
        h: 40,
        decision: TrustedPromptDecision::WhileInUse,
        label: "[2] 使用时允许",
    },
    ButtonRect {
        x: 274,
        y: 196,
        w: 112,
        h: 40,
        decision: TrustedPromptDecision::Once,
        label: "[3] 本次允许",
    },
    ButtonRect {
        x: 396,
        y: 196,
        w: 104,
        h: 40,
        decision: TrustedPromptDecision::Deny,
        label: "[4] 不允许",
    },
];

/// Pure state machine for the Out-of-Band Trusted Host Elevation Window.
pub struct TrustedDialogState {
    req: TrustedPromptRequest,
    opened_at: Instant,
    focused_idx: usize,
}

impl TrustedDialogState {
    pub fn new(req: TrustedPromptRequest, opened_at: Instant) -> Self {
        Self {
            req,
            opened_at,
            // Default focus MUST stay on Deny (index 3).
            focused_idx: 3,
        }
    }

    pub fn is_armed(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.opened_at) >= ARMING_DELAY
    }

    #[cfg(test)]
    pub fn focused_index(&self) -> usize {
        self.focused_idx
    }

    pub fn handle_click(&self, x: f64, y: f64, now: Instant) -> Option<TrustedPromptDecision> {
        let armed = self.is_armed(now);
        for btn in BUTTONS {
            let inside = x >= btn.x as f64
                && x <= (btn.x + btn.w) as f64
                && y >= btn.y as f64
                && y <= (btn.y + btn.h) as f64;
            if inside {
                if btn.decision == TrustedPromptDecision::Deny || armed {
                    return Some(btn.decision);
                }
                return None;
            }
        }
        None
    }

    pub fn handle_key(&mut self, key: &Key, now: Instant) -> Option<TrustedPromptDecision> {
        let armed = self.is_armed(now);
        match key {
            Key::Named(NamedKey::Escape) => Some(TrustedPromptDecision::Deny),
            Key::Named(NamedKey::Tab) | Key::Named(NamedKey::ArrowRight) => {
                self.focused_idx = (self.focused_idx + 1) % 4;
                None
            }
            Key::Named(NamedKey::ArrowLeft) => {
                self.focused_idx = (self.focused_idx + 3) % 4;
                None
            }
            Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Space) => {
                let decision = BUTTONS[self.focused_idx].decision;
                if decision == TrustedPromptDecision::Deny || armed {
                    Some(decision)
                } else {
                    None
                }
            }
            Key::Character(s) => match s.as_str() {
                "4" => Some(TrustedPromptDecision::Deny),
                "1" if armed => Some(TrustedPromptDecision::Always),
                "2" if armed => Some(TrustedPromptDecision::WhileInUse),
                "3" if armed => Some(TrustedPromptDecision::Once),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn build_draw_commands(&self, now: Instant) -> Vec<DrawCmd> {
        let armed = self.is_armed(now);
        let identity = match (&self.req.pkg_name, &self.req.pkg_version) {
            (Some(n), Some(v)) => format!("程序: {n} ({v})"),
            (Some(n), None) => format!("程序: {n}"),
            (None, _) => "程序: <anonymous>".to_string(),
        };
        let hash_line = match &self.req.content_hash_short {
            Some(h) => format!("SHA-256: {h}"),
            None => "SHA-256: <unverified>".to_string(),
        };
        let scope_line = format!("权限: {}", self.req.display_scope);

        let mut cmds = vec![
            DrawCmd::Clear { rgba: 0x161920FF },
            DrawCmd::FillRect {
                x: 0,
                y: 0,
                w: i64::from(DIALOG_WIDTH),
                h: 44,
                rgba: 0xB83B2EFF,
                radius: 0,
            },
            DrawCmd::DrawText {
                x: 20,
                y: 12,
                text: "BTVM 安全权限请求 (系统可信窗口)".to_string(),
                size_px: 18,
                rgba: 0xFFFFFFFF,
                style: 1,
            },
            DrawCmd::DrawText {
                x: 20,
                y: 66,
                text: identity,
                size_px: 16,
                rgba: 0xECEFF4FF,
                style: 0,
            },
            DrawCmd::DrawText {
                x: 20,
                y: 94,
                text: hash_line,
                size_px: 14,
                rgba: 0xA3B1C2FF,
                style: 0,
            },
            DrawCmd::FillRect {
                x: 20,
                y: 126,
                w: i64::from(DIALOG_WIDTH) - 40,
                h: 44,
                rgba: 0x222733FF,
                radius: 6,
            },
            DrawCmd::StrokeRect {
                x: 20,
                y: 126,
                w: i64::from(DIALOG_WIDTH) - 40,
                h: 44,
                rgba: 0x4C566AFF,
                thickness: 1,
                radius: 6,
            },
            DrawCmd::DrawText {
                x: 32,
                y: 139,
                text: scope_line,
                size_px: 16,
                rgba: 0xEBCB8BFF,
                style: 1,
            },
        ];

        for (idx, btn) in BUTTONS.iter().enumerate() {
            let is_deny = btn.decision == TrustedPromptDecision::Deny;
            let fill = if is_deny {
                0xA83232FF
            } else if armed {
                0x2F4B6EFF
            } else {
                0x252A34FF
            };
            let text_rgba = if is_deny || armed {
                0xFFFFFFFF
            } else {
                0x7A8499FF
            };
            cmds.push(DrawCmd::FillRect {
                x: btn.x,
                y: btn.y,
                w: btn.w,
                h: btn.h,
                rgba: fill,
                radius: 6,
            });
            if idx == self.focused_idx {
                cmds.push(DrawCmd::StrokeRect {
                    x: btn.x,
                    y: btn.y,
                    w: btn.w,
                    h: btn.h,
                    rgba: 0xF0F4F8FF,
                    thickness: 2,
                    radius: 6,
                });
            }
            cmds.push(DrawCmd::DrawText {
                x: btn.x + 10,
                y: btn.y + 12,
                text: btn.label.to_string(),
                size_px: 13,
                rgba: text_rgba,
                style: 0,
            });
        }
        cmds
    }
}
