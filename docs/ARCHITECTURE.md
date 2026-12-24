# How it works inside

## License and UI

The UI uses [Slint](https://slint.dev/) with its CPU renderer (`renderer-software`), so there is no GPU context and it uses about 30 MB of memory. The Alt+Tab overlay window is created hidden at startup (`WS_EX_NOACTIVATE`) so that it can appear in under 16 ms.

Slint is used under GPL-3.0-or-later, never under its Royalty-Free 2.0 license. That keeps the project OSI-compliant, which SignPath Foundation asks for, and keeps closed-source forks out.

## Network

Mouse movement goes over UDP and everything else over TCP, so a slow clipboard transfer never delays the cursor.

- UDP carries 40-byte datagrams with the summed `(dx, dy)` movement. Each is encrypted with ChaCha20-Poly1305 and numbered, and old or repeated ones are dropped.
- TCP (`TCP_NODELAY`) sends by priority. Focus requests, keys, clicks and edge events go first, then window and monitor lists, then icons, 16 KiB clipboard chunks and 56 KiB pieces of copied files.
- Pairing uses Noise `XX` and shows a 6-digit code to compare on both PCs. Later connections use Noise `IK`.

## Fast mice

Mice that report at 1000 to 8000 Hz would flood the network. The OS hook only adds movement to a lock-free counter and never waits. A separate task sends the total 250 to 1000 times a second, which is 87.5% to 96.9% fewer packets at 8000 Hz. Clicks and keys flush it right away. Fractions of a pixel left over from display scaling are kept for the next move (`DpiDeltaScaler`).

## Windows and macOS

Everything OS-specific sits behind traits: `InputCapture`, `InputEmulation`, `WindowManager`, `ClipboardProvider`, `PeerDiscovery`, `SecretStore` and `TransportSession`. Windows has real implementations. On macOS the input parts are stubs. The shared macOS logic (Accessibility permission first, three `kAXMainAttribute` retries for Electron apps, `Option+Tab`) has unit tests that run on any OS. macOS builds are off in CI and releases for now, see the [release guide](RELEASE_GUIDE.md).

The macOS app is not signed. Its bundle files are [`Info.plist`](../packaging/macos/Info.plist) and [`Entitlements.plist`](../packaging/macos/Entitlements.plist), and it needs `xattr -cr /Applications/yestkvm.app` before the first start. The Windows installer is built from [`yestkvm.wxs`](../packaging/wix/yestkvm.wxs) with WiX v4. `uiAccess="true"` and running as `NT AUTHORITY\SYSTEM` stay disabled until releases are signed.

## Crates

| Crate | Responsibility |
| :--- | :--- |
| [`crates/kvm-core`](../crates/kvm-core) | OS-agnostic state machine, lock-free 8000Hz coalescer, `MonitorTopology`, `EdgeDetector`, `DpiDeltaScaler`, modifier anti-stuck-keys tracker, `nucleo-matcher` MRU Unified Alt+Tab aggregator |
| [`crates/kvm-proto`](../crates/kvm-proto) | 40-byte ChaCha20-Poly1305 UDP fast datagrams + replay guard, Noise `XX`/`IK` `HybridSession`, priority-scheduled `TCP_NODELAY` control channel, SHA-256 icon cache |
| [`crates/kvm-discovery`](../crates/kvm-discovery) | `mdns-sd` (`_yestkvm._tcp.local.`), manual IP fallback, 6-digit TOFU codes, Windows Credential Manager (`CredWriteW`) & `INetworkListManager` firewall detection, macOS `/usr/bin/security` Keychain backend |
| [`crates/kvm-input-capture`](../crates/kvm-input-capture) | `InputCapture` trait + Windows `GetMessageW` `WH_KEYBOARD_LL` / Raw Input mouse-only capture + Alt+Tab swallow + macOS `CGEventTap` stub + `MockInputCapture` |
| [`crates/kvm-input-emulation`](../crates/kvm-input-emulation) | `InputEmulation` trait + Windows `SendInput` (`dwExtraInfo` echo tag + `release_modifiers`) + macOS `CGEventPost` stub + `MockInputEmulation` |
| [`crates/kvm-window-mgr`](../crates/kvm-window-mgr) | `WindowManager` trait + Windows 4-layer `EnumWindows`/`DWMWA_CLOAKED` filter, `SendMessageTimeoutW` icons, `EnumDisplayMonitors`/`GetDpiForMonitor`, `SetWinEventHook` watcher + macOS Accessibility-first / 3× Electron retry logic |
| [`crates/kvm-ipc`](../crates/kvm-ipc) | Local daemon <-> UI/CLI IPC protocol (`\\.\pipe\yestkvm-daemon` with remote client rejection on Windows; Unix socket on macOS/Linux) |
| [`crates/kvm-daemon`](../crates/kvm-daemon) | Persistent background daemon binary (`yestkvm-daemon`) with `SessionCoordinator`, `UnifiedSwitcherEngine`, `ClipboardSyncEngine` (UTF-8, PNG) the file copy in `clipboard_files.rs` and file dragging in `file_drag.rs` |
| [`crates/kvm-audio`](../crates/kvm-audio) | Records what this PC plays, without Yest KVM itself (WASAPI process loopback), and plays the other PC's sound through a small buffer |
| [`crates/kvm-ui`](../crates/kvm-ui) | Produces the single `yestkvm` executable bundling the Slint CPU Software Renderer (`--settings`, `--tray`, Unified Alt+Tab overlay), embedded background KVM daemon, and CLI (`--daemon`, `status`, etc.) |
| [`crates/kvm-cli`](../crates/kvm-cli) | CLI control & diagnostics (`yestkvm-cli`: `status`, `config`, `monitors`, `clipboard`, `set`, `windows`, `peers`, `connect`, `disconnect`, `add-peer`, `unpair`) |
