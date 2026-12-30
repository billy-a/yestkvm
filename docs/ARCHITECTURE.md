# How it works inside

## License and UI

The UI uses [Slint](https://slint.dev/) with its CPU renderer (`renderer-software`), so there is no GPU context and it uses about 30 MB of memory. The Alt+Tab overlay window is created hidden at startup (`WS_EX_NOACTIVATE`) so that it can appear in under 16 ms.

Slint is used under GPL-3.0-or-later, never under its Royalty-Free 2.0 license. That keeps the project OSI-compliant, which SignPath Foundation asks for, and keeps closed-source forks out.

## Network

Mouse movement goes over UDP and everything else over TCP, so a slow clipboard transfer never delays the cursor.

- UDP carries 40-byte datagrams with the summed `(dx, dy)` movement. Each is encrypted with ChaCha20-Poly1305 and numbered, and old or repeated ones are dropped.
- TCP (`TCP_NODELAY`) sends by priority. Focus requests, keys, clicks and edge events go first, then window and monitor lists, then icons, 16 KiB clipboard chunks and 56 KiB pieces of copied files.
- Pairing uses Noise `XX` and shows a 6-digit code to compare on both PCs. The code is a hash of both public keys and a random number from each PC. The caller commits to its number in the first message and reveals it in the last, so nobody in the middle can search for keys that give the same code. Both users have to confirm before the keys are stored ([`pairing.rs`](../crates/kvm-proto/src/pairing.rs)). Later connections use Noise `IK`.

## Several PCs

Each connected PC has its own session on its own thread, with its own `SessionCoordinator`, clipboard engine and edge links. What a process can only have once is shared:

- The input capture. `InputHub` starts it once and gives everything to the session that has the turn. When the PC of one session controls this one and its cursor crosses to another PC, that session hands its input to the hub as if it was made here.
- Streaming, the shared Alt+Tab and Wi-Fi Direct belong to the main session. If its PC is gone for 20 seconds, or the user disconnects it, the next session takes over.

One listener accepts all sessions and video sockets. The first session gets UDP port 24801 and the others get any free port, which the handshake tells the other side.

## Fast mice

Mice that report at 1000 to 8000 Hz would flood the network. The OS hook only adds movement to a lock-free counter and never waits. A separate task sends the total 250 to 1000 times a second, which is 87.5% to 96.9% fewer packets at 8000 Hz. Clicks and keys flush it right away. Fractions of a pixel left over from display scaling are kept for the next move (`DpiDeltaScaler`).

## Windows and macOS

Everything OS-specific sits behind traits: `InputCapture`, `InputEmulation`, `WindowManager`, `ClipboardProvider`, `PeerDiscovery`, `SecretStore` and `TransportSession`. Windows has real implementations. On macOS the input parts are stubs. The shared macOS logic (Accessibility permission first, three `kAXMainAttribute` retries for Electron apps, `Option+Tab`) has unit tests that run on any OS. macOS builds are off in CI and releases for now, see the [release guide](RELEASE_GUIDE.md).

The macOS app is not signed. Its bundle files are [`Info.plist`](../packaging/macos/Info.plist) and [`Entitlements.plist`](../packaging/macos/Entitlements.plist), and it needs `xattr -cr /Applications/yestkvm.app` before the first start. The Windows installer is built from [`yestkvm.wxs`](../packaging/wix/yestkvm.wxs) with WiX v4. `uiAccess="true"` and running as `NT AUTHORITY\SYSTEM` stay disabled until releases are signed.

## Crates

| Crate | Responsibility |
| :--- | :--- |
| [`crates/kvm-core`](../crates/kvm-core) | OS-agnostic state machine, lock-free 8000Hz coalescer, `MonitorTopology`, `EdgeDetector`, `DpiDeltaScaler`, modifier anti-stuck-keys tracker, `nucleo-matcher` MRU Unified Alt+Tab aggregator |
| [`crates/kvm-proto`](../crates/kvm-proto) | 40-byte ChaCha20-Poly1305 UDP fast datagrams + replay guard, Noise `XX`/`IK` `HybridSession`, 6-digit pairing codes, priority-scheduled `TCP_NODELAY` control channel, SHA-256 icon cache |
| [`crates/kvm-discovery`](../crates/kvm-discovery) | `mdns-sd` (`_yestkvm._tcp.local.`), manual IP fallback, Windows Credential Manager (`CredWriteW`) & `INetworkListManager` firewall detection, macOS `/usr/bin/security` Keychain backend |
| [`crates/kvm-input-capture`](../crates/kvm-input-capture) | `InputCapture` trait + Windows `GetMessageW` `WH_KEYBOARD_LL` / Raw Input mouse-only capture + Alt+Tab swallow + `InputHub` that shares one capture between sessions + macOS `CGEventTap` stub + `MockInputCapture` |
| [`crates/kvm-input-emulation`](../crates/kvm-input-emulation) | `InputEmulation` trait + Windows `SendInput` (`dwExtraInfo` echo tag + `release_modifiers`) + macOS `CGEventPost` stub + `MockInputEmulation` |
| [`crates/kvm-window-mgr`](../crates/kvm-window-mgr) | `WindowManager` trait + Windows 4-layer `EnumWindows`/`DWMWA_CLOAKED` filter, `SendMessageTimeoutW` icons, `EnumDisplayMonitors`/`GetDpiForMonitor`, `SetWinEventHook` watcher + macOS Accessibility-first / 3× Electron retry logic |
| [`crates/kvm-ipc`](../crates/kvm-ipc) | Local daemon <-> UI/CLI IPC protocol (`\\.\pipe\yestkvm-daemon` with remote client rejection on Windows; Unix socket on macOS/Linux) |
| [`crates/kvm-daemon`](../crates/kvm-daemon) | Persistent background daemon binary (`yestkvm-daemon`) with `SessionCoordinator`, `UnifiedSwitcherEngine`, `ClipboardSyncEngine` (UTF-8, PNG) and the file copy in `clipboard_files.rs` |
| [`crates/kvm-audio`](../crates/kvm-audio) | Records what this PC plays, without Yest KVM itself (WASAPI process loopback), and plays the other PC's sound through a small buffer. Does the same for the microphone, into VB-CABLE |
| [`crates/kvm-gamepad`](../crates/kvm-gamepad) | Reads XInput gamepads, and shows those of another PC to games through the ViGEmBus driver |
| [`crates/kvm-drivers`](../crates/kvm-drivers) | Installs and removes VB-CABLE and ViGEmBus. Downloads the file of the maker with WinHTTP, checks its SHA-256, and checks it again in the elevated copy of the program, which unpacks it into a folder only administrators can write to |
| [`crates/kvm-update`](../crates/kvm-update) | Looks for a newer release on GitHub, checks the signature of its `SHA256SUMS.txt` (ECDSA P-256) and the hash of the installer, and starts it |
| [`crates/kvm-ui`](../crates/kvm-ui) | Produces the single `yestkvm` executable bundling the Slint CPU Software Renderer (`--settings`, `--tray`, Unified Alt+Tab overlay), embedded background KVM daemon, and CLI (`--daemon`, `status`, etc.) |
| [`crates/kvm-cli`](../crates/kvm-cli) | CLI control & diagnostics (`yestkvm-cli`: `status`, `config`, `monitors`, `clipboard`, `set`, `windows`, `peers`, `connect`, `disconnect`, `add-peer`, `unpair`) |
