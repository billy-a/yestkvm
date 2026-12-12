# yestkvm Engineering Roadmap & Technical Guardrails

This roadmap locks the architectural decisions and staged execution plan for **yestkvm**.

## Locked Architectural Decisions

1. **License & UI Stack (Path A)**:
   - **License**: `GPL-3.0-or-later` across the workspace (pure OSI copyleft; no commercial dual-licensing).
   - **UI Framework**: **Slint** with `renderer-software` (CPU Software Renderer, zero GPU context, `~30 MB` resident RAM, pre-warmed hidden window for `<16 ms` overlay popup, unified codebase across Windows MVP and macOS Phase 2). Used strictly under Slint's GPL-3.0 license.
2. **Network Transport (Option 1)**:
   - **Hybrid Raw UDP + TCP (`TCP_NODELAY`) + Noise Protocol (`X25519 + ChaCha20-Poly1305`)** abstracted behind `trait TransportSession` in `kvm-proto`.
   - UDP carries high-frequency mouse deltas with monotonic sequence guards (stale packets discarded immediately).
   - TCP (`TCP_NODELAY`) carries reliable, priority-queued control messages (`FocusWindowReq`, keyboard/click events, window list deltas, chunked icon/clipboard transfers).
   - Single Noise handshake over TCP derives the UDP AEAD session keys without manual X.509 certificates.

---

## Phased Execution Plan

### Phase 0 — Workspace Bootstrap & Traits *(Current)*
- Initialize Git repository, `GPL-3.0-or-later` `LICENSE`, `PRIVACY.md`, `CODE_SIGNING_POLICY.md`, and `README.md`.
- Scaffold 10-crate Cargo workspace with OS-agnostic trait contracts, unit tests, Slint software-renderer overlay shell, release optimizations (`lto = "fat"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`), and GitHub Actions CI (`windows-latest` MSVC + `macos-latest` ARM64).
- **Exit Gate**: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and binary `--version` smoke checks pass.

### Phase 1A — Local Discovery, TOFU Pairing & 8000Hz Input (Weeks 1–3)
- **`kvm-discovery`**: `mdns-sd` (`_yestkvm._tcp.local.` over IPv4 `224.0.0.251` and IPv6 `ff02::fb` via `flume`), manual IP/hostname fallback for VLANs, 6-digit TOFU verification, OS credential storage (`keyring`), and Windows `Public` vs `Private` firewall profile detection.
- **`kvm-proto`**: Noise `XX`/`IK` session establishment (`snow`), UDP AEAD datagram channel + TCP `TCP_NODELAY` priority dispatcher, and heartbeat watchdog.
- **`kvm-input-capture` & `kvm-input-emulation` (Windows)**: Dedicated `GetMessageW` thread hosting `WH_KEYBOARD_LL`, mouse-only Raw Input capture, `LockFreeDeltaCoalescer` adaptive drain (Ethernet 500–1000Hz / Wi-Fi 250–500Hz), `SendInput` with anti-echo `dwExtraInfo`, automatic modifier release on switch/disconnect, and local panic reclaim chord.
- **Exit Gate**: Two-node localhost CI loopback tests verify encryption, 8000Hz coalescing reduction (`87.5%–96.9%`), and disconnect recovery; smooth mouse/keyboard control across 2 LAN PCs or bridged VM without CPU spikes.

### Phase 1B — Unified Alt+Tab Engine & `<16 ms` Overlay (Weeks 4–7)
- **`kvm-window-mgr` (Windows)**:
  - Event-driven `SetWinEventHook` + 4-layer `EnumWindows` filtering (`IsWindowVisible`, root-owner/last-active-popup chain, `!WS_EX_TOOLWINDOW`, `DwmGetWindowAttribute(DWMWA_CLOAKED) == 0`).
  - Freeze-proof icon extraction (`SendMessageTimeoutW` 50ms -> `GetClassLongPtrW` -> `SHGetFileInfoW`) converted to 32×32/48×48 RGBA/PNG and deduplicated via `SHA-256` icon cache.
  - Reliable focus escalation (`IsIconic` + `ShowWindow(SW_RESTORE)` -> `AttachThreadInput` -> `BringWindowToTop` -> `SetForegroundWindow` -> detach) and UIPI elevation detection (`FocusResult::ElevatedDenied`).
