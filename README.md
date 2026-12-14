# yestkvm

**100% Free, Open-Source, Local-First Software KVM in Rust with Cross-PC Unified Alt+Tab (`<16 ms`).**

`yestkvm` lets you control multiple PCs from one keyboard and mouse over your local network while unifying active windows from every paired machine into a single instant `Alt+Tab` overlay—alongside bidirectional text/PNG clipboard sync, multi-DPI proportional screen-edge switching, and encrypted zero-trust LAN transport.

> **Status**: Windows MVP (**Phase 1A–1C**) and **Phase 2 macOS readiness** complete. Hybrid Raw UDP (`ChaCha20-Poly1305` + `ReplayGuard`) + `TCP_NODELAY` (`Noise XX/IK`) transport, mDNS + Windows Credential Manager / macOS Keychain storage, 8000Hz lock-free mouse coalescing, Windows 4-layer `EnumWindows` + `SetWinEventHook` + pre-warmed Slint CPU Software Renderer `<16 ms` overlay, Settings & System Tray UI, cross-PC clipboard sync (UTF-8 text & PNG), multi-DPI edge switching, CLI controls, and `$0` GitHub Actions release packaging are implemented and verified.

---

## Key Architectural Choices

- **License & UI (`GPL-3.0-or-later` + Slint CPU Software Renderer)**:
  - Uses [Slint](https://slint.dev/) with `renderer-software` (`~30 MB` resident RAM, zero GPU context, pre-warmed hidden `WS_EX_NOACTIVATE` overlay window for `<16 ms` popup + Slint Settings window + System Tray) strictly under **GPL-3.0-or-later** (never Slint Royalty-Free 2.0).
  - Protects cross-PC Unified Alt+Tab from closed-source forks while remaining 100% OSI-compliant for SignPath Foundation free EV signing.
- **Transport (`Hybrid Raw UDP + TCP TCP_NODELAY + Noise Protocol`)**:
  - **UDP datagrams (40 B)** carry lock-free coalesced `(dx, dy)` mouse deltas with authenticated `ChaCha20-Poly1305` encryption and monotonic sequence replay guards (zero Head-of-Line blocking).
  - **TCP (`TCP_NODELAY`)** handles priority-scheduled control traffic (`Critical`: `FocusWindowReq`, keys, clicks, edge events > `Normal`: window/monitor snapshots > `Bulk`: SHA-256 icon & 16 KiB clipboard chunks).
  - **Noise Protocol (`Noise_XX` pairing / `Noise_IK` reconnect)** encrypts all LAN traffic after explicit 6-digit TOFU verification.
- **High-Polling-Rate Support (`1000Hz–8000Hz`)**:
  - Lock-free atomic delta accumulator drains without blocking inside OS hooks, compressing 8000Hz streams to adaptive 250Hz–1000Hz network packets (`87.5%–96.9%` packet reduction) with instant flush on clicks/keys and sub-pixel DPI remainder preservation (`DpiDeltaScaler`).
- **Windows MVP + macOS Phase 2 Isolation**:
  - All OS-specific APIs live behind pure Rust traits (`InputCapture`, `InputEmulation`, `WindowManager`, `ClipboardProvider`, `PeerDiscovery`, `SecretStore`, `TransportSession`), with shared macOS Accessibility-first / 3× Electron `kAXMainAttribute` retry / `Option+Tab` logic continuously tested on CI.

---

## Workspace Crates

| Crate | Responsibility |
| :--- | :--- |
| [`crates/kvm-core`](./crates/kvm-core) | OS-agnostic state machine, lock-free 8000Hz coalescer, `MonitorTopology`, `EdgeDetector`, `DpiDeltaScaler`, modifier anti-stuck-keys tracker, `nucleo-matcher` MRU Unified Alt+Tab aggregator |
| [`crates/kvm-proto`](./crates/kvm-proto) | 40-byte ChaCha20-Poly1305 UDP fast datagrams + replay guard, Noise `XX`/`IK` `HybridSession`, priority-scheduled `TCP_NODELAY` control channel, SHA-256 icon cache |
| [`crates/kvm-discovery`](./crates/kvm-discovery) | `mdns-sd` (`_yestkvm._tcp.local.`), manual IP fallback, 6-digit TOFU codes, Windows Credential Manager (`CredWriteW`) & `INetworkListManager` firewall detection, macOS `/usr/bin/security` Keychain backend |
| [`crates/kvm-input-capture`](./crates/kvm-input-capture) | `InputCapture` trait + Windows `GetMessageW` `WH_KEYBOARD_LL` / Raw Input mouse-only capture + Alt+Tab swallow + macOS `CGEventTap` stub + `MockInputCapture` |
| [`crates/kvm-input-emulation`](./crates/kvm-input-emulation) | `InputEmulation` trait + Windows `SendInput` (`dwExtraInfo` echo tag + `release_modifiers`) + macOS `CGEventPost` stub + `MockInputEmulation` |
| [`crates/kvm-window-mgr`](./crates/kvm-window-mgr) | `WindowManager` trait + Windows 4-layer `EnumWindows`/`DWMWA_CLOAKED` filter, `SendMessageTimeoutW` icons, `EnumDisplayMonitors`/`GetDpiForMonitor`, `SetWinEventHook` watcher + macOS Accessibility-first / 3× Electron retry logic |
| [`crates/kvm-ipc`](./crates/kvm-ipc) | Local daemon <-> UI/CLI IPC protocol (`\\.\pipe\yestkvm-daemon` with remote client rejection on Windows; Unix socket on macOS/Linux) |
| [`crates/kvm-daemon`](./crates/kvm-daemon) | Persistent background daemon binary (`yestkvm-daemon`) with `SessionCoordinator`, `UnifiedSwitcherEngine`, and UTF-8/PNG `ClipboardSyncEngine` |
| [`crates/kvm-ui`](./crates/kvm-ui) | Produces the single standalone `yestkvm` executable bundling the Slint CPU Software Renderer (`--settings`, `--tray`, Unified Alt+Tab overlay), embedded background KVM daemon, and CLI (`--daemon`, `status`, etc.) |
| [`crates/kvm-cli`](./crates/kvm-cli) | CLI control & diagnostics (`yestkvm-cli`: `status`, `config`, `monitors`, `clipboard`, `windows`, `peers`, `connect`, `disconnect`, `add-peer`, `unpair`) |

---

## Quick Setup (Zero Terminal Needed)

1. Copy **`yestkvm.exe`** into a folder on both Windows PCs (single standalone binary — no external `.dll` or companion `.exe` needed).
2. **Double-click `yestkvm.exe` on both PCs** — it runs the background KVM engine in-process, detects your LAN IP & Windows Firewall profile, and opens the **Setup & Control Center** alongside a taskbar tray icon.
3. On one PC, click **Connect** next to the nearby auto-discovered PC (or enter its IP), verify the **6-digit TOFU code** matches, and click **Approve & Pair** on the receiving PC.
4. Choose which screen edge (`Left` / `Right` / `Top` / `Bottom`) sits next to the other PC, or press **`Alt+Tab`** anytime to switch windows across both PCs (`Ctrl+Alt+Backspace` or `2x Scroll Lock` reclaims local control).

### Headless / CLI Usage (Optional)

```powershell
# Self-check OS hooks, firewall profile, DPI topology & clipboard engine safely
yestkvm --check

# Launch system tray + Setup & Control Center (pass --tray to start minimized)
yestkvm
yestkvm --tray

# Or run headless daemon mode directly from terminal
yestkvm --daemon --listen 24800 --udp-port 24801 --pair
yestkvm --daemon --connect 192.168.1.50:24800 --pair

# CLI queries & runtime controls
yestkvm status
yestkvm config
yestkvm monitors
yestkvm connect 192.168.1.50
yestkvm disconnect
yestkvm clipboard on
yestkvm windows code
yestkvm peers
yestkvm unpair <peer-hex-prefix>
```

---

## Building & Testing

### Production Target (`x86_64-pc-windows-msvc` & `macos-latest`)
Requires Visual Studio Build Tools on Windows (**Desktop development with C++** + Windows 10/11 SDK):
```powershell
cargo test --workspace
cargo build --release --workspace
```

### Zero-MSVC Local Dev Target (`x86_64-pc-windows-gnu`)
Works directly in user-space without Visual Studio C++ Build Tools or Administrator privileges. Because modern `windows` / `winit` crates use `raw-dylib` linking (`dlltool.exe` + `as.exe`), install portable MinGW-w64 (MSVCRT ABI) alongside `rustup`:
```powershell
winget install --id BrechtSanders.WinLibs.POSIX.MSVCRT --exact
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --workspace
```

---

## Releases, Packaging & Security (`$0` Pre-SignPath)

Pre-SignPath releases of `yestkvm` are built cleanly on GitHub Actions from public source ([`.github/workflows/release.yml`](./.github/workflows/release.yml)) with per-user installers & package manifests:
- **Windows**: Portable `.zip`, per-user WiX v4 `.msi` ([`packaging/wix/yestkvm.wxs`](./packaging/wix/yestkvm.wxs)), [Scoop](./packaging/scoop/yestkvm.json), and [WinGet](./packaging/winget/yestkvm.yaml).
- **macOS (Phase 2 Preview)**: `.app` bundle ([`Info.plist`](./packaging/macos/Info.plist), [`Entitlements.plist`](./packaging/macos/Entitlements.plist)) and [Homebrew Cask](./packaging/homebrew/yestkvm.rb) (`xattr -cr /Applications/yestkvm.app`).
- **Signing Roadmap**: In-app auto-updating and Windows `uiAccess="true"` / `NT AUTHORITY\SYSTEM` service elevation remain **intentionally disabled** until EV code signing via **SignPath Foundation** is enabled (see [`CODE_SIGNING_POLICY.md`](./CODE_SIGNING_POLICY.md), [`docs/SIGNPATH_CHECKLIST.md`](./docs/SIGNPATH_CHECKLIST.md), [`docs/RELEASE_GUIDE.md`](./docs/RELEASE_GUIDE.md), and [`PRIVACY.md`](./PRIVACY.md)).

---

## License

Licensed under **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)** — see [`LICENSE`](./LICENSE).
