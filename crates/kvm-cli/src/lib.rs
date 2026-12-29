use kvm_core::{Options, WindowId};
use kvm_drivers::Driver;
use kvm_ipc::{DEFAULT_IPC_ENDPOINT, IpcClient, IpcRequest, IpcResponse, PeerId};
use kvm_stream::StreamQualityPreset;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Returns `true` when `arg` is a recognized CLI subcommand for `yestkvm` / `yestkvm-cli`.
pub fn is_cli_subcommand(arg: &str) -> bool {
    matches!(
        arg,
        "status"
            | "config"
            | "windows"
            | "peers"
            | "monitors"
            | "clipboard"
            | "set"
            | "add-peer"
            | "connect"
            | "disconnect"
            | "unpair"
            | "wake"
            | "p2p"
            | "stream"
            | "drivers"
            | "lock"
            | "unlock"
            | "diag"
            | "help"
            | "--help"
            | "-h"
    )
}

pub fn print_help() {
    println!("yestkvm {VERSION}");
    println!("Free, open-source local-LAN software KVM (GPL-3.0-or-later)\n");
    println!("USAGE:");
    println!("    yestkvm                  Launch GUI Control Center + background KVM engine");
    println!("    yestkvm --tray           Start minimized directly to the taskbar tray");
    println!("    yestkvm --daemon [...]   Run headless KVM daemon without opening GUI windows");
    println!("    yestkvm <COMMAND>        Run an IPC query/control command\n");
    println!("COMMANDS:");
    println!("    status              Query local daemon status via IPC");
    println!(
        "    config              Display daemon settings (ports, clipboard, Alt+Tab, profile)"
    );
    println!("    monitors            List local/remote monitors and edge links");
    println!("    clipboard <on|off>  Toggle bidirectional clipboard synchronization");
    println!("    set [<name> <value>] Change an option, or list them all");
    println!("    windows [FILTER]    List unified cross-PC windows");
    println!("    peers               List paired local peers");
    println!("    add-peer <ip:port>  Register manual LAN endpoint fallback (bypass mDNS)");
    println!("    connect <ip[:port]> Initiate Noise pairing/connection via running daemon");
    println!("    disconnect [PC]     Disconnect from one PC, by name or hex-id, or from all");
    println!("    unpair <hex-id>     Remove a pinned peer from OS keystore");
    println!("    wake <PC>           Wake a paired PC over the network, by name or hex-id");
    println!("    p2p <scan|on|off>   Scan or toggle Direct Wi-Fi P2P (\"net-merge\") transport");
    println!(
        "    drivers [...]       List, install or uninstall drivers (microphone, gamepad, monitor)"
    );
    println!(
        "    stream <subcmd>     Control window & display streaming (status|on|off|drag|list|start|stop|self-test|display|vdd)"
    );
    println!("    lock                Lock mouse and keyboard to this PC");
    println!("    unlock              Allow screen-edge switching again");
    println!("    diag                Probe live RTT/jitter, UDP/TCP stats & mouse scaling");
    println!("    --check             Verify self-check diagnostics");
    println!("    --version           Print application version");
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

/// Runs `yestkvm-cli` subcommands from an argument iterator and returns the OS exit code.
pub fn run_cli<I, S>(iter: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let collected: Vec<String> = iter.into_iter().map(Into::into).collect();
    let mut args = collected.into_iter();
    match args.next().as_deref() {
        Some("version" | "--version" | "-V") => {
            println!("yestkvm {VERSION}");
            0
        }
        Some("status") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            println!("yestkvm {VERSION}");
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
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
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
                            println!("[{}] {}: {}{}", w.peer_name, w.app_name, w.title, badge);
                        }
                    }
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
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
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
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
                    println!("cursor_locked: {}", cfg.cursor_locked);
                    println!("network_profile: {}", cfg.network_profile);
                    println!(
                        "window_streaming: enabled={} drag_to_stream={} preset={}",
                        cfg.window_streaming_enabled,
                        cfg.drag_to_stream_enabled,
                        cfg.stream_quality_preset
                    );
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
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
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
            }
        }
        Some("clipboard") => {
            let enabled = match args.next().as_deref() {
                Some("on" | "true" | "1" | "enable") => true,
                Some("off" | "false" | "0" | "disable") => false,
                _ => {
                    eprintln!("Usage: yestkvm clipboard <on|off>");
                    return 2;
                }
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::SetClipboardEnabled { enabled })) {
                Ok(IpcResponse::Config(cfg)) => {
                    println!("clipboard_enabled: {}", cfg.clipboard_enabled);
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
            }
        }
        Some("drivers") => handle_drivers_cli(args.collect()),
        Some("set") => {
            let change = match (args.next(), args.next()) {
                (None, _) => None,
                (Some(name), Some(value)) => Some((name, value)),
                (Some(_), None) => {
                    eprintln!("Usage: yestkvm set <name> <value>");
                    return 2;
                }
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let result = rt.block_on(async {
                let mut options = match query_daemon(IpcRequest::GetConfig).await? {
                    IpcResponse::Config(cfg) => cfg.options,
                    other => return Err(format!("unexpected response: {other:?}")),
                };
                let Some((name, value)) = change else {
                    return Ok(options);
                };
                options.set(&name, &value)?;
                match query_daemon(IpcRequest::SetOptions(options)).await? {
                    IpcResponse::Config(cfg) => Ok(cfg.options),
                    IpcResponse::Error(err) => Err(err),
                    other => Err(format!("unexpected response: {other:?}")),
                }
            });
            match result {
                Ok(options) => {
                    for name in Options::NAMES {
                        println!("{name}: {}", options.get(name).unwrap_or_default());
                    }
                    0
                }
                Err(msg) => {
                    eprintln!("Error: {msg}");
                    1
                }
            }
        }
        Some("add-peer") => {
            let Some(endpoint) = args.next() else {
                eprintln!("Usage: yestkvm add-peer <ip:port>");
                return 2;
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::AddManualPeer { endpoint })) {
                Ok(IpcResponse::Ok { message }) => {
                    println!("{message}");
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
            }
        }
        Some("connect") => {
            let Some(endpoint) = args.next() else {
                eprintln!("Usage: yestkvm connect <ip[:port]>");
                return 2;
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::ConnectPeer { endpoint })) {
                Ok(IpcResponse::Ok { message }) => {
                    println!("{message}");
                    0
                }
                Ok(IpcResponse::Error(err)) => {
                    eprintln!("Error: {err}");
                    1
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
            }
        }
        Some("disconnect") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let peer_id = match args.next() {
                None => None,
                Some(wanted) => {
                    let peers = match rt.block_on(query_daemon(IpcRequest::ListPeers)) {
                        Ok(IpcResponse::Peers(peers)) => peers,
                        _ => Vec::new(),
                    };
                    let found = peers.iter().find(|p| {
                        p.connected
                            && (p.display_name.eq_ignore_ascii_case(&wanted)
                                || p.peer_id.short_hex() == wanted
                                || p.peer_id.to_string() == wanted)
                    });
                    let Some(peer) = found else {
                        eprintln!("Not connected to {wanted}.");
                        return 1;
                    };
                    Some(peer.peer_id)
                }
            };
            match rt.block_on(query_daemon(IpcRequest::DisconnectPeer { peer_id })) {
                Ok(IpcResponse::Ok { message }) => {
                    println!("{message}");
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
            }
        }
        Some("wake") => {
            let Some(wanted) = args.next() else {
                eprintln!("Usage: yestkvm wake <PC>");
                return 2;
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let answer = rt.block_on(async {
                let peers = match query_daemon(IpcRequest::ListPeers).await? {
                    IpcResponse::Peers(peers) => peers,
                    other => return Err(format!("unexpected answer: {other:?}")),
                };
                let found = peers.iter().find(|p| {
                    p.display_name.eq_ignore_ascii_case(&wanted)
                        || p.peer_id.short_hex() == wanted
                        || p.peer_id.to_string() == wanted
                });
                let peer_id = found
                    .ok_or_else(|| format!("No paired PC is called {wanted}."))?
                    .peer_id;
                match query_daemon(IpcRequest::WakePeer { peer_id }).await? {
                    IpcResponse::Ok { message } => Ok(message),
                    IpcResponse::Error(err) => Err(err),
                    other => Err(format!("unexpected answer: {other:?}")),
                }
            });
            match answer {
                Ok(message) => {
                    println!("{message}");
                    0
                }
                Err(err) => {
                    eprintln!("{err}");
                    1
                }
            }
        }
        Some("unpair") => {
            let Some(hex_arg) = args.next() else {
                eprintln!("Usage: yestkvm unpair <hex-id>");
                return 2;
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
                        match peers
                            .into_iter()
                            .find(|p| p.peer_id.to_string().starts_with(&needle))
                            .map(|p| p.peer_id)
                        {
                            Some(id) => id,
                            None => {
                                eprintln!("No paired peer matching '{hex_arg}'");
                                return 2;
                            }
                        }
                    }
                    Ok(other) => {
                        eprintln!("Unexpected response while resolving peer: {other:?}");
                        return 1;
                    }
                    Err(msg) => {
                        eprintln!("daemon: offline ({msg})");
                        return 1;
                    }
                },
            };
            match rt.block_on(query_daemon(IpcRequest::UnpairPeer { peer_id })) {
                Ok(IpcResponse::Ok { message }) => {
                    println!("{message}");
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    0
                }
            }
        }
        Some("p2p") => {
            let sub = args.next();
            let req = match sub.as_deref() {
                Some("scan") => IpcRequest::ScanDirectLink,
                Some("on" | "true" | "1" | "enable") => IpcRequest::SetDirectP2p { enabled: true },
                Some("off" | "false" | "0" | "disable") => {
                    IpcRequest::SetDirectP2p { enabled: false }
                }
                _ => {
                    eprintln!("Usage: yestkvm p2p <scan|on|off>");
                    return 2;
                }
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(req)) {
                Ok(IpcResponse::SetupState(snap)) => {
                    println!(
                        "p2p: local={} remote={} active={} ({})",
                        snap.p2p_local_supported,
                        snap.p2p_remote_supported,
                        snap.p2p_active,
                        snap.p2p_status_text
                    );
                    println!(
                        "stream: enabled={} drag_to_stream={} preset={} hw_enc={} active={} ({})",
                        snap.window_streaming_enabled,
                        snap.drag_to_stream_enabled,
                        snap.stream_quality_preset,
                        snap.stream_hw_encoder,
                        snap.active_streams.len(),
                        snap.stream_capability_text
                    );
                    0
                }
                Ok(IpcResponse::Config(cfg)) => {
                    println!(
                        "p2p_enabled: {} p2p_active: {}",
                        cfg.p2p_enabled, cfg.p2p_active
                    );
                    if let Ok(IpcResponse::SetupState(snap)) =
                        rt.block_on(query_daemon(IpcRequest::GetSetupState))
                    {
                        println!("p2p_status: {}", snap.p2p_status_text);
                    }
                    0
                }
                Ok(IpcResponse::Error(err)) => {
                    eprintln!("Error: {err}");
                    1
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    1
                }
            }
        }
        Some("stream") => handle_stream_cli(args),
        Some(cmd @ ("lock" | "unlock")) => {
            let locked = cmd == "lock";
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::SetCursorLocked { locked })) {
                Ok(IpcResponse::Config(cfg)) => {
                    println!("cursor_locked: {}", cfg.cursor_locked);
                    0
                }
                Ok(IpcResponse::Error(err)) => {
                    eprintln!("Error: {err}");
                    1
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    1
                }
            }
        }
        Some("diag") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let _ = rt.block_on(query_daemon(IpcRequest::ProbeLatency));
            std::thread::sleep(std::time::Duration::from_millis(60));
            match rt.block_on(query_daemon(IpcRequest::GetSetupState)) {
                Ok(IpcResponse::SetupState(snap)) => {
                    let d = &snap.diagnostics;
                    println!("yestkvm {VERSION} live diagnostics");
                    println!("local: {} ({:?})", snap.display_name, snap.local_addresses);
                    println!("network_profile: {}", snap.network_profile);
                    match kvm_drivers::firewall_blocks_us(snap.network_profile == "Public") {
                        Ok(true) => println!("firewall: blocks other PCs"),
                        Ok(false) => println!("firewall: open for other PCs"),
                        Err(err) => println!("firewall: unknown ({err})"),
                    }
                    println!("status: {}", snap.connection_status);
                    if let Some(peer) = snap.connected_peer {
                        println!("peer: {} ({})", peer.display_name, peer.peer_id.short_hex());
                    } else {
                        println!("peer: none");
                    }
                    println!("remote_endpoint: {}", d.remote_endpoint);
                    println!("input_state: {}", d.input_state);
                    println!("network_quality: {}", d.network_quality);
                    println!(
                        "rtt_ms: {:.2} (min {:.2}, avg {:.2}, jitter {:.2})",
                        d.rtt_us as f64 / 1000.0,
                        d.rtt_min_us as f64 / 1000.0,
                        d.rtt_avg_us as f64 / 1000.0,
                        d.jitter_us as f64 / 1000.0
                    );
                    println!(
                        "udp: tx={} rx={} dropped={}",
                        d.udp_tx_packets, d.udp_rx_packets, d.udp_dropped_packets
                    );
                    println!("tcp: tx={} rx={}", d.tcp_tx_messages, d.tcp_rx_messages);
                    println!(
                        "clipboard: enabled={} sent={} recv={} ({})",
                        snap.clipboard_enabled,
                        d.clipboard_tx_count,
                        d.clipboard_rx_count,
                        d.clipboard_last_event
                    );
                    println!(
                        "switcher: unified_alt_tab={} windows={} previews={} icons={}",
                        snap.unified_alt_tab,
                        d.tracked_windows,
                        d.cached_thumbnails,
                        d.cached_icons
                    );
                    println!(
                        "mouse: auto_dpi={} sensitivity={}%",
                        snap.dpi_scaling_enabled, snap.mouse_sensitivity_pct
                    );
                    println!(
                        "p2p: local={} remote={} active={} ({})",
                        snap.p2p_local_supported,
                        snap.p2p_remote_supported,
                        snap.p2p_active,
                        snap.p2p_status_text
                    );
                    println!(
                        "stream: enabled={} drag_to_stream={} preset={} hw_enc={} active={} ({})",
                        snap.window_streaming_enabled,
                        snap.drag_to_stream_enabled,
                        snap.stream_quality_preset,
                        snap.stream_hw_encoder,
                        snap.active_streams.len(),
                        snap.stream_capability_text
                    );
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    println!("daemon: offline ({msg})");
                    1
                }
            }
        }
        Some("help" | "--help" | "-h") | None => {
            print_help();
            0
        }
        Some(other) => {
            eprintln!("Unknown command: {other}");
            print_help();
            2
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

fn handle_stream_cli(mut args: std::vec::IntoIter<String>) -> i32 {
    let sub = args.next();
    match sub.as_deref() {
        Some("self-test") => {
            let duration_ms = args
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(1500)
                .clamp(300, 10_000);
            match kvm_stream::run_local_loopback_self_test(None, duration_ms) {
                Ok(report) => {
                    println!("yestkvm stream self-test: PASSED");
                    println!("encoder: {}", report.encoder_name);
                    println!("hw_encoder: {}", report.hw_encoder);
                    println!("resolution: {}x{}", report.width, report.height);
                    println!("frames_encoded: {}", report.frames_encoded);
                    println!("frames_decoded: {}", report.frames_decoded);
                    println!("avg_fps: {}", report.avg_fps);
                    println!("duration_ms: {}", report.duration_ms);
                    0
                }
                Err(err) => {
                    eprintln!("yestkvm stream self-test FAILED: {err}");
                    1
                }
            }
        }
        Some("status") | None => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::GetSetupState)) {
                Ok(IpcResponse::SetupState(snap)) => {
                    println!(
                        "window_streaming: enabled={} drag_to_stream={} preset={}",
                        snap.window_streaming_enabled,
                        snap.drag_to_stream_enabled,
                        snap.stream_quality_preset
                    );
                    println!(
                        "capability: hw_encoder={} ({})",
                        snap.stream_hw_encoder, snap.stream_capability_text
                    );
                    if snap.active_streams.is_empty() {
                        println!("active_streams: none");
                    } else {
                        for st in snap.active_streams {
                            let dir = if st.outbound { "outbound" } else { "inbound" };
                            println!(
                                "stream #{}: [{}] {} ({}) {}x{} {}fps {}{}",
                                st.stream_id,
                                dir,
                                st.title,
                                st.app_name,
                                st.width,
                                st.height,
                                st.fps,
                                st.codec_name,
                                if st.game_mouse_locked {
                                    " [GAME_LOCK]"
                                } else {
                                    ""
                                }
                            );
                        }
                    }
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    let cap = kvm_stream::probe_local_stream_capabilities();
                    println!("daemon: offline ({msg})");
                    println!(
                        "capability: supported={} hw_encoder={} ({})",
                        cap.supported, cap.hw_encoder, cap.summary
                    );
                    1
                }
            }
        }
        Some("on" | "off") => {
            let enable = sub.as_deref() == Some("on");
            // A preset name, or a custom setting such as `custom 1440p 60fps 30mbps`.
            let rest: Vec<String> = args.collect();
            let requested_preset = (!rest.is_empty()).then(|| rest.join(" "));
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let (drag_to_stream, current_preset) =
                match rt.block_on(query_daemon(IpcRequest::GetConfig)) {
                    Ok(IpcResponse::Config(cfg)) => {
                        (cfg.drag_to_stream_enabled, cfg.stream_quality_preset)
                    }
                    _ => (true, "balanced".into()),
                };
            let preset = requested_preset
                .as_deref()
                .map(|s| StreamQualityPreset::from_str_lossy(s).to_string())
                .unwrap_or(current_preset);
            match rt.block_on(query_daemon(IpcRequest::SetWindowStreaming {
                enabled: enable,
                drag_to_stream,
                quality_preset: preset,
            })) {
                Ok(IpcResponse::Config(cfg)) => {
                    println!(
                        "window_streaming: enabled={} drag_to_stream={} preset={}",
                        cfg.window_streaming_enabled,
                        cfg.drag_to_stream_enabled,
                        cfg.stream_quality_preset
                    );
                    0
                }
                Ok(IpcResponse::Error(err)) => {
                    eprintln!("Error: {err}");
                    1
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    eprintln!("daemon: offline ({msg})");
                    1
                }
            }
        }
        Some("drag") => {
            let drag = match args.next().as_deref() {
                Some("on" | "true" | "1") => true,
                Some("off" | "false" | "0") => false,
                _ => {
                    eprintln!("Usage: yestkvm stream drag <on|off>");
                    return 2;
                }
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let (enabled, preset) = match rt.block_on(query_daemon(IpcRequest::GetConfig)) {
                Ok(IpcResponse::Config(cfg)) => {
                    (cfg.window_streaming_enabled, cfg.stream_quality_preset)
                }
                _ => (false, "balanced".into()),
            };
            match rt.block_on(query_daemon(IpcRequest::SetWindowStreaming {
                enabled,
                drag_to_stream: drag,
                quality_preset: preset,
            })) {
                Ok(IpcResponse::Config(cfg)) => {
                    println!(
                        "window_streaming: enabled={} drag_to_stream={} preset={}",
                        cfg.window_streaming_enabled,
                        cfg.drag_to_stream_enabled,
                        cfg.stream_quality_preset
                    );
                    0
                }
                Err(msg) => {
                    eprintln!("daemon: offline ({msg})");
                    1
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
            }
        }
        Some("list") => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let Ok(IpcResponse::SetupState(snap)) =
                rt.block_on(query_daemon(IpcRequest::GetSetupState))
            else {
                eprintln!("daemon offline");
                return 1;
            };
            match rt.block_on(query_daemon(IpcRequest::ListWindows {
                filter: String::new(),
            })) {
                Ok(IpcResponse::Windows(wins)) => {
                    for w in wins.into_iter().filter(|w| w.peer_id == snap.local_peer_id) {
                        println!("{:<12} [{}] {}", w.window_id.0, w.app_name, w.title);
                    }
                    0
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    eprintln!("daemon: offline ({msg})");
                    1
                }
            }
        }
        Some("start") => {
            let Some(query) = args.next() else {
                eprintln!("Usage: yestkvm stream start <hwnd_id_or_title>");
                return 2;
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let window_id = if let Ok(raw_id) = query.parse::<u64>() {
                WindowId(raw_id)
            } else {
                let Ok(IpcResponse::SetupState(snap)) =
                    rt.block_on(query_daemon(IpcRequest::GetSetupState))
                else {
                    eprintln!("daemon offline");
                    return 1;
                };
                let needle = query.to_ascii_lowercase();
                let Ok(IpcResponse::Windows(wins)) =
                    rt.block_on(query_daemon(IpcRequest::ListWindows {
                        filter: String::new(),
                    }))
                else {
                    eprintln!("failed querying windows from daemon");
                    return 1;
                };
                let Some(found) = wins.into_iter().find(|w| {
                    w.peer_id == snap.local_peer_id
                        && (w.title.to_ascii_lowercase().contains(&needle)
                            || w.app_name.to_ascii_lowercase().contains(&needle))
                }) else {
                    eprintln!("No local window matching '{query}'");
                    return 2;
                };
                found.window_id
            };
            match rt.block_on(query_daemon(IpcRequest::StartWindowStream { window_id })) {
                Ok(IpcResponse::Ok { message }) => {
                    println!("{message}");
                    0
                }
                Ok(IpcResponse::Error(err)) => {
                    eprintln!("Error: {err}");
                    1
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    eprintln!("daemon: offline ({msg})");
                    1
                }
            }
        }
        Some("stop") => {
            let stream_id = args.next().and_then(|s| s.parse::<u64>().ok());
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::StopWindowStream { stream_id })) {
                Ok(IpcResponse::Ok { message }) => {
                    println!("{message}");
                    0
                }
                Ok(IpcResponse::Error(err)) => {
                    eprintln!("Error: {err}");
                    1
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    eprintln!("daemon: offline ({msg})");
                    1
                }
            }
        }
        Some("display") => handle_stream_display_cli(args),
        Some("vdd") => handle_stream_vdd_cli(args),
        Some(other) => {
            eprintln!("Unknown stream subcommand '{other}'.");
            eprintln!(
                "Usage: yestkvm stream <status|on [preset]|off|drag <on|off>|list|start <id_or_title>|stop [id]|self-test [ms]|display <list|start [id]|self-test [ms]>|vdd <status|install|uninstall|extend|detach>>"
            );
            2
        }
    }
}

