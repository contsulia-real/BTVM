use btvm::host::{ClockId, Host, MemoryHost, OpenFlags, SeekWhence, Stat, SysError, Timestamp};
use btvm::vm::{ExecState, ScheduleMode, Vm};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct RecordedHostState {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub open_fds: BTreeSet<i64>,
    pub closed_fds: Vec<i64>,
    pub written_files: BTreeMap<String, Vec<u8>>,
}

struct RecordingHost {
    inner: MemoryHost,
    args: Vec<String>,
    state: Arc<Mutex<RecordedHostState>>,
    open_paths: BTreeMap<i64, String>,
}

impl RecordingHost {
    fn new(inner: MemoryHost) -> (Self, Arc<Mutex<RecordedHostState>>) {
        let args = inner.args().to_vec();
        let state = Arc::new(Mutex::new(RecordedHostState::default()));
        (
            Self {
                inner,
                args,
                state: Arc::clone(&state),
                open_paths: BTreeMap::new(),
            },
            state,
        )
    }
}

impl Host for RecordingHost {
    fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
        self.inner.read(fd, buf)
    }

    fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
        let n = self.inner.write(fd, buf)?;
        let mut st = self.state.lock().unwrap();
        if fd == 1 {
            st.stdout.extend_from_slice(&buf[..n]);
        } else if fd == 2 {
            st.stderr.extend_from_slice(&buf[..n]);
        } else if let Some(path) = self.open_paths.get(&fd) {
            st.written_files
                .entry(path.clone())
                .or_default()
                .extend_from_slice(&buf[..n]);
        }
        Ok(n)
    }

    fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError> {
        let fd = self.inner.open(dir_id, path, flags)?;
        self.state.lock().unwrap().open_fds.insert(fd);
        self.open_paths.insert(fd, path.to_string());
        Ok(fd)
    }

    fn close(&mut self, fd: i64) -> Result<(), SysError> {
        let res = self.inner.close(fd);
        if res.is_ok() {
            let mut st = self.state.lock().unwrap();
            st.open_fds.remove(&fd);
            st.closed_fds.push(fd);
            self.open_paths.remove(&fd);
        }
        res
    }

    fn seek(&mut self, fd: i64, offset: i64, whence: SeekWhence) -> Result<i64, SysError> {
        self.inner.seek(fd, offset, whence)
    }

    fn stat(&mut self, fd: i64) -> Result<Stat, SysError> {
        self.inner.stat(fd)
    }

    fn clock(&mut self, id: ClockId) -> Result<Timestamp, SysError> {
        self.inner.clock(id)
    }

    fn args(&self) -> &[String] {
        &self.args
    }
}

pub fn execute_with_mem(
    src: &str,
    mut make_host: impl FnMut() -> MemoryHost,
) -> (i64, ExecState, RecordedHostState, String) {
    let tasm = tril::compile_to_tasm(src).unwrap_or_else(|e| panic!("{e}\n{src}"));
    let tef = tril::compile_to_tef(src).unwrap_or_else(|e| panic!("{e}\n{tasm}"));
    let mut last = None;
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mem = make_host();
        let (host, state) = RecordingHost::new(mem);
        let mut vm = Vm::load_with_host(&tef, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        let exec = vm.run();
        let code = vm.exit_code().unwrap_or(0);
        let snap = std::mem::take(&mut *state.lock().unwrap());
        if let Some((prev_code, prev_exec, ref prev_out, ref prev_err)) = last {
            assert_eq!(code, prev_code, "scheduler exit mismatch");
            assert_eq!(exec, prev_exec, "scheduler exec state mismatch");
            assert_eq!(snap.stdout, *prev_out, "scheduler stdout mismatch");
            assert_eq!(snap.stderr, *prev_err, "scheduler stderr mismatch");
        }
        last = Some((code, exec, snap.stdout.clone(), snap.stderr.clone()));
        if mode == ScheduleMode::BankParallel {
            return (code, exec, snap, tasm);
        }
    }
    unreachable!()
}
