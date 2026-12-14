//! P2-G acceptance tests: SYS_GUI_* (45..=52), MemoryDisplay, focus-bound WhileInUse, and WaitingIo polling.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use btvm::core::Width;
use btvm::gui::{
    BackdropMode, CursorKind, DrawCmd, GuiEvent, GuiEventKind, ResizeDir, TextMetrics,
    TextureUpload, WindowConfig,
};
use btvm::host::{Host, IoOpOutcome, MemoryHost, SysError};
use btvm::perm::{
    MemoryPermissionStore, PermissionGrant, PermissionKind, PermissionRequest, ProgramIdentity,
};
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};
use tasm::{assemble, disassemble};

const MODES: [ScheduleMode; 2] = [ScheduleMode::RoundRobin, ScheduleMode::BankParallel];

fn build(source: &str) -> TefProgram {
    let program = assemble(source).unwrap();
    assert_eq!(assemble(&disassemble(&program)).unwrap(), program);
    program
}

fn word(vm: &Vm, addr: i64) -> i64 {
    vm.memory().read_int(addr.into(), Width::W27).unwrap()
}

fn resp(vm: &Vm, addr: i64) -> (i64, i64, i64) {
    (word(vm, addr), word(vm, addr + 27), word(vm, addr + 54))
}

struct SharedMemoryHost(Rc<RefCell<MemoryHost>>);

