//! Interactive source & assembly debugger (`btvm debug`).

use std::io::{BufRead, Write};

use crate::vm::Vm;

use super::SharedBuffer;
use super::symbols::SymbolMap;

mod inspect;
mod render;
mod session;

use session::DebugSession;

#[allow(clippy::too_many_arguments)]
pub(super) fn run_debug_session<R: BufRead>(
    vm: Vm,
    symbols: Option<SymbolMap>,
    guest_out: SharedBuffer,
    guest_err: SharedBuffer,
    initial_cmds: &[String],
    input: &mut R,
    out: &mut dyn Write,
    interactive: bool,
) -> Result<i32, String> {
    let mut sess = DebugSession::new(vm, symbols, guest_out, guest_err);
    sess.run(initial_cmds, input, out, interactive)
}

/// Drives the interactive `btvm debug` session against explicit reader/writer streams.
#[allow(clippy::too_many_arguments)]
pub fn run_debug_session_with_io<R: BufRead>(
    vm: Vm,
    symbols_map: Option<&str>,
    guest_out: SharedBuffer,
    guest_err: SharedBuffer,
    initial_cmds: &[String],
    input: &mut R,
    out: &mut dyn Write,
    interactive: bool,
) -> Result<i32, String> {
    let symbols = match symbols_map {
        Some(text) => Some(SymbolMap::parse(text)?),
        None => None,
    };
    run_debug_session(
        vm,
        symbols,
        guest_out,
        guest_err,
        initial_cmds,
        input,
        out,
        interactive,
    )
}