- **MRU & Fuzzy Matching**: Cross-PC MRU ordering + `nucleo-matcher` instant fuzzy search.
- **`Alt+Tab` Swallow & Pre-Warmed Overlay**: `WH_KEYBOARD_LL` swallows `WM_SYSKEYDOWN + VK_TAB` (`LRESULT(1)`), streams navigation to the pre-warmed `WS_EX_NOACTIVATE` Slint overlay on the active cursor monitor, and executes focus handoff + optional cursor warp on release.
- **Exit Gate**: `<16 ms` popup latency verified with `QueryPerformanceCounter`, UWP/Virtual Desktop windows filtered cleanly, remote focus switches without taskbar flashing, UIPI badges displayed on Admin windows.

### Phase 1C — Daily Polish, CI/CD Releases & $0 Public Launch (Weeks 8–10)
- Text & image clipboard synchronization (`AddClipboardFormatListener`, low-priority chunking so input/focus is never blocked).
- DPI-proportional screen-edge switching (100% vs 150%/200%, L-shaped & interleaved layouts) + physical-mouse-absent cursor guidance / software cursor fallback.
- System Tray + Slint settings view for peer pairing, monitor layout, network status, and shortcuts.
- Automated GitHub Actions releases: portable `.zip`, clean-uninstall `.msi` (WiX), `SHA256SUMS.txt`, and **WinGet / Scoop** manifests.
- Intentionally keep auto-updater and `uiAccess="true"` / `NT AUTHORITY\SYSTEM` service disabled until EV code signing is active.

### Phase 1.5 & Phase 2 — SignPath EV Signing, UAC Service & macOS Expansion (Month 4+)
- **SignPath Foundation**: Apply after public launch traction; integrate `signpath/github-action-submit-signing-request` with manual maintainer approval.
- **Post-Signing Features**: Verified auto-updater, `uiAccess="true"` (Program Files install), and optional `NT AUTHORITY\SYSTEM` service for UAC/lock screen control (quoted paths, single-owner config).
- **macOS Backend (Sequoia 15 – Tahoe 26)**: `CGEventTap` (`Option+Tab` default, optional `Cmd+Tab`), `CGEventPost`, and `AXUIElement` (icon + title + PC name without mandatory Screen Recording; 3× `kAXMainAttribute` retry for Electron/Qt; optional SkyLight cross-Space focus). Homebrew Cask distribution with `xattr -cr` / Open Anyway documentation until community sponsorship funds Apple Notarization ($99/yr).

---

## Non-Negotiable OS & Architecture Guardrails

1. **Zero blocking in `WH_KEYBOARD_LL`**: Never perform network I/O, mutex locking, heavy allocations, or synchronous logging inside `hook_proc` — exceeding `LowLevelHooksTimeout` causes Windows to silently drop the hook. Always run `GetMessageW` (never tight `PeekMessageW`).
2. **Mouse-Only Raw Input**: Register Raw Input strictly for mouse devices, never keyboard, to avoid the Win32 conflict where `WH_KEYBOARD_LL` stops firing when a window in the same process holds focus. Overlay window must also set `WS_EX_NOACTIVATE`.
3. **Never Call Synchronous `SendMessageW(WM_GETICON)`**: Always use `SendMessageTimeoutW` with a tight timeout (e.g., 50ms) so one hung application cannot freeze the daemon.
4. **No Plaintext Secrets**: Never store static identity private keys or paired peer secrets in plaintext JSON.
5. **Control Plane Anti-HoL**: Large icon bitmaps and clipboard payloads must be chunked at lower priority than `FocusWindowReq` and `KeyEvent`.