fn handle_stream_display_cli(mut args: std::vec::IntoIter<String>) -> i32 {
    match args.next().as_deref() {
        Some("list") | None => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            let (outputs, vdd_installed, vdd_status) =
                match rt.block_on(query_daemon(IpcRequest::GetSetupState)) {
                    Ok(IpcResponse::SetupState(snap)) => (
                        snap.display_outputs,
                        snap.vdd_installed,
                        snap.vdd_status_text,
                    ),
                    _ => {
                        let outs = kvm_stream::probe_display_outputs();
                        let state = kvm_stream::vdd_state();
                        (outs, state.is_installed(), state.summary().to_string())
                    }
                };
            println!("vdd_installed: {vdd_installed} ({vdd_status})");
            for d in outputs {
                println!(
                    "{:<14} {}x{} @ {},{} DPI={}% primary={} virtual={} [{}]",
                    d.monitor_id,
                    d.width,
                    d.height,
                    d.x,
                    d.y,
                    d.dpi_scale,
                    d.is_primary,
                    d.is_virtual,
                    d.adapter_name
                );
            }
            0
        }
        Some("start") => {
            let monitor_id = args.next().unwrap_or_default();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build CLI runtime");
            match rt.block_on(query_daemon(IpcRequest::StartDisplayStream { monitor_id })) {
                Ok(IpcResponse::Ok { message }) => {
                    println!("{message}");
                    0
                }
                Ok(IpcResponse::Error(err)) => {
                    eprintln!("Error: {err}");
                    1
                }
                Ok(other) => {
                    println!("daemon_response: {other:?}");
                    0
                }
                Err(msg) => {
                    eprintln!("daemon: offline ({msg})");
                    1
                }
            }
        }
        Some("self-test") => {
            let duration_ms = args
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(1500)
                .clamp(300, 10_000);
            match kvm_stream::run_display_loopback_self_test(None, duration_ms) {
                Ok(report) => {
                    println!("yestkvm stream display self-test: PASSED");
                    println!("encoder: {}", report.encoder_name);
                    println!("hw_encoder: {}", report.hw_encoder);
                    println!("resolution: {}x{}", report.width, report.height);
                    println!("frames_encoded: {}", report.frames_encoded);
                    println!("frames_decoded: {}", report.frames_decoded);
                    println!("avg_fps: {}", report.avg_fps);
                    println!("duration_ms: {}", report.duration_ms);
                    0
                }
                Err(err) => {
                    eprintln!("yestkvm stream display self-test FAILED: {err}");
                    1
                }
            }
        }
        Some(other) => {
            eprintln!("Unknown 'stream display' subcommand '{other}'.");
            eprintln!("Usage: yestkvm stream display <list|start [monitor_id]|self-test [ms]>");
            2
        }
    }
}

