use kvm_ipc::{DEFAULT_IPC_ENDPOINT, IpcClient, IpcRequest, IpcResponse};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_help() {
    println!("yestkvm-cli {VERSION}");
    println!("Local-first Rust Software KVM CLI\n");
    println!("USAGE:");
    println!("    yestkvm-cli <COMMAND>\n");
    println!("COMMANDS:");
    println!("    version             Print CLI version");
    println!("    status              Query local daemon status via IPC");
    println!("    windows [FILTER]    List unified cross-PC windows");
    println!("    peers               List paired local peers");
}

async fn query_daemon(req: IpcRequest) -> Result<IpcResponse, String> {
    let mut client = IpcClient::connect(DEFAULT_IPC_ENDPOINT)
        .await
        .map_err(|e| format!("daemon not running at {DEFAULT_IPC_ENDPOINT} ({e})"))?;
    client
        .request(&req)
        .await
        .map_err(|e| format!("IPC request failed: {e}"))
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("version" | "--version" | "-V") => {
            println!("yestkvm-cli {VERSION}");
        }
        Some("status") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            println!("yestkvm-cli {VERSION}");
            println!("ipc_endpoint: {DEFAULT_IPC_ENDPOINT}");
            match rt.block_on(query_daemon(IpcRequest::GetStatus)) {
                Ok(IpcResponse::Status {
                    active_peer,
                    peer_count,
                    window_count,
                }) => {
                    println!("daemon: online");
                    println!("active_peer: {active_peer:?}");
                    println!("peer_count: {peer_count}");
                    println!("window_count: {window_count}");
                }
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
        }
        Some("windows") => {
            let filter = args.next().unwrap_or_default();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::ListWindows { filter })) {
                Ok(IpcResponse::Windows(wins)) => {
                    if wins.is_empty() {
                        println!("No matching windows.");
                    } else {
                        for w in wins {
                            let badge = if w.is_elevated { " [UIPI/ADMIN]" } else { "" };
                            println!("[{}] {} — {}{}", w.peer_name, w.app_name, w.title, badge);
                        }
                    }
                }
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
        }
        Some("peers") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::ListPeers)) {
                Ok(IpcResponse::Peers(peers)) => {
                    if peers.is_empty() {
                        println!("No active peers reported.");
                    } else {
                        for p in peers {
                            println!(
                                "{} ({}) connected={}",
                                p.display_name,
                                p.peer_id.short_hex(),
                                p.connected
                            );
                        }
                    }
                }
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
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