impl Host for SharedMemoryHost {
    fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
        self.0.borrow_mut().read(fd, buf)
    }
    fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
        self.0.borrow_mut().write(fd, buf)
    }
    fn open(
        &mut self,
        dir_id: i64,
        path: &str,
        flags: btvm::host::OpenFlags,
    ) -> Result<i64, SysError> {
        self.0.borrow_mut().open(dir_id, path, flags)
    }
    fn close(&mut self, fd: i64) -> Result<(), SysError> {
        self.0.borrow_mut().close(fd)
    }
    fn seek(
        &mut self,
        fd: i64,
        offset: i64,
        whence: btvm::host::SeekWhence,
    ) -> Result<i64, SysError> {
        self.0.borrow_mut().seek(fd, offset, whence)
    }
    fn stat(&mut self, fd: i64) -> Result<btvm::host::Stat, SysError> {
        self.0.borrow_mut().stat(fd)
    }
    fn clock(&mut self, id: btvm::host::ClockId) -> Result<btvm::host::Timestamp, SysError> {
        self.0.borrow_mut().clock(id)
    }
    fn args(&self) -> &[String] {
        &[]
    }
    fn set_program_identity(&mut self, identity: Option<ProgramIdentity>) {
        self.0.borrow_mut().set_program_identity(identity);
    }
    fn is_session_in_use(&self) -> bool {
        self.0.borrow().is_session_in_use()
    }
    fn request_permission(&mut self, req: &PermissionRequest<'_>) -> PermissionGrant {
        self.0.borrow_mut().request_permission(req)
    }
    fn authorize(&mut self, kind: PermissionKind, target: &str) -> Result<(), SysError> {
        self.0.borrow_mut().authorize(kind, target)
    }
    fn poll_waiters(&mut self, timeout_ms: u64) -> bool {
        self.0.borrow_mut().poll_waiters(timeout_ms)
    }
    fn gui_open_window(&mut self, cfg: &WindowConfig) -> Result<i64, SysError> {
        self.0.borrow_mut().gui_open_window(cfg)
    }
    fn gui_close_window(&mut self, win_id: i64) -> Result<(), SysError> {
        self.0.borrow_mut().gui_close_window(win_id)
    }
    fn gui_poll_events(
        &mut self,
        win_id: i64,
        max_events: usize,
        timeout_ms: i64,
    ) -> IoOpOutcome<(Vec<GuiEvent>, usize)> {
        self.0
            .borrow_mut()
            .gui_poll_events(win_id, max_events, timeout_ms)
    }
    fn gui_submit(&mut self, win_id: i64, cmds: Vec<DrawCmd>, flags: i64) -> Result<i64, SysError> {
        self.0.borrow_mut().gui_submit(win_id, cmds, flags)
    }
    fn gui_texture_upload(&mut self, win_id: i64, upload: TextureUpload) -> Result<i64, SysError> {
        self.0.borrow_mut().gui_texture_upload(win_id, upload)
    }
    fn gui_texture_free(&mut self, win_id: i64, tex_id: i64) -> Result<(), SysError> {
        self.0.borrow_mut().gui_texture_free(win_id, tex_id)
    }
    fn gui_measure_text(
        &mut self,
        win_id: i64,
        text: &str,
        size_px: u32,
        style: u32,
    ) -> Result<TextMetrics, SysError> {
        self.0
            .borrow_mut()
            .gui_measure_text(win_id, text, size_px, style)
    }
    fn gui_get_size(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.0.borrow().gui_get_size(win_id)
    }
    fn gui_get_scale_and_focus(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.0.borrow().gui_get_scale_and_focus(win_id)
    }
    fn gui_set_title(&mut self, win_id: i64, title: &str) -> Result<(), SysError> {
        self.0.borrow_mut().gui_set_title(win_id, title)
    }
    fn gui_set_cursor(&mut self, win_id: i64, cursor: CursorKind) -> Result<(), SysError> {
        self.0.borrow_mut().gui_set_cursor(win_id, cursor)
    }
    fn gui_set_fullscreen(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.0.borrow_mut().gui_set_fullscreen(win_id, enable)
    }
    fn gui_clipboard_get(&mut self, win_id: i64) -> Result<String, SysError> {
        self.0.borrow_mut().gui_clipboard_get(win_id)
    }
    fn gui_clipboard_set(&mut self, win_id: i64, text: &str) -> Result<(), SysError> {
        self.0.borrow_mut().gui_clipboard_set(win_id, text)
    }
    fn gui_drag_window(&mut self, win_id: i64) -> Result<(), SysError> {
        self.0.borrow_mut().gui_drag_window(win_id)
    }
    fn gui_drag_resize(&mut self, win_id: i64, dir: ResizeDir) -> Result<(), SysError> {
        self.0.borrow_mut().gui_drag_resize(win_id, dir)
    }
    fn gui_set_minimized(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.0.borrow_mut().gui_set_minimized(win_id, enable)
    }
    fn gui_set_maximized(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.0.borrow_mut().gui_set_maximized(win_id, enable)
    }
    fn gui_get_window_state(&self, win_id: i64) -> Result<i64, SysError> {
        self.0.borrow().gui_get_window_state(win_id)
    }
    fn gui_set_min_size(&mut self, win_id: i64, min_w: u32, min_h: u32) -> Result<(), SysError> {
        self.0.borrow_mut().gui_set_min_size(win_id, min_w, min_h)
    }
    fn gui_set_max_size(&mut self, win_id: i64, max_w: u32, max_h: u32) -> Result<(), SysError> {
        self.0.borrow_mut().gui_set_max_size(win_id, max_w, max_h)
    }
    fn gui_set_backdrop(
        &mut self,
        win_id: i64,
        mode: BackdropMode,
        corner_radius: u32,
    ) -> Result<(), SysError> {
        self.0
            .borrow_mut()
            .gui_set_backdrop(win_id, mode, corner_radius)
    }
    fn gui_set_ime_cursor(&mut self, win_id: i64, x: i64, y: i64) -> Result<(), SysError> {
        self.0.borrow_mut().gui_set_ime_cursor(win_id, x, y)
    }
}

