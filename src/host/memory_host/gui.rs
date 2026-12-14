use crate::gui::WindowConfig;
use crate::host::{Host, SysError};
use crate::perm::PermissionKind;

use super::MemoryHost;

impl MemoryHost {
    pub(super) fn gui_open_window_impl(&mut self, cfg: &WindowConfig) -> Result<i64, SysError> {
        self.authorize(PermissionKind::GuiWindow, "")?;
        if cfg.flags.fullscreen {
            self.authorize(PermissionKind::GuiFullscreen, "")?;
        }
        self.display.open_window(cfg)
    }

    pub(super) fn gui_set_fullscreen_impl(
        &mut self,
        win_id: i64,
        enable: bool,
    ) -> Result<(), SysError> {
        if self.display.window(win_id).is_none() {
            return Err(SysError::Ebadf);
        }
        if enable {
            self.authorize(PermissionKind::GuiFullscreen, "")?;
        }
        self.display.set_fullscreen(win_id, enable)
    }

    pub(super) fn gui_clipboard_get_impl(&mut self, win_id: i64) -> Result<String, SysError> {
        if self.display.window(win_id).is_none() {
            return Err(SysError::Ebadf);
        }
        self.authorize(PermissionKind::GuiClipboardRead, "")?;
        self.display.clipboard_get(win_id)
    }

    pub(super) fn gui_clipboard_set_impl(
        &mut self,
        win_id: i64,
        text: &str,
    ) -> Result<(), SysError> {
        if self.display.window(win_id).is_none() {
            return Err(SysError::Ebadf);
        }
        self.authorize(PermissionKind::GuiClipboardWrite, "")?;
        self.display.clipboard_set(win_id, text)
    }
}
