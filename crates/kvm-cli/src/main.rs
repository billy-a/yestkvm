use kvm_ipc::{DEFAULT_IPC_ENDPOINT, IpcClient, IpcRequest, IpcResponse, PeerId};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_help() {
    println!("yestkvm-cli {VERSION}");
    println!("Local-first Rust Software KVM CLI\n");
    println!("USAGE:");
    println!("    yestkvm-cli <COMMAND>\n");
    println!("COMMANDS:");
    println!("    version             Print CLI version");
    println!("    status              Query local daemon status via IPC");
    println!("    config              Display daemon settings (ports, clipboard, profile)");
    println!("    monitors            List local/remote monitors and edge links");
    println!("    clipboard <on|off>  Toggle bidirectional clipboard synchronization");
    println!("    windows [FILTER]    List unified cross-PC windows");
    println!("    peers               List paired local peers");
    println!("    add-peer <ip:port>  Register manual LAN endpoint fallback (bypass mDNS)");
    println!("    connect <ip[:port]> Initiate Noise pairing/connection via running daemon");
    println!("    disconnect          Close the active remote peer session cleanly");
    println!("    unpair <hex-id>     Remove a pinned peer from OS keystore");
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
        Some("config") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::GetConfig)) {
                Ok(IpcResponse::Config(cfg)) => {
                    println!("display_name: {}", cfg.display_name);
                    println!("listen_port: {}", cfg.listen_port);
                    println!("udp_port: {}", cfg.udp_port);
                    println!("clipboard_enabled: {}", cfg.clipboard_enabled);
                    println!("unified_alt_tab: {}", cfg.unified_alt_tab);
                    println!("network_profile: {}", cfg.network_profile);
                }
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
        }
        Some("monitors") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::ListMonitors)) {
                Ok(IpcResponse::Monitors { monitors, links }) => {
                    if monitors.is_empty() {
                        println!("No monitors reported.");
                    } else {
                        for item in monitors {
                            println!(
                                "[{}] {} ({}x{} @ {},{} DPI={}%) ",
                                item.peer_id.short_hex(),
                                item.monitor.id,
                                item.monitor.width,
                                item.monitor.height,
                                item.monitor.x,
                                item.monitor.y,
                                item.monitor.dpi_scale.0
                            );
                        }
                    }
                    for link in links {
                        println!(
                            "LINK: {}:{} {:?} -> {}:{}",
                            link.source_peer.short_hex(),
                            link.source_monitor_id,
                            link.source_edge,
                            link.target_peer.short_hex(),
                            link.target_monitor_id
                        );
                    }
                }
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
        }
        Some("clipboard") => {
            let enabled = match args.next().as_deref() {
                Some("on" | "true" | "1" | "enable") => true,
                Some("off" | "false" | "0" | "disable") => false,
                _ => {
                    eprintln!("Usage: yestkvm-cli clipboard <on|off>");
                    std::process::exit(2);
                }
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::SetClipboardEnabled { enabled })) {
                Ok(IpcResponse::Config(cfg)) => {
                    println!("clipboard_enabled: {}", cfg.clipboard_enabled);
                }
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
        }
        Some("add-peer") => {
            let Some(endpoint) = args.next() else {
                eprintln!("Usage: yestkvm-cli add-peer <ip:port>");
                std::process::exit(2);
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::AddManualPeer { endpoint })) {
                Ok(IpcResponse::Ok { message }) => println!("{message}"),
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
        }
        Some("connect") => {
            let Some(endpoint) = args.next() else {
                eprintln!("Usage: yestkvm-cli connect <ip[:port]>");
                std::process::exit(2);
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::ConnectPeer { endpoint })) {
                Ok(IpcResponse::Ok { message }) => println!("{message}"),
                Ok(IpcResponse::Error(err)) => {
                    eprintln!("Error: {err}");
                    std::process::exit(1);
                }
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
        }
        Some("disconnect") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::DisconnectPeer)) {
                Ok(IpcResponse::Ok { message }) => println!("{message}"),
                Ok(other) => println!("daemon_response: {other:?}"),
                Err(msg) => println!("daemon: offline ({msg})"),
            }
        }
        Some("unpair") => {
            let Some(hex_arg) = args.next() else {
                eprintln!("Usage: yestkvm-cli unpair <hex-id>");
                std::process::exit(2);
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let peer_id = match parse_full_peer_hex(&hex_arg) {
                Some(id) => id,
                None => match rt.block_on(query_daemon(IpcRequest::ListPeers)) {
                    Ok(IpcResponse::Peers(peers)) => {
                        let needle = hex_arg.to_ascii_lowercase();
                        peers
                            .into_iter()
                            .find(|p| p.peer_id.to_string().starts_with(&needle))
                            .map(|p| p.peer_id)
                            .unwrap_or_else(|| {
                                eprintln!("No paired peer matching '{hex_arg}'");
                                std::process::exit(2);
                            })
                    }
                    Ok(other) => {
                        eprintln!("Unexpected response while resolving peer: {other:?}");
                        std::process::exit(1);
                    }
                    Err(msg) => {
                        eprintln!("daemon: offline ({msg})");
                        std::process::exit(1);
                    }
                },
            };
            match rt.block_on(query_daemon(IpcRequest::UnpairPeer { peer_id })) {
                Ok(IpcResponse::Ok { message }) => println!("{message}"),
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

fn parse_full_peer_hex(raw: &str) -> Option<PeerId> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let (chunks, rem) = trimmed.as_bytes().as_chunks::<2>();
    if !rem.is_empty() {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (idx, chunk) in chunks.iter().enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        bytes[idx] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(PeerId::from_bytes(bytes))
}