#[test]
fn gui_permissions_matrix_and_focus_bound_while_in_use() {
    // 1. Undeclared gui:window => EACCES, zero prompts.
    let mut no_perm = build(
        r#"
.meta "no_gui_perm", "0.1.0"
.entry 0
.segment code, 0, rx
    SYSCALL [r_open], [req_open]
    HALT
.segment data, 2000, rw
r_open: .zero 81
req_open:
    .word 45
    .word win_desc
    .word 0
    .word 0
    .word 0
win_desc:
    .word title
    .word 3
    .word 320
    .word 240
    .word 1
    .word 0
title: .utf8 "App"
"#,
    );
    no_perm.finalize_hash().unwrap();

    let mut host_no = MemoryHost::new();
    host_no.set_permission_handler(|_| panic!("undeclared gui:window must never prompt"));
    let mut vm_no = Vm::load_with_host(&no_perm, Box::new(host_no)).unwrap();
    assert_eq!(vm_no.run(), ExecState::Halted);
    assert_eq!(resp(&vm_no, 2000), (SysError::Eacces.code(), 0, 0));

    // 2. Declared gui:window + gui:clipboard:read, missing gui:fullscreen => fullscreen denied with 0 prompts.
    let mut fs_denied = build(
        r#"
.meta "gui_app", "0.1.0"
.perm "gui:window"
.perm "gui:clipboard:read"
.entry 0
.segment code, 0, rx
    SYSCALL [r_open], [req_open]
    SYSCALL [r_fs], [req_fs]
    HALT
.segment data, 2000, rw
r_open: .zero 81
r_fs: .zero 81
req_open:
    .word 45
    .word win_desc
    .word 0
    .word 0
    .word 0
req_fs:
    .word 52
    .word 1
    .word 4
    .word 1
    .word 0
win_desc:
    .word title
    .word 3
    .word 320
    .word 240
    .word 1
    .word 0
title: .utf8 "App"
"#,
    );
    fs_denied.finalize_hash().unwrap();

    let mut host_fs = MemoryHost::new();
    host_fs.set_permission_handler(|req| {
        assert_eq!(req.display_scope(), "gui:window");
        PermissionGrant::Once
    });
    let mut vm_fs = Vm::load_with_host(&fs_denied, Box::new(host_fs)).unwrap();
    assert_eq!(vm_fs.run(), ExecState::Halted);
    assert_eq!(resp(&vm_fs, 2000), (0, 1, 0));
    assert_eq!(resp(&vm_fs, 2081), (SysError::Eacces.code(), 0, 0));

    // 3. Focus-bound WhileInUse on gui:clipboard:read:
    //    focused => succeeds; window unfocused via MemoryDisplay => silently returns EACCES without prompting;
    //    refocused => succeeds again!
    let mut clip_prog = build(
        r#"
.meta "clip_app", "0.1.0"
.perm "gui:window"
.perm "gui:clipboard:read"
.entry 0
.segment code, 0, rx
    SYSCALL [r_open], [req_open]
    SYSCALL [r_clip1], [req_clip1]
    SYSCALL [r_clip2], [req_clip2]
    HALT
.segment data, 2000, rw
r_open: .zero 81
r_clip1: .zero 81
r_clip2: .zero 81
out_buf: .zero 90
req_open:
    .word 45
    .word win_desc
    .word 0
    .word 0
    .word 0
req_clip1:
    .word 52
    .word 1
    .word 5
    .word out_buf
    .word 10
req_clip2:
    .word 52
    .word 1
    .word 5
    .word out_buf
    .word 10
win_desc:
    .word title
    .word 3
    .word 320
    .word 240
    .word 1
    .word 0
title: .utf8 "App"
"#,
    );
    clip_prog.finalize_hash().unwrap();

    let store = Arc::new(Mutex::new(MemoryPermissionStore::new()));
    let mut inner = MemoryHost::new().with_shared_perm_store(Arc::clone(&store));
    inner.display_mut().set_clipboard_host("secret");
    inner.set_permission_handler(|_| PermissionGrant::WhileInUse);
    let shared = Rc::new(RefCell::new(inner));
    let mut vm =
        Vm::load_with_host(&clip_prog, Box::new(SharedMemoryHost(Rc::clone(&shared)))).unwrap();

    // Step 1: SYS_GUI_OPEN_WINDOW
    assert_eq!(vm.step(), ExecState::Running);
    assert_eq!(resp(&vm, 2000), (0, 1, 0));

    // Unfocus window 1 -> clipboard read silently denied (no fault, no prompt)!
    shared
        .borrow_mut()
        .display_mut()
        .set_focus(1, false)
        .unwrap();
    assert_eq!(vm.step(), ExecState::Running);
    assert_eq!(resp(&vm, 2081), (SysError::Eacces.code(), 0, 0));

    // Refocus window 1 -> clipboard read succeeds via WhileInUse!
    shared
        .borrow_mut()
        .display_mut()
        .set_focus(1, true)
        .unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(resp(&vm, 2162), (0, 6, 6));
    assert_eq!(shared.borrow().permission_prompt_count(), 2);

    // Second session using persisted store: 0 prompts, unfocused silent EACCES, refocused Ok!
    let mut inner2 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store));
    inner2.display_mut().set_clipboard_host("secret");
    inner2.set_permission_handler(|_| panic!("persisted WhileInUse must never prompt"));
    let shared2 = Rc::new(RefCell::new(inner2));
    let mut vm2 =
        Vm::load_with_host(&clip_prog, Box::new(SharedMemoryHost(Rc::clone(&shared2)))).unwrap();
    assert_eq!(vm2.step(), ExecState::Running);
    assert_eq!(resp(&vm2, 2000), (0, 1, 0));
    shared2
        .borrow_mut()
        .display_mut()
        .set_focus(1, false)
        .unwrap();
    assert_eq!(vm2.step(), ExecState::Running);
    assert_eq!(resp(&vm2, 2081), (SysError::Eacces.code(), 0, 0));
    shared2
        .borrow_mut()
        .display_mut()
        .set_focus(1, true)
        .unwrap();
    assert_eq!(vm2.run(), ExecState::Halted);
    assert_eq!(resp(&vm2, 2162), (0, 6, 6));
    assert_eq!(shared2.borrow().permission_prompt_count(), 0);
}