/// Sends a virtual display request to the daemon; `None` when no daemon is running.
fn vdd_daemon_request(request: IpcRequest) -> Option<i32> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build CLI runtime");
    match rt.block_on(query_daemon(request)) {
        Ok(IpcResponse::Ok { message }) => {
            println!("{message}");
            Some(0)
        }
        Ok(IpcResponse::Error(err)) => {
            eprintln!("Error: {err}");
            Some(1)
        }
        Ok(other) => {
            println!("daemon_response: {other:?}");
            Some(0)
        }
        Err(_) => None,
    }
}

/// Installs or removes the driver called `name`, one of [`DRIVER_NAMES`], and tells the running
/// Yest KVM. Shows an administrator prompt and can take a minute.
pub async fn change_driver(name: &str, install: bool) -> Result<String, String> {
    let blocking = async |work: fn() -> Result<String, String>| {
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|e| format!("the installer stopped: {e}"))?
    };
    if name == "monitor" {
        if install {
            return blocking(kvm_stream::install_vdd_driver).await;
        }
        // Brings back the apps that are on it.
        if let Ok(IpcResponse::Error(err)) = query_daemon(IpcRequest::DetachVirtualDisplay).await {
            return Err(err);
        }
        return blocking(kvm_stream::uninstall_vdd_driver).await;
    }
    let driver = Driver::from_name(name).ok_or_else(|| format!("there is no driver '{name}'"))?;
    let hold = async |hold| {
        let _ = query_daemon(IpcRequest::HoldDrivers { hold }).await;
    };
    if !install {
        hold(true).await;
    }
    let result = blocking(match (driver, install) {
        (Driver::Microphone, true) => || Driver::Microphone.install(),
        (Driver::Microphone, false) => || Driver::Microphone.uninstall(),
        (Driver::Gamepad, true) => || Driver::Gamepad.install(),
        (Driver::Gamepad, false) => || Driver::Gamepad.uninstall(),
    })
    .await;
    hold(false).await;
    result
}

