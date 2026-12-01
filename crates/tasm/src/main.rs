fn main() {
    let status = tasm::cli::run_cli(std::env::args_os().skip(1));
    std::process::exit(status);
}