#[test]
fn gui_submit_textures_measure_and_window_ctl() {
    let mut prog = build(
        r#"
.meta "canvas_app", "0.1.0"
.perm "gui:window"
.perm "gui:fullscreen"
.perm "gui:clipboard:read"
.perm "gui:clipboard:write"
.entry 0
.segment code, 0, rx
    SYSCALL [r_open], [req_open]
    SYSCALL [r_tex0], [req_tex0]
    SYSCALL [r_tex1], [req_tex1]
    SYSCALL [r_meas], [req_meas]
    SYSCALL [r_sub], [req_sub]
    SYSCALL [r_bad_sub], [req_bad_sub]
    SYSCALL [r_size], [req_size]
    SYSCALL [r_focus], [req_focus]
    SYSCALL [r_title], [req_title]
    SYSCALL [r_cursor], [req_cursor]
    SYSCALL [r_fs], [req_fs]
    SYSCALL [r_cset], [req_cset]
    SYSCALL [r_cget], [req_cget]
    SYSCALL [r_tfree], [req_tfree]
    SYSCALL [r_close], [req_close]
    HALT
.segment data, 4000, rw
r_open: .zero 81
r_tex0: .zero 81
r_tex1: .zero 81
r_meas: .zero 81
r_sub: .zero 81
r_bad_sub: .zero 81
r_size: .zero 81
r_focus: .zero 81
r_title: .zero 81
r_cursor: .zero 81
r_fs: .zero 81
r_cset: .zero 81
r_cget: .zero 81
r_tfree: .zero 81
r_close: .zero 81
clip_out: .zero 180

win_desc:
    .word title_str
    .word 9
    .word 640
    .word 480
    .word 4
    .word 0

tex0_desc:
    .word 0
    .word 2
    .word 1
    .word pix0
    .word 8
    .word 0

tex1_desc:
    .word 0
    .word 2
    .word 1
    .word pix1
    .word 2
    .word 1

pix0:
    .tryte 255
    .tryte 0
    .tryte 0
    .tryte 255
    .tryte 0
    .tryte 255
    .tryte 0
    .tryte 255

pix1:
    .word 4278190335
    .word 16711935

title_str: .utf8 "BTVM Game"
new_title: .utf8 "Updated"
hello_str: .utf8 "Hello"
clip_in: .utf8 "tril-gui"

cmds:
    ; 0: Clear(0x102030FF)
    .word 0
    .word 270545151
    .zero 216
    ; 1: FillRect(10, 20, 100, 40, 0xFF0000FF, 4)
    .word 1
    .word 10
    .word 20
    .word 100
    .word 40
    .word 4278190335
    .word 4
    .zero 81
    ; 2: StrokeRect(10, 20, 100, 40, 0xFFFFFFFF, 2, 4)
    .word 2
    .word 10
    .word 20
    .word 100
    .word 40
    .word 4294967295
    .word 2
    .word 4
    .zero 54
    ; 3: Line(0, 0, 50, 50, 0x00FF00FF, 3)
    .word 3
    .word 0
    .word 0
    .word 50
    .word 50
    .word 16711935
    .word 3
    .zero 81
    ; 4: PushClip(0, 0, 200, 200)
    .word 4
    .word 0
    .word 0
    .word 200
    .word 200
    .zero 135
    ; 6: DrawText(12, 24, hello_str, 5, 20, 0xFFFFFFFF, 1)
    .word 6
    .word 12
    .word 24
    .word hello_str
    .word 5
    .word 20
    .word 4294967295
    .word 1
    .zero 54
    ; 7: BlitTexture(1, 0, 0, 32, 32, 0, 0, 2, 1)
    .word 7
    .word 1
    .word 0
    .word 0
    .word 32
    .word 32
    .word 0
    .word 0
    .word 2
    .word 1
    ; 5: PopClip
    .word 5
    .zero 243

bad_cmds:
    .word 7
    .word 999
    .zero 216

req_open:
    .word 45
    .word win_desc
    .word 0
    .word 0
    .word 0
req_tex0:
    .word 49
    .word 1
    .word tex0_desc
    .word 0
    .word 0
req_tex1:
    .word 49
    .word 1
    .word tex1_desc
    .word 0
    .word 0
req_meas:
    .word 51
    .word 1
    .word hello_str
    .word 5
    .word 20
req_sub:
    .word 48
    .word 1
    .word cmds
    .word 8
    .word 0
req_bad_sub:
    .word 48
    .word 1
    .word bad_cmds
    .word 1
    .word 0
req_size:
    .word 52
    .word 1
    .word 0
    .word 0
    .word 0
req_focus:
    .word 52
    .word 1
    .word 1
    .word 0
    .word 0
req_title:
    .word 52
    .word 1
    .word 2
    .word new_title
    .word 7
req_cursor:
    .word 52
    .word 1
    .word 3
    .word 1
    .word 0
req_fs:
    .word 52
    .word 1
    .word 4
    .word 1
    .word 0
req_cset:
    .word 52
    .word 1
    .word 6
    .word clip_in
    .word 8
req_cget:
    .word 52
    .word 1
    .word 5
    .word clip_out
    .word 20
req_tfree:
    .word 50
    .word 1
    .word 2
    .word 0
    .word 0
req_close:
    .word 46
    .word 1
    .word 0
    .word 0
    .word 0
"#,
    );
    prog.finalize_hash().unwrap();

    let mut inner = MemoryHost::new();
    inner.set_permission_handler(|_| PermissionGrant::Always);
    let shared = Rc::new(RefCell::new(inner));
    let mut vm = Vm::load_with_host(&prog, Box::new(SharedMemoryHost(Rc::clone(&shared)))).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(!vm.any_faulted());

    assert_eq!(resp(&vm, 4000), (0, 1, 0)); // open
    assert_eq!(resp(&vm, 4081), (0, 1, 0)); // tex0
    assert_eq!(resp(&vm, 4162), (0, 2, 0)); // tex1
    let (m_st, mw, mh) = resp(&vm, 4243);
    assert_eq!(m_st, 0);
    assert!(mw > 0 && mh > 0);
    assert_eq!(resp(&vm, 4324), (0, 1, 0)); // submit frame 1
    assert_eq!(resp(&vm, 4405), (SysError::Ebadf.code(), 0, 0)); // bad texture id
    assert_eq!(resp(&vm, 4486), (0, 640, 480)); // get_size
    assert_eq!(resp(&vm, 4567), (0, 1000, 1)); // scale & focus
    assert_eq!(resp(&vm, 4648), (0, 0, 0)); // set_title
    assert_eq!(resp(&vm, 4729), (0, 0, 0)); // set_cursor
    assert_eq!(resp(&vm, 4810), (0, 0, 0)); // set_fullscreen
    assert_eq!(resp(&vm, 4891), (0, 0, 0)); // clipboard_set
    assert_eq!(resp(&vm, 4972), (0, 8, 8)); // clipboard_get
    assert_eq!(resp(&vm, 5053), (0, 0, 0)); // texture_free
    assert_eq!(resp(&vm, 5134), (0, 0, 0)); // close_window

    // Check clipboard_out bytes at 5215 == b"tril-gui"
    let got: Vec<u8> = (0..8)
        .map(|i| {
            vm.memory()
                .read_int((5215 + i * 9).into(), Width::W9)
                .unwrap() as u8
        })
        .collect();
    assert_eq!(got, b"tril-gui");
    assert_eq!(shared.borrow().display().clipboard_host(), "tril-gui");
    assert_eq!(shared.borrow().display().window_count(), 0);
}

