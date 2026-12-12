# yestkvm

**100% Free, Open-Source, Local-First Software KVM in Rust with Cross-PC Unified Alt+Tab (`<16 ms`).**

`yestkvm` lets you control multiple PCs from one keyboard and mouse over your local network while unifying active windows from every paired machine into a single instant `Alt+Tab` overlay—without dragging your cursor across screen edges or installing cloud relays.

> **Status**: Phase 0 workspace scaffolded. Core OS-agnostic traits, lock-free 8000Hz mouse coalescer, protocol framing/icon-cache types, discovery/TOFU primitives, Slint overlay shell, and CI checks are in place. Active implementation progresses next through Phase 1A (Windows networking, pairing & 8000Hz input) and Phase 1B (Unified Alt+Tab & `<16 ms` overlay).

---

## Key Architectural Choices

- **License & UI (`GPL-3.0-or-later` + Slint CPU Software Renderer)**:
  - Uses [Slint](https://slint.dev/) with `renderer-software` (`~30 MB` resident RAM, zero GPU context, pre-warmed hidden window for `<16 ms` popup) under pure **GPL-3.0-or-later** (never Slint Royalty-Free 2.0).
  - Protects cross-PC Unified Alt+Tab from closed-source forks while remaining 100% OSI-compliant for SignPath Foundation free EV signing.
- **Transport (`Hybrid Raw UDP + TCP TCP_NODELAY + Noise Protocol`)**:
  - **UDP datagrams** carry lock-free coalesced `(dx, dy)` mouse deltas with monotonic sequence numbers (stale/out-of-order packets dropped immediately—zero Head-of-Line blocking).
  - **TCP (`TCP_NODELAY`)** handles reliable priority-scheduled control traffic (`FocusWindowReq`, key events, mouse clicks, window list deltas, SHA-256 deduplicated icon chunks, clipboard).
  - **Noise Protocol (`X25519 + ChaCha20-Poly1305`)** encrypts all LAN traffic after explicit 6-digit TOFU pairing.
- **High-Polling-Rate Support (`1000Hz–8000Hz`)**:
  - Lock-free atomic delta accumulator drains without blocking inside OS hooks, compressing 8000Hz streams to adaptive 250Hz–1000Hz network packets (`87.5%–96.9%` packet reduction) with instant flush on clicks/keys.
- **Windows MVP -> macOS Phase 2 Isolation**:
  - All OS-specific APIs live behind pure Rust traits (`InputCapture`, `InputEmulation`, `WindowManager`, `PeerDiscovery`, `TransportSession`).

---

## Workspace Crates

| Crate | Responsibility |
| :--- | :--- |
| [`crates/kvm-core`](./crates/kvm-core) | OS-agnostic state machine, lock-free 8000Hz coalescer, DPI-aware monitor topology, modifier anti-stuck-keys tracker, MRU Unified Alt+Tab aggregator |
| [`crates/kvm-proto`](./crates/kvm-proto) | Compact binary framing, `TransportSession` trait, Noise constants, replay guard, priority control messages, SHA-256 icon cache |
| [`crates/kvm-discovery`](./crates/kvm-discovery) | `PeerDiscovery` trait (`mdns-sd` + manual IP fallback), deterministic 6-digit TOFU verification codes, OS `SecretStore` trait |
| [`crates/kvm-input-capture`](./crates/kvm-input-capture) | `InputCapture` trait + Windows `WH_KEYBOARD_LL` / Raw Input mouse-only stub + macOS `CGEventTap` stub + `MockInputCapture` |
| [`crates/kvm-input-emulation`](./crates/kvm-input-emulation) | `InputEmulation` trait + Windows `SendInput` stub + macOS `CGEventPost` stub + `MockInputEmulation` |
| [`crates/kvm-window-mgr`](./crates/kvm-window-mgr) | `WindowManager` trait + Windows 4-layer `EnumWindows` / `DWMWA_CLOAKED` / `SetForegroundWindow` stub + macOS `AXUIElement` stub + `MockWindowManager` |
| [`crates/kvm-ipc`](./crates/kvm-ipc) | Local daemon <-> UI/CLI IPC protocol (`\\.\pipe\yestkvm-daemon` on Windows) |
| [`crates/kvm-daemon`](./crates/kvm-daemon) | Persistent background daemon binary (`yestkvm-daemon`) |
| [`crates/kvm-ui`](./crates/kvm-ui) | Pre-warmed Slint CPU Software Renderer overlay & settings UI binary (`yestkvm-ui`) |
| [`crates/kvm-cli`](./crates/kvm-cli) | Lightweight CLI control & diagnostics binary (`yestkvm-cli`) |

---

## Building & Testing

### Production Target (`x86_64-pc-windows-msvc`)
Requires Visual Studio Build Tools (**Desktop development with C++** + Windows 10/11 SDK):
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
```

---

## Windows SmartScreen & Security Notice ($0 Pre-Releases)

Pre-SignPath releases of `yestkvm` are **not yet Authenticode-signed**. Because a Software KVM installs a low-level keyboard hook and opens local network sockets, Windows Defender SmartScreen may display *"Windows protected your PC / Unknown publisher"*.

Until EV code signing via **SignPath Foundation** is enabled in Phase 1.5:
- All official binaries are built reproducibly on GitHub Actions directly from public source.
- Verify downloaded archives against the release `SHA256SUMS.txt` and inspect the linked CI build log.
- In-app auto-updating and Windows `uiAccess="true"` / `NT AUTHORITY\SYSTEM` UAC service elevation are **intentionally deferred** until EV code signing is active (see [`CODE_SIGNING_POLICY.md`](./CODE_SIGNING_POLICY.md) and [`PRIVACY.md`](./PRIVACY.md)).

---

## License

Licensed under **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)** — see [`LICENSE`](./LICENSE).
