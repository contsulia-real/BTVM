#![forbid(unsafe_code)]

use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("tril-lsp {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!(
                    "tril-lsp {}\n\nUsage:\n  tril-lsp [--stdio]\n  tril-lsp --version | -V\n  tril-lsp --help | -h",
                    env!("CARGO_PKG_VERSION")
                );
                return ExitCode::SUCCESS;
            }
            "--stdio" => {}
            other => {
                eprintln!("unknown argument '{other}' (try --help)");
                return ExitCode::FAILURE;
            }
        }
    }

    if let Err(err) = tril_lsp::run_stdio() {
        eprintln!("tril-lsp fatal error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