pub const DRIVER_NAMES: [&str; 3] = ["microphone", "gamepad", "monitor"];

fn change_driver_blocking(name: &str, install: bool) -> Result<String, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build CLI runtime")
        .block_on(change_driver(name, install))
}

fn handle_drivers_cli(args: Vec<String>) -> i32 {
    // Internal: the half of `install` and `uninstall` that runs as administrator.
    if let Some((first, rest)) = args.split_first()
        && first == "elevated"
    {
        return kvm_drivers::run_elevated_part(rest);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        [] => {
            for driver in Driver::ALL {
                println!(
                    "{:<12} {:?} ({})",
                    driver.name(),
                    driver.state(),
                    driver.product()
                );
            }
            println!("{:<12} {:?}", "monitor", kvm_stream::vdd_state());
            0
        }
        [action @ ("install" | "uninstall"), name] if DRIVER_NAMES.contains(&name) => {
            report(change_driver_blocking(name, action == "install"))
        }
        _ => {
            eprintln!("Usage: yestkvm drivers [<install|uninstall> <microphone|gamepad|monitor>]");
            2
        }
    }
}

fn report(result: Result<String, String>) -> i32 {
    match result {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(err) => {
            eprintln!("Error: {err}");
            1
        }
    }
}

fn handle_stream_vdd_cli(mut args: std::vec::IntoIter<String>) -> i32 {
    match args.next().as_deref() {
        Some("status") | None => {
            let state = kvm_stream::vdd_state();
            println!("vdd_state: {state:?}");
            println!("status: {}", state.summary());
            for d in kvm_stream::probe_display_outputs() {
                println!(
                    "{:<14} {}x{} {}Hz @ {},{} DPI={}% primary={} virtual={} [{}]",
                    d.monitor_id,
                    d.width,
                    d.height,
                    d.refresh_hz,
                    d.x,
                    d.y,
                    d.dpi_scale,
                    d.is_primary,
                    d.is_virtual,
                    d.adapter_name
                );
            }
            0
        }
        Some("install") => report(kvm_stream::install_vdd_driver()),
        Some("uninstall") => report(change_driver_blocking("monitor", false)),
        // Internal: the elevated half of `uninstall`.
        Some("uninstall-driver") => kvm_stream::uninstall_vdd_driver_elevated(),
        // Internal: the elevated half of `install`.
        Some("install-driver") => {
            let inf = args.next().unwrap_or_default();
            report(
                kvm_stream::install_vdd_driver_elevated(std::path::Path::new(&inf))
                    .map(|()| "driver installed".into()),
            )
        }
        Some("extend") => {
            vdd_daemon_request(IpcRequest::ExtendVirtualDisplay).unwrap_or_else(|| {
                // No daemon: only change the Windows layout, without streaming.
                report(
                    kvm_stream::extend_virtual_display(None)
                        .map(|gdi| format!("Extended onto {gdi} (no stream; daemon not running).")),
                )
            })
        }
        Some("detach") => {
            vdd_daemon_request(IpcRequest::DetachVirtualDisplay).unwrap_or_else(|| {
                report(kvm_stream::detach_virtual_display().map(|(moved, stuck)| {
                    format!(
                        "Virtual monitor detached. Windows moved: {moved}, not movable: {stuck}."
                    )
                }))
            })
        }
        Some(other) => {
            eprintln!("Unknown 'stream vdd' subcommand '{other}'.");
            eprintln!("Usage: yestkvm stream vdd <status|install|uninstall|extend|detach>");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_p2p_cli_subcommand() {
        assert!(is_cli_subcommand("p2p"));
        assert!(is_cli_subcommand("stream"));
        assert!(is_cli_subcommand("lock"));
        assert!(is_cli_subcommand("unlock"));
        assert!(is_cli_subcommand("diag"));
        assert!(!is_cli_subcommand("unknown-cmd"));
    }
}
