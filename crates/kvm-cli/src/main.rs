fn main() {
    let code = kvm_cli::run_cli(std::env::args().skip(1));
    if code != 0 {
        std::process::exit(code);
    }
}
