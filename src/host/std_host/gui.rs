use crate::gui::{
    BackdropMode, CursorKind, DrawCmd, GuiEvent, ResizeDir, TextMetrics, TextureUpload,
    WindowConfig,
};
use crate::host::{Host, IoOpOutcome, SysError};
use crate::perm::{PermissionGrant, PermissionKind};

impl super::StdHost {
    pub(super) fn start_pending_prompt_if_needed(&mut self, win_id: i64) -> Result<(), SysError> {
        let needs_start = self
            .pending_window_auth
            .as_ref()
            .is_some_and(|p| p.win_id == win_id && p.decision_rx.is_none());
        if !needs_start {
            return Ok(());
        }
        let Some(gui) = &self.gui else {
            self.pending_window_auth = None;
            return Err(SysError::Enosys);
        };
        let Some(rx) = self
            .perm_enforcer
            .with_request(PermissionKind::GuiWindow, "", |req| {
                gui.start_trusted_permission(req)
            })
        else {
            self.pending_window_auth = None;
            let _ = gui.close_window(win_id);
            return Err(SysError::Eacces);
        };
        if let Some(pending) = self.pending_window_auth.as_mut()
            && pending.win_id == win_id
        {
            pending.decision_rx = Some(rx);
        }
        Ok(())
    }

    pub(super) fn apply_pending_window_decision(
        &mut self,
        win_id: i64,
        deferred_fs: bool,
        decision: Option<PermissionGrant>,
    ) -> Result<(), SysError> {
        let res = match decision {
            Some(grant) => self.perm_enforcer.apply_decision(
                PermissionKind::GuiWindow,
                "",
                grant,
                true,
                self.perm_store.as_mut(),
            ),
            None => Err(SysError::Eacces),
        };
        if let Err(err) = res {
            if let Some(gui) = &self.gui {
                let _ = gui.close_window(win_id);
            }
            return Err(err);
        }
        if deferred_fs {
            if let Err(err) = self.authorize(PermissionKind::GuiFullscreen, "") {
                if let Some(gui) = &self.gui {
                    let _ = gui.close_window(win_id);
                }
                return Err(err);
            }
            if let Some(gui) = &self.gui {
                gui.set_fullscreen(win_id, true)?;
            }
        }
        Ok(())
    }

    pub(super) fn poll_pending_window_auth(
        &mut self,
        win_id: i64,
        start_if_unstarted: bool,
    ) -> Result<(), SysError> {
        if start_if_unstarted {
            self.start_pending_prompt_if_needed(win_id)?;
        }
        let outcome = match self.pending_window_auth.as_ref() {
            Some(p) if p.win_id == win_id => match &p.decision_rx {
                Some(rx) => match rx.try_recv() {
                    Ok(raw) => Some(Some(super::super::gui_host::map_decision(raw))),
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
                },
                None => None,
            },
            _ => None,
        };
        if let Some(decision) = outcome
            && let Some(pending) = self.pending_window_auth.take()
        {
            return self.apply_pending_window_decision(
                win_id,
                pending.deferred_fullscreen,
                decision,
            );
        }
        Ok(())
    }

    pub(super) fn wait_pending_window_auth(&mut self, win_id: i64) -> Result<(), SysError> {
        self.start_pending_prompt_if_needed(win_id)?;
        if !self
            .pending_window_auth
            .as_ref()
            .is_some_and(|p| p.win_id == win_id)
        {
            return Ok(());
        }
        let pending = self.pending_window_auth.take().unwrap();
        let decision = pending
            .decision_rx
            .and_then(|rx| rx.recv().ok())
            .map(super::super::gui_host::map_decision);
        self.apply_pending_window_decision(win_id, pending.deferred_fullscreen, decision)
    }

    pub(super) fn gui_open_window_impl(&mut self, cfg: &WindowConfig) -> Result<i64, SysError> {
        if self.gui.is_none() {
            return Err(SysError::Enosys);
        }
        let needs_prompt = self.perm_enforcer.needs_interactive_prompt(
            PermissionKind::GuiWindow,
            "",
            self.perm_store.as_ref(),
        )?;
        if !needs_prompt {
            self.authorize(PermissionKind::GuiWindow, "")?;
            if cfg.flags.fullscreen {
                self.authorize(PermissionKind::GuiFullscreen, "")?;
            }
            return self.gui.as_ref().ok_or(SysError::Enosys)?.open_window(cfg);
        }

        let mut open_cfg = cfg.clone();
        open_cfg.flags.fullscreen = false;
        let win_id = self
            .gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .open_window(&open_cfg)?;
        self.pending_window_auth = Some(super::super::gui_host::PendingWindowAuth {
            win_id,
            deferred_fullscreen: cfg.flags.fullscreen,
            decision_rx: None,
        });
        Ok(win_id)
    }

    pub(super) fn gui_close_window_impl(&mut self, win_id: i64) -> Result<(), SysError> {
        if self
            .pending_window_auth
            .as_ref()
            .is_some_and(|p| p.win_id == win_id)
        {
            self.pending_window_auth = None;
        }
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .close_window(win_id)
    }