#[test]
fn gui_poll_events_and_waiting_io_cooperative_in_both_modes() {
    // 1. Poll events (empty timeout=0 => (0, 0); queued events drain accurately; timeout=10 => ETIMEDOUT).
    let mut poll_prog = build(
        r#"
.meta "poll_app", "0.1.0"
.perm "gui:window"
.entry 0
.segment code, 0, rx
    SYSCALL [r_open], [req_open]
    SYSCALL [r_p0], [req_p0]
    SYSCALL [r_p1], [req_p1]
    SYSCALL [r_pt], [req_pt]
    HALT
.segment data, 2000, rw
r_open: .zero 81
r_p0: .zero 81
r_p1: .zero 81
r_pt: .zero 81
ev_buf: .zero 648
req_open:
    .word 45
    .word win_desc
    .word 0
    .word 0
    .word 0
req_p0:
    .word 47
    .word 1
    .word ev_buf
    .word 3
    .word 0
req_p1:
    .word 47
    .word 1
    .word ev_buf
    .word 2
    .word 0
req_pt:
    .word 47
    .word 1
    .word ev_buf
    .word 2
    .word 10
win_desc:
    .word title
    .word 4
    .word 320
    .word 240
    .word 1
    .word 0
title: .utf8 "Poll"
"#,
    );
    poll_prog.finalize_hash().unwrap();

    for mode in MODES {
        let mut inner = MemoryHost::new();
        inner.set_permission_handler(|_| PermissionGrant::Once);
        inner.set_poll_clock_step_ns(5_000_000);
        let shared = Rc::new(RefCell::new(inner));
        let mut vm =
            Vm::load_with_host(&poll_prog, Box::new(SharedMemoryHost(Rc::clone(&shared)))).unwrap();
        vm.set_schedule_mode(mode);

        // Step open + empty non-blocking poll
        assert_eq!(vm.step(), ExecState::Running);
        assert_eq!(vm.step(), ExecState::Running);
        assert_eq!(resp(&vm, 2081), (0, 0, 0));

        // Inject 3 events into MemoryDisplay and drain 2
        {
            let mut h = shared.borrow_mut();
            h.display_mut()
                .push_event(1, GuiEvent::pointer_move(15, 25, 100))
                .unwrap();
            h.display_mut()
                .push_event(1, GuiEvent::key(65, true, false, 0, 101))
                .unwrap();
            h.display_mut()
                .push_event(1, GuiEvent::close_requested(102))
                .unwrap();
        }
        assert_eq!(vm.step(), ExecState::Running);
        assert_eq!(resp(&vm, 2162), (0, 2, 1));
        assert_eq!(word(&vm, 2324), GuiEventKind::PointerMove as i64);
        assert_eq!(word(&vm, 2324 + 27), 15);
        assert_eq!(word(&vm, 2324 + 54), 25);
        assert_eq!(word(&vm, 2324 + 216), GuiEventKind::Key as i64);
        assert_eq!(word(&vm, 2324 + 216 + 27), 65);

        // Clear remaining 1 event, then let req_pt wait 10ms -> ETIMEDOUT (-13)
        {
            let mut h = shared.borrow_mut();
            let _ = h.gui_poll_events(1, 1, 0);
        }
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(resp(&vm, 2243), (SysError::Etimedout.code(), 0, 0));
    }

    // 2. Cooperative multi-controller test:
    //    Controller 0 parks in WaitingIo on SYS_GUI_POLL_EVENTS(timeout = -1),
    //    Controller 1 continues executing without deadlock, writes result=42, and exits cleanly via SYS_EXIT(0).
    let mut coop_prog = build(
        r#"
.meta "coop_gui", "0.1.0"
.perm "gui:window"
.entry 0
.segment code, 0, rx
    SYSCALL [r_open], [req_open]
    SPAWN [child_id], [abs27(worker_ptr)], [0]
    SYSCALL [r_poll], [req_poll]
    HALT
.segment child, 1000, x
worker:
    NOP
    NOP
    COPY [done_flag], [val_42], q27(27)
    SYSCALL [r_exit], [req_exit]
    HALT
.segment data, 3000, rw
r_open: .zero 81
r_poll: .zero 81
r_exit: .zero 81
ev_buf: .zero 432
child_id: .word 0
worker_ptr: .word worker
done_flag: .word 0
val_42: .word 42
req_open:
    .word 45
    .word win_desc
    .word 0
    .word 0
    .word 0
req_poll:
    .word 47
    .word 1
    .word ev_buf
    .word 2
    .word -1
req_exit:
    .word 0
    .word 0
    .word 0
    .word 0
    .word 0
win_desc:
    .word title
    .word 4
    .word 320
    .word 240
    .word 1
    .word 0
title: .utf8 "Coop"
"#,
    );
    coop_prog.finalize_hash().unwrap();

    for mode in MODES {
        let mut host = MemoryHost::new();
        host.set_permission_handler(|_| PermissionGrant::Once);
        let mut vm = Vm::load_with_host(&coop_prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert!(!vm.any_faulted());
        assert_eq!(vm.exit_code(), Some(0));
        assert_eq!(word(&vm, 3729), 42); // done_flag
    }
}

#[test]
fn gui_phase1_chrome_controls_new_draw_cmds_and_events() {
    let mut prog = build(
        r#"
.meta "gui_phase1", "0.1.0"
.perm "gui:window"
.entry 0
.segment code, 0, rx
    SYSCALL [r_open], [req_open]
    SYSCALL [r_ctl], [req_drag]
    SYSCALL [r_ctl], [req_resize]
    SYSCALL [r_ctl], [req_min]
    SYSCALL [r_ctl], [req_max]
    SYSCALL [r_state], [req_state]
    SYSCALL [r_ctl], [req_min_sz]
    SYSCALL [r_ctl], [req_max_sz]
    SYSCALL [r_ctl], [req_backdrop]
    SYSCALL [r_ctl], [req_ime]
    SYSCALL [r_ctl], [req_cursor]
    SYSCALL [r_bad_dir], [req_bad_dir]
    SYSCALL [r_bad_style], [req_bad_style]
    SYSCALL [r_submit], [req_submit]
    SYSCALL [r_poll], [req_poll]
    HALT
.segment data, 2000, rw
r_open: .zero 81
r_ctl: .zero 81
r_state: .zero 81
r_bad_dir: .zero 81
r_bad_style: .zero 81
r_submit: .zero 81
r_poll: .zero 81
ev_buf: .zero 648
req_open:
    .word 45
    .word win_desc
    .word 0
    .word 0
    .word 0
win_desc:
    .word title
    .word 6
    .word 800
    .word 600
    .word 328
    .word 0
title: .utf8 "Sakura"
req_drag:
    .word 52
    .word 1
    .word 7
    .word 0
    .word 0
req_resize:
    .word 52
    .word 1
    .word 8
    .word 6
    .word 0
req_min:
    .word 52
    .word 1
    .word 9
    .word 1
    .word 0
req_max:
    .word 52
    .word 1
    .word 10
    .word 1
    .word 0
req_state:
    .word 52
    .word 1
    .word 11
    .word 0
    .word 0
req_min_sz:
    .word 52
    .word 1
    .word 12
    .word 320
    .word 240
req_max_sz:
    .word 52
    .word 1
    .word 13
    .word 1920
    .word 1080
req_backdrop:
    .word 52
    .word 1
    .word 14
    .word 1
    .word 16
req_ime:
    .word 52
    .word 1
    .word 15
    .word 120
    .word 260
req_cursor:
    .word 52
    .word 1
    .word 3
    .word 14
    .word 0
req_bad_dir:
    .word 52
    .word 1
    .word 8
    .word 9
    .word 0
req_bad_style:
    .word 51
    .word 1
    .word title
    .word 6
    .word 1099511627776
req_submit:
    .word 48
    .word 1
    .word cmds
    .word 6
    .word 0
req_poll:
    .word 47
    .word 1
    .word ev_buf
    .word 3
    .word 0
cmds:
    ; 8: BoxShadow
    .word 8
    .word 20
    .word 20
    .word 200
    .word 120
    .word 2970512169
    .word 20
    .word 28
    .word 0
    .word 8
    ; 9: BackdropBlurRect
    .word 9
    .word 20
    .word 20
    .word 200
    .word 120
    .word 20
    .word 20
    .word 1750
    .word 4294967232
    .word 3737045064
    ; 10: FillLinearGradient
    .word 10
    .word 40
    .word 40
    .word 120
    .word 40
    .word 2970512127
    .word 3964180991
    .word 0
    .word 9999
    .word 0
    ; 11: PushRoundedClip
    .word 11
    .word 0
    .word 0
    .word 800
    .word 600
    .word 16
    .word 0
    .word 0
    .word 0
    .word 0
    ; 12: Arc
    .word 12
    .word 100
    .word 100
    .word 12
    .word 0
    .word 270000
    .word 3964180991
    .word 3
    .word 1
    .word 0
    ; 5: PopClip
    .word 5
    .word 0
    .word 0
    .word 0
    .word 0
    .word 0
    .word 0
    .word 0
    .word 0
    .word 0
"#,
    );
    prog.finalize_hash().unwrap();

    let host = Rc::new(RefCell::new(MemoryHost::new()));
    host.borrow_mut()
        .set_permission_handler(|_| PermissionGrant::Once);
    let mut vm = Vm::load_with_host(&prog, Box::new(SharedMemoryHost(Rc::clone(&host)))).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(!vm.any_faulted());

    assert_eq!(resp(&vm, 2000), (0, 1, 0)); // r_open -> win_id 1
    assert_eq!(resp(&vm, 2081), (0, 0, 0)); // r_ctl
    // r_state = maximized(1) + minimized(3) + focused(27) = 31
    assert_eq!(resp(&vm, 2162), (0, 31, 0));
    assert_eq!(resp(&vm, 2243).0, SysError::Einval as i64); // r_bad_dir
    assert_eq!(resp(&vm, 2324).0, SysError::Einval as i64); // r_bad_style
    assert_eq!(resp(&vm, 2405), (0, 1, 0)); // r_submit -> frame 1

    let mut h = host.borrow_mut();
    let win = h.display().window(1).unwrap();
    assert!(win.flags.borderless);
    assert!(win.flags.transparent);
    assert!(win.flags.backdrop_acrylic);
    assert_eq!(win.drag_count, 1);
    assert_eq!(win.last_resize_dir, Some(ResizeDir::SouthEast));
    assert_eq!(win.min_size, Some((320, 240)));
    assert_eq!(win.max_size, Some((1920, 1080)));
    assert_eq!(win.backdrop, BackdropMode::Acrylic);
    assert_eq!(win.corner_radius, 16);
    assert_eq!(win.ime_cursor, (120, 260));
    assert_eq!(win.cursor, CursorKind::ResizeSE);
    assert_eq!(win.frames.len(), 1);
    assert_eq!(win.frames[0].len(), 6);
    assert!(matches!(win.frames[0][0], DrawCmd::BoxShadow { .. }));
    assert!(matches!(win.frames[0][1], DrawCmd::BackdropBlurRect { .. }));
    assert!(matches!(
        win.frames[0][2],
        DrawCmd::FillLinearGradient { .. }
    ));
    assert!(matches!(win.frames[0][3], DrawCmd::PushRoundedClip { .. }));
    assert!(matches!(
        win.frames[0][4],
        DrawCmd::Arc {
            cap_round: true,
            ..
        }
    ));

    // Push new events 9..=11 and verify roundtrip
    h.display_mut()
        .push_event(1, GuiEvent::cursor_left(100))
        .unwrap();
    h.display_mut()
        .set_system_prefs(1, true, true, 101)
        .unwrap();
    h.display_mut()
        .push_event(1, GuiEvent::ime_status(true, 102))
        .unwrap();
    let evs = &h.display().window(1).unwrap().events;
    assert_eq!(evs.len(), 3);
    assert_eq!(evs[0].kind, GuiEventKind::CursorLeft);
    assert_eq!(evs[1].kind, GuiEventKind::WindowStateChanged);
    assert_eq!(evs[1].params[0], 31 + 81 + 243);
    assert_eq!(evs[2].kind, GuiEventKind::ImeStatus);
}
