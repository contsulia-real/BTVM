#![forbid(unsafe_code)]
//! Language Server Protocol (LSP) server for the Tril language and `trit` workspaces.

pub mod index;
pub mod server;
#[cfg(test)]
mod tests;
pub mod transport;
pub mod uri;
pub mod workspace;

use std::io::{self, BufReader, BufWriter};

/// Runs the Tril LSP server over standard input and standard output using JSON-RPC 2.0 framing.
pub fn run_stdio() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    let mut server = server::LspServer::new();
    server.serve(&mut reader, &mut writer)
}
