//! `trit` — Project manager and build/test pipeline binary for Tril & BTVM.

use std::env;
use std::process;

fn main() {
    let builder = std::thread::Builder::new()
        .name("trit".into())
        .stack_size(8 * 1024 * 1024);
    let handle = builder.spawn(|| trit::cli::run_cli(env::args_os().skip(1)));
    let code = match handle {
        Ok(h) => match h.join() {
            Ok(code) => code,
            Err(_) => process::exit(101),
        },
        Err(_) => trit::cli::run_cli(env::args_os().skip(1)),
    };
    process::exit(code);
}