    pub(super) fn gui_poll_events_impl(
        &mut self,
        win_id: i64,
        max_events: usize,
        timeout_ms: i64,
    ) -> IoOpOutcome<(Vec<GuiEvent>, usize)> {
        if let Err(err) = self.poll_pending_window_auth(win_id, true) {
            return IoOpOutcome::Ready(Err(err));
        }
        let Some(gui) = &self.gui else {
            return IoOpOutcome::Ready(Err(SysError::Enosys));
        };
        gui.poll_events(win_id, max_events, timeout_ms)
    }

    pub(super) fn gui_submit_impl(
        &mut self,
        win_id: i64,
        cmds: Vec<DrawCmd>,
    ) -> Result<i64, SysError> {
        self.poll_pending_window_auth(win_id, false)?;
        let seq = self
            .gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .submit(win_id, cmds)?;
        self.poll_pending_window_auth(win_id, true)?;
        Ok(seq)
    }

    pub(super) fn gui_texture_upload_impl(
        &mut self,
        win_id: i64,
        upload: TextureUpload,
    ) -> Result<i64, SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .texture_upload(win_id, upload)
    }

    pub(super) fn gui_texture_free_impl(
        &mut self,
        win_id: i64,
        tex_id: i64,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .texture_free(win_id, tex_id)
    }

    pub(super) fn gui_measure_text_impl(
        &mut self,
        win_id: i64,
        text: &str,
        size_px: u32,
        style: u32,
    ) -> Result<TextMetrics, SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .measure_text(win_id, text, size_px, style)
    }

    pub(super) fn gui_get_size_impl(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.gui.as_ref().ok_or(SysError::Enosys)?.get_size(win_id)
    }

    pub(super) fn gui_get_scale_and_focus_impl(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .get_scale_and_focus(win_id)
    }

    pub(super) fn gui_set_title_impl(&mut self, win_id: i64, title: &str) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_title(win_id, title)
    }

    pub(super) fn gui_set_cursor_impl(
        &mut self,
        win_id: i64,
        cursor: CursorKind,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_cursor(win_id, cursor)
    }

    pub(super) fn gui_set_fullscreen_impl(
        &mut self,
        win_id: i64,
        enable: bool,
    ) -> Result<(), SysError> {
        if self.gui.is_none() {
            return Err(SysError::Enosys);
        }
        self.wait_pending_window_auth(win_id)?;
        if enable {
            self.authorize(PermissionKind::GuiFullscreen, "")?;
        }
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_fullscreen(win_id, enable)
    }

    pub(super) fn gui_clipboard_get_impl(&mut self, win_id: i64) -> Result<String, SysError> {
        if self.gui.is_none() {
            return Err(SysError::Enosys);
        }
        self.wait_pending_window_auth(win_id)?;
        self.authorize(PermissionKind::GuiClipboardRead, "")?;
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .clipboard_get(win_id)
    }

    pub(super) fn gui_clipboard_set_impl(
        &mut self,
        win_id: i64,
        text: &str,
    ) -> Result<(), SysError> {
        if self.gui.is_none() {
            return Err(SysError::Enosys);
        }
        self.wait_pending_window_auth(win_id)?;
        self.authorize(PermissionKind::GuiClipboardWrite, "")?;
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .clipboard_set(win_id, text)
    }

    pub(super) fn gui_drag_window_impl(&mut self, win_id: i64) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .drag_window(win_id)
    }

    pub(super) fn gui_drag_resize_impl(
        &mut self,
        win_id: i64,
        dir: ResizeDir,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .drag_resize(win_id, dir)
    }

    pub(super) fn gui_set_minimized_impl(
        &mut self,
        win_id: i64,
        enable: bool,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_minimized(win_id, enable)
    }

    pub(super) fn gui_set_maximized_impl(
        &mut self,
        win_id: i64,
        enable: bool,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_maximized(win_id, enable)
    }

    pub(super) fn gui_get_window_state_impl(&self, win_id: i64) -> Result<i64, SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .get_window_state(win_id)
    }

    pub(super) fn gui_set_min_size_impl(
        &mut self,
        win_id: i64,
        min_w: u32,
        min_h: u32,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_min_size(win_id, min_w, min_h)
    }

    pub(super) fn gui_set_max_size_impl(
        &mut self,
        win_id: i64,
        max_w: u32,
        max_h: u32,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_max_size(win_id, max_w, max_h)
    }

    pub(super) fn gui_set_backdrop_impl(
        &mut self,
        win_id: i64,
        mode: BackdropMode,
        corner_radius: u32,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_backdrop(win_id, mode, corner_radius)
    }

    pub(super) fn gui_set_ime_cursor_impl(
        &mut self,
        win_id: i64,
        x: i64,
        y: i64,
    ) -> Result<(), SysError> {
        self.gui
            .as_ref()
            .ok_or(SysError::Enosys)?
            .set_ime_cursor(win_id, x, y)
    }
}
