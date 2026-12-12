use kvm_ipc::DEFAULT_IPC_ENDPOINT;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_help() {
    println!("yestkvm-cli {VERSION}");
    println!("Local-first Rust Software KVM CLI (Phase 0 scaffold)\n");
    println!("USAGE:");
    println!("    yestkvm-cli <COMMAND>\n");
    println!("COMMANDS:");
    println!("    version    Print CLI version");
    println!("    status     Show local daemon IPC endpoint and scaffold status");
    println!("    peers      List paired local peers (active in Phase 1A)");
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("version" | "--version" | "-V") => {
            println!("yestkvm-cli {VERSION}");
        }
        Some("status") => {
            println!("yestkvm-cli {VERSION}");
            println!("ipc_endpoint: {DEFAULT_IPC_ENDPOINT}");
            println!("state: Phase 0 scaffold (daemon IPC client lands in Phase 1A)");
        }
        Some("peers") => {
            println!("No paired peers yet (TOFU 6-digit pairing lands in Phase 1A).");
        }
        Some("--help" | "-h") | None => {
            print_help();
        }
        Some(other) => {
            eprintln!("Unknown command: {other}");
            print_help();
            std::process::exit(2);
        }
    }
}
