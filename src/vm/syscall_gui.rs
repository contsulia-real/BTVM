use crate::core::Width;
use crate::gui::{
    BackdropMode, CursorKind, DRAW_CMD_WORDS, DrawCmd, GUI_EVENT_WORDS, MAX_CLIPBOARD_BYTES,
    MAX_CORNER_RADIUS, MAX_DRAW_CMDS, MAX_TEXT_BYTES, MAX_TEXT_STYLE, MAX_TEXTURE_DIM,
    MAX_TITLE_BYTES, ResizeDir, TextureUpload, WindowConfig, WindowFlags,
};
use crate::host::{IoOpOutcome, SysError};
use crate::memory::AccessKind;

use super::Vm;
use super::syscall::SyscallOutcome;

impl Vm {
    fn read_w27_block<const N: usize>(&mut self, addr: i64) -> Result<[i64; N], SysError> {
        let trit_len = i128::from(N as i64) * 27;
        self.memory
            .check_range(i128::from(addr), trit_len, AccessKind::Read)
            .map_err(|_| SysError::Efault)?;
        let memory = Self::exclusive(&mut self.memory);
        let mut out = [0_i64; N];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = memory.read_int_exclusive_unchecked(addr + (i as i64) * 27, Width::W27);
        }
        Ok(out)
    }

    fn read_utf8_trytes(&mut self, ptr: i64, len: i64, max_bytes: i64) -> Result<String, SysError> {
        if len < 0 || len > max_bytes {
            return Err(SysError::Einval);
        }
        if len == 0 {
            return Ok(String::new());
        }
        let trit_len = i128::from(len) * 9;
        self.memory
            .check_range(i128::from(ptr), trit_len, AccessKind::Read)
            .map_err(|_| SysError::Efault)?;
        let n = usize::try_from(len).map_err(|_| SysError::Enomem)?;
        let mut bytes = Vec::with_capacity(n);
        let memory = Self::exclusive(&mut self.memory);
        for i in 0..n {
            let val = memory.read_int_exclusive_unchecked(ptr + (i as i64) * 9, Width::W9);
            if !(0..=255).contains(&val) {
                return Err(SysError::Einval);
            }
            bytes.push(val as u8);
        }
        String::from_utf8(bytes).map_err(|_| SysError::Einval)
    }

    fn decode_rgba_u32(val: i64) -> Result<u32, SysError> {
        u32::try_from(val).map_err(|_| SysError::Einval)
    }

    pub(super) fn dispatch_gui_syscall(
        &mut self,
        resp_addr: i64,
        nr: i64,
        args: [i64; 4],
    ) -> SyscallOutcome {
        if nr == 47 {
            return self.dispatch_gui_poll_events(resp_addr, args);
        }
        SyscallOutcome::Done(self.dispatch_gui_sync(resp_addr, nr, args))
    }

    fn dispatch_gui_poll_events(&mut self, resp_addr: i64, args: [i64; 4]) -> SyscallOutcome {
        let [win_id, events_buf, max_events, timeout_ms] = args;
        if max_events < 0 || timeout_ms < -1 {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        let resp_start = i128::from(resp_addr);
        if max_events > 0 {
            let trit_len = i128::from(max_events).saturating_mul((GUI_EVENT_WORDS as i128) * 27);
            if self
                .memory
                .check_range(i128::from(events_buf), trit_len, AccessKind::Write)
                .is_err()
            {
                return SyscallOutcome::Done(Err(SysError::Efault));
            }
            if Self::ranges_overlap(i128::from(events_buf), trit_len, resp_start, 81) {
                return SyscallOutcome::Done(Err(SysError::Einval));
            }
        }
        let cap = match usize::try_from(max_events) {
            Ok(n) => n,
            Err(_) => return SyscallOutcome::Done(Err(SysError::Enomem)),
        };
        match self.host.gui_poll_events(win_id, cap, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => SyscallOutcome::Done(Err(err)),
            IoOpOutcome::Ready(Ok((events, remaining))) => {
                let count = events.len().min(cap);
                let memory = Self::exclusive(&mut self.memory);
                for (idx, event) in events.iter().take(count).enumerate() {
                    let words = event.to_words();
                    let base = events_buf + (idx as i64) * ((GUI_EVENT_WORDS as i64) * 27);
                    for (j, word) in words.into_iter().enumerate() {
                        memory
                            .write_int_unchecked(base + (j as i64) * 27, Width::W27, word)
                            .expect("event word fits W27");
                    }
                }
                SyscallOutcome::Done(Ok((count as i64, remaining as i64)))
            }
        }
    }

    fn dispatch_gui_sync(
        &mut self,
        resp_addr: i64,
        nr: i64,
        args: [i64; 4],
    ) -> Result<(i64, i64), SysError> {
        let [a0, a1, a2, a3] = args;
        let resp_start = i128::from(resp_addr);
        match nr {
            // 45 SYS_GUI_OPEN_WINDOW(desc_addr)
            45 => {
                let [title_ptr, title_len, w, h, flags_word, reserved] =
                    self.read_w27_block::<6>(a0)?;
                if reserved != 0
                    || !(1..=MAX_TEXTURE_DIM).contains(&w)
                    || !(1..=MAX_TEXTURE_DIM).contains(&h)
                {
                    return Err(SysError::Einval);
                }
                let flags = WindowFlags::from_word(flags_word)?;
                let title = self.read_utf8_trytes(title_ptr, title_len, MAX_TITLE_BYTES)?;
                let cfg = WindowConfig {
                    title,
                    width: w as u32,
                    height: h as u32,
                    flags,
                };
                let win_id = self.host.gui_open_window(&cfg)?;
                Ok((win_id, 0))
            }
            // 46 SYS_GUI_CLOSE_WINDOW(win_id)
            46 => {
                self.host.gui_close_window(a0)?;
                Ok((0, 0))
            }
            // 48 SYS_GUI_SUBMIT(win_id, cmd_buf, cmd_count, flags)
            48 => {
                let (win_id, cmd_buf, cmd_count, flags) = (a0, a1, a2, a3);
                if !(0..=MAX_DRAW_CMDS).contains(&cmd_count) {
                    return Err(SysError::Einval);
                }
                let count = cmd_count as usize;
                let mut raw_cmds = Vec::with_capacity(count);
                if count > 0 {
                    let trit_len = i128::from(cmd_count) * ((DRAW_CMD_WORDS as i128) * 27);
                    self.memory
                        .check_range(i128::from(cmd_buf), trit_len, AccessKind::Read)
                        .map_err(|_| SysError::Efault)?;
                    let memory = Self::exclusive(&mut self.memory);
                    for i in 0..count {
                        let base = cmd_buf + (i as i64) * ((DRAW_CMD_WORDS as i64) * 27);
                        let mut words = [0_i64; DRAW_CMD_WORDS];
                        for (j, slot) in words.iter_mut().enumerate() {
                            *slot = memory
                                .read_int_exclusive_unchecked(base + (j as i64) * 27, Width::W27);
                        }
                        raw_cmds.push(words);
                    }
                }
                let mut cmds = Vec::with_capacity(count);
                for w in raw_cmds {
                    cmds.push(self.decode_draw_cmd(w)?);
                }
                let seq = self.host.gui_submit(win_id, cmds, flags)?;
                Ok((seq, 0))
            }
            // 49 SYS_GUI_TEXTURE_UPLOAD(win_id, desc_addr)
            49 => {
                let [tex_id, w, h, pixel_ptr, pixel_len, format] = self.read_w27_block::<6>(a1)?;
                if tex_id < 0
                    || !(1..=MAX_TEXTURE_DIM).contains(&w)
                    || !(1..=MAX_TEXTURE_DIM).contains(&h)
                    || !matches!(format, 0 | 1)
                {
                    return Err(SysError::Einval);
                }
                let pixels = w.checked_mul(h).ok_or(SysError::Einval)?;
                let rgba8 = if format == 0 {
                    let expected = pixels.checked_mul(4).ok_or(SysError::Einval)?;
                    if pixel_len != expected {
                        return Err(SysError::Einval);
                    }
                    let trit_len = i128::from(pixel_len) * 9;
                    self.memory
                        .check_range(i128::from(pixel_ptr), trit_len, AccessKind::Read)
                        .map_err(|_| SysError::Efault)?;
                    let n = usize::try_from(pixel_len).map_err(|_| SysError::Enomem)?;
                    let mut out = Vec::with_capacity(n);
                    let memory = Self::exclusive(&mut self.memory);
                    for i in 0..n {
                        let val = memory
                            .read_int_exclusive_unchecked(pixel_ptr + (i as i64) * 9, Width::W9);
                        if !(0..=255).contains(&val) {
                            return Err(SysError::Einval);
                        }
                        out.push(val as u8);
                    }
                    out
                } else {
                    if pixel_len != pixels {
                        return Err(SysError::Einval);
                    }
                    let trit_len = i128::from(pixel_len) * 27;
                    self.memory
                        .check_range(i128::from(pixel_ptr), trit_len, AccessKind::Read)
                        .map_err(|_| SysError::Efault)?;
                    let n = usize::try_from(pixel_len).map_err(|_| SysError::Enomem)?;
                    let mut out = Vec::with_capacity(n * 4);
                    let memory = Self::exclusive(&mut self.memory);
                    for i in 0..n {
                        let word = memory
                            .read_int_exclusive_unchecked(pixel_ptr + (i as i64) * 27, Width::W27);
                        let packed = Self::decode_rgba_u32(word)?;
                        out.extend_from_slice(&packed.to_be_bytes());
                    }
                    out
                };
                let id = self.host.gui_texture_upload(
                    a0,
                    TextureUpload {
                        tex_id,
                        width: w as u32,
                        height: h as u32,
                        rgba8,
                    },
                )?;
                Ok((id, 0))
            }
            // 50 SYS_GUI_TEXTURE_FREE(win_id, tex_id)
            50 => {
                self.host.gui_texture_free(a0, a1)?;
                Ok((0, 0))
            }
            // 51 SYS_GUI_MEASURE_TEXT(win_id, text_ptr, text_len, size_and_style)
            51 => {
                if a3 < 1 {
                    return Err(SysError::Einval);
                }
                let size_px = a3 % 65_536;
                let style = a3 / 65_536;
                if !(1..=512).contains(&size_px)
                    || !(0..=i64::from(MAX_TEXT_STYLE)).contains(&style)
                {
                    return Err(SysError::Einval);
                }
                let text = self.read_utf8_trytes(a1, a2, MAX_TEXT_BYTES)?;
                let m = self
                    .host
                    .gui_measure_text(a0, &text, size_px as u32, style as u32)?;
                Ok((m.width_px, m.height_px))
            }
            // 52 SYS_GUI_WINDOW_CTL(win_id, cmd, arg0, arg1)
            52 => self.dispatch_gui_window_ctl(resp_start, a0, a1, a2, a3),
            _ => Err(SysError::Enosys),
        }
    }

    fn decode_draw_cmd(&mut self, w: [i64; DRAW_CMD_WORDS]) -> Result<DrawCmd, SysError> {
        match w[0] {
            0 => Ok(DrawCmd::Clear {
                rgba: Self::decode_rgba_u32(w[1])?,
            }),
            1 => {
                if w[6] < 0 {
                    return Err(SysError::Einval);
                }
                Ok(DrawCmd::FillRect {
                    x: w[1],
                    y: w[2],
                    w: w[3],
                    h: w[4],
                    rgba: Self::decode_rgba_u32(w[5])?,
                    radius: w[6],
                })
            }
            2 => {
                if w[6] < 0 || w[7] < 0 {
                    return Err(SysError::Einval);
                }
                Ok(DrawCmd::StrokeRect {
                    x: w[1],
                    y: w[2],
                    w: w[3],
                    h: w[4],
                    rgba: Self::decode_rgba_u32(w[5])?,
                    thickness: w[6],
                    radius: w[7],
                })
            }
            3 => {
                if w[6] < 0 {
                    return Err(SysError::Einval);
                }
                Ok(DrawCmd::Line {
                    x1: w[1],
                    y1: w[2],
                    x2: w[3],
                    y2: w[4],
                    rgba: Self::decode_rgba_u32(w[5])?,
                    thickness: w[6],
                })
            }
            4 => Ok(DrawCmd::PushClip {
                x: w[1],
                y: w[2],
                w: w[3],
                h: w[4],
            }),
            5 => Ok(DrawCmd::PopClip),
            6 => {
                if !(1..=512).contains(&w[5]) || !(0..=i64::from(MAX_TEXT_STYLE)).contains(&w[7]) {
                    return Err(SysError::Einval);
                }
                let text = self.read_utf8_trytes(w[3], w[4], MAX_TEXT_BYTES)?;
                Ok(DrawCmd::DrawText {
                    x: w[1],
                    y: w[2],
                    text,
                    size_px: w[5] as u32,
                    rgba: Self::decode_rgba_u32(w[6])?,
                    style: w[7] as u32,
                })
            }
            7 => Ok(DrawCmd::BlitTexture {
                tex_id: w[1],
                dst_x: w[2],
                dst_y: w[3],
                dst_w: w[4],
                dst_h: w[5],
                src_x: w[6],
                src_y: w[7],
                src_w: w[8],
                src_h: w[9],
            }),
            8 => {
                if w[6] < 0 || w[7] < 0 {
                    return Err(SysError::Einval);
                }
                Ok(DrawCmd::BoxShadow {
                    x: w[1],
                    y: w[2],
                    w: w[3],
                    h: w[4],
                    rgba: Self::decode_rgba_u32(w[5])?,
                    radius: w[6],
                    blur_px: w[7],
                    spread_px: w[8],
                    offset_y: w[9],
                })
            }
            9 => {
                if w[5] < 0 || w[6] < 0 || w[7] < 0 {
                    return Err(SysError::Einval);
                }
                Ok(DrawCmd::BackdropBlurRect {
                    x: w[1],
                    y: w[2],
                    w: w[3],
                    h: w[4],
                    radius: w[5],
                    blur_px: w[6],
                    saturate_milli: w[7],
                    tint_rgba: Self::decode_rgba_u32(w[8])?,
                    border_rgba: Self::decode_rgba_u32(w[9])?,
                })
            }
            10 => {
                if w[8] < 0 || w[9] != 0 {
                    return Err(SysError::Einval);
                }
                Ok(DrawCmd::FillLinearGradient {
                    x: w[1],
                    y: w[2],
                    w: w[3],
                    h: w[4],
                    rgba_start: Self::decode_rgba_u32(w[5])?,
                    rgba_end: Self::decode_rgba_u32(w[6])?,
                    angle_deg_milli: w[7],
                    radius: w[8],
                })
            }
            11 => {
                if w[5] < 0 || w[6] != 0 || w[7] != 0 || w[8] != 0 || w[9] != 0 {
                    return Err(SysError::Einval);
                }
                Ok(DrawCmd::PushRoundedClip {
                    x: w[1],
                    y: w[2],
                    w: w[3],
                    h: w[4],
                    radius: w[5],
                })
            }
            12 => {
                if w[3] < 0 || w[7] < 0 || !matches!(w[8], 0 | 1) || w[9] != 0 {
                    return Err(SysError::Einval);
                }
                Ok(DrawCmd::Arc {
                    cx: w[1],
                    cy: w[2],
                    radius: w[3],
                    start_deg_milli: w[4],
                    sweep_deg_milli: w[5],
                    rgba: Self::decode_rgba_u32(w[6])?,
                    thickness: w[7],
                    cap_round: w[8] == 1,
                })
            }
            _ => Err(SysError::Einval),
        }
    }

    fn dispatch_gui_window_ctl(
        &mut self,
        resp_start: i128,
        win_id: i64,
        cmd: i64,
        arg0: i64,
        arg1: i64,
    ) -> Result<(i64, i64), SysError> {
        match cmd {
            0 => self.host.gui_get_size(win_id),
            1 => self.host.gui_get_scale_and_focus(win_id),
            2 => {
                let title = self.read_utf8_trytes(arg0, arg1, MAX_TITLE_BYTES)?;
                self.host.gui_set_title(win_id, &title)?;
                Ok((0, 0))
            }
            3 => {
                let cursor = CursorKind::from_word(arg0)?;
                self.host.gui_set_cursor(win_id, cursor)?;
                Ok((0, 0))
            }
            4 => {
                let enable = match arg0 {
                    0 => false,
                    1 => true,
                    _ => return Err(SysError::Einval),
                };
                self.host.gui_set_fullscreen(win_id, enable)?;
                Ok((0, 0))
            }
            5 => {
                if arg1 < 0 {
                    return Err(SysError::Einval);
                }
                let text = self.host.gui_clipboard_get(win_id)?;
                let bytes = text.as_bytes();
                let total = bytes.len() as i64;
                let target = total.min(arg1);
                if target > 0 {
                    let trit_len = i128::from(target) * 9;
                    self.memory
                        .check_range(i128::from(arg0), trit_len, AccessKind::Write)
                        .map_err(|_| SysError::Efault)?;
                    if Self::ranges_overlap(i128::from(arg0), trit_len, resp_start, 81) {
                        return Err(SysError::Einval);
                    }
                    let memory = Self::exclusive(&mut self.memory);
                    for (i, &b) in bytes[..target as usize].iter().enumerate() {
                        memory
                            .write_int_unchecked(arg0 + (i as i64) * 9, Width::W9, i64::from(b))
                            .expect("u8 fits W9");
                    }
                }
                Ok((target, total))
            }
            6 => {
                let text = self.read_utf8_trytes(arg0, arg1, MAX_CLIPBOARD_BYTES)?;
                self.host.gui_clipboard_set(win_id, &text)?;
                Ok((0, 0))
            }
            7 => {
                if arg0 != 0 || arg1 != 0 {
                    return Err(SysError::Einval);
                }
                self.host.gui_drag_window(win_id)?;
                Ok((0, 0))
            }
            8 => {
                if arg1 != 0 {
                    return Err(SysError::Einval);
                }
                let dir = ResizeDir::from_word(arg0)?;
                self.host.gui_drag_resize(win_id, dir)?;
                Ok((0, 0))
            }
            9 => {
                if arg1 != 0 {
                    return Err(SysError::Einval);
                }
                let enable = match arg0 {
                    0 => false,
                    1 => true,
                    _ => return Err(SysError::Einval),
                };
                self.host.gui_set_minimized(win_id, enable)?;
                Ok((0, 0))
            }
            10 => {
                if arg1 != 0 {
                    return Err(SysError::Einval);
                }
                let enable = match arg0 {
                    0 => false,
                    1 => true,
                    _ => return Err(SysError::Einval),
                };
                self.host.gui_set_maximized(win_id, enable)?;
                Ok((0, 0))
            }
            11 => {
                if arg0 != 0 || arg1 != 0 {
                    return Err(SysError::Einval);
                }
                let state = self.host.gui_get_window_state(win_id)?;
                Ok((state, 0))
            }
            12 => {
                if arg0 == 0 && arg1 == 0 {
                    self.host.gui_set_min_size(win_id, 0, 0)?;
                } else if (1..=MAX_TEXTURE_DIM).contains(&arg0)
                    && (1..=MAX_TEXTURE_DIM).contains(&arg1)
                {
                    self.host
                        .gui_set_min_size(win_id, arg0 as u32, arg1 as u32)?;
                } else {
                    return Err(SysError::Einval);
                }
                Ok((0, 0))
            }
            13 => {
                if arg0 == 0 && arg1 == 0 {
                    self.host.gui_set_max_size(win_id, 0, 0)?;
                } else if (1..=MAX_TEXTURE_DIM).contains(&arg0)
                    && (1..=MAX_TEXTURE_DIM).contains(&arg1)
                {
                    self.host
                        .gui_set_max_size(win_id, arg0 as u32, arg1 as u32)?;
                } else {
                    return Err(SysError::Einval);
                }
                Ok((0, 0))
            }
            14 => {
                let mode = BackdropMode::from_word(arg0)?;
                if !(0..=MAX_CORNER_RADIUS).contains(&arg1) {
                    return Err(SysError::Einval);
                }
                self.host.gui_set_backdrop(win_id, mode, arg1 as u32)?;
                Ok((0, 0))
            }
            15 => {
                self.host.gui_set_ime_cursor(win_id, arg0, arg1)?;
                Ok((0, 0))
            }
            _ => Err(SysError::Einval),
        }
    }
}
