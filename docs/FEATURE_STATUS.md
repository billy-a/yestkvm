# Yest KVM: Implementation Integrity & Feature Status Matrix

This matrix reflects the verified state of `yestkvm` as of this revision, following the strict classification rules in [`KVM_BEHAVIOR_RULES.md`](KVM_BEHAVIOR_RULES.md):

- **Implemented:** End-to-end functional and verified by automated tests and/or live hardware checks.
- **Partial:** Core functionality works with explicit scope constraints or platform/OS limits.
- **Experimental:** Functional opt-in capability with active edge cases; disabled or clearly marked in UI.
- **Planned:** Designed or specified, not yet built.
- **Unsupported:** Blocked or prohibited by Windows OS security architecture.

---

## Core KVM & Input Reliability

| Capability | Status | Implementation & Notes |
|---|---|---|
| Local input capture (`WH_KEYBOARD_LL`, `WH_MOUSE_LL`, raw 8000 Hz `WM_INPUT`) | **Implemented** | `crates/kvm-input-capture/src/windows.rs`, MMCSS `Games` thread priority, `YESTKVM_INJECT_TAG` loop prevention. |
| OS input injection (`SendInput` scan codes, mouse deltas, buttons, wheels) | **Implemented** | `crates/kvm-input-emulation/src/windows.rs`, left/right/middle/X1/X2, vertical & horizontal scroll (`MOUSEEVENTF_HWHEEL`). |
| Atomic modifier & mouse button release on switch / disconnect / drop | **Implemented** | `ModifierState` + `MouseButtonState` in `crates/kvm-core/src/modifiers.rs` & `SessionCoordinator`. Prevents stuck keys or held buttons. |
| Click-safe edge switching (suppress while any mouse button is held) | **Implemented** | Checks OS button state (`GetAsyncKeyState` for `L/R/M/X1/X2`) on outbound edge and `inbound_mouse_buttons.any_pressed()` on return edge. |
| Cursor Lock (`Lock cursor to this PC`) | **Implemented** | `SessionCoordinator::set_cursor_locked`, Settings toggle, Tray toggle, and `yestkvm lock` / `unlock` CLI commands. |
| Emergency local reclaim (`Ctrl+Alt+Backspace`, `2x Scroll Lock`) | **Implemented** | Handled lock-free inside `WH_KEYBOARD_LL` (`PanicChordDetector`) plus UI/IPC `PanicReclaim`. |
| Standard OS-native `Alt+Tab` when controlling active PC | **Implemented** | `unified_alt_tab` defaults to `false` so Windows native `Alt+Tab` runs cleanly on whichever PC currently owns input. |
| Mixed-DPI proportional edge mapping & sub-pixel `DpiDeltaScaler` | **Implemented** | `MonitorTopology` + `DpiDeltaScaler` in `crates/kvm-core/src/topology.rs`. Corner deadzone (8 px) + re-arm hysteresis (16 px). |
| Multi-monitor per PC & configurable edge directions (Left/Right/Top/Bottom) | **Partial** | Supports reciprocal monitor-edge linking for 2 connected PCs; persistent `preferred_edge`; >2 simultaneous peers is **Planned**. |
| Automated Windows resolution / DPI change hot-reload mid-session | **Partial** | Manual refresh (`RefreshDisplayOutputs` / `ResyncMonitors`) works; automatic `WM_DISPLAYCHANGE` push listener is **Planned**. |
| `Ctrl+Alt+Del` (Secure Attention Sequence) remote injection | **Unsupported** | Blocked by Windows kernel security boundary (`SendInput` cannot invoke SAS). Documented honestly. |
| Controlling elevated (Admin) windows from an unelevated daemon | **Unsupported** | Blocked by Windows UIPI; surfaces `ElevatedDenied`. Run `yestkvm` as Administrator on target PC when Admin control is required. |
| Cross-layout IME / dead-key translation parity across mixed OS locales | **Partial** | Raw scan codes and VKs pass cleanly when active PC handles IME; cross-OS macOS/Linux backend parity is **Planned**. |

---

## Networking, Security & Discovery

| Capability | Status | Implementation & Notes |
|---|---|---|
| Automatic LAN discovery (mDNS `_yestkvm._tcp.local.`) | **Implemented** | `crates/kvm-discovery` + manual LAN IP connect/fallback (`add-peer`, `connect`). |
| Explicit TOFU 6-digit pairing & Noise XX/IK authenticated sessions | **Implemented** | `crates/kvm-proto`, OS `SecretStore` keystore (`unpair` revokes pinned peers cleanly). |
| Encrypted TCP control + AEAD UDP fast input path + replay guard | **Implemented** | `ChaCha20-Poly1305`, `ReplayGuard`, strict input prioritization ahead of bulk transfers. |
| Live telemetry (RTT, jitter, TX/RX/drops, clipboard & stream stats) | **Implemented** | Real measured counters surfaced in Diagnostics UI and `yestkvm diag`. |
| Sleep/wake automatic transparent reconnect | **Partial** | Disconnect/timeout restores local input safely without blocking local OS; auto-reconnect daemon loop is **Partial**. |
| Direct Wi-Fi P2P (`net-merge` link) | **Experimental** | Supported on capable Windows Wi-Fi Direct adapters (`crates/kvm-daemon/src/p2p.rs`); falls back to LAN cleanly. |

---

## Workspace Features, Streaming & Peripherals

| Capability | Status | Implementation Integrity Notes |
|---|---|---|
| Bidirectional shared clipboard (UTF-8 text + PNG image, loop-safe) | **Implemented** | `crates/kvm-daemon/src/clipboard.rs` (16 KiB chunking, SHA-256 loop guard, toggleable); file clipboard & direction filters are **Planned**. |
| Unified cross-PC `Alt+Tab` overlay switcher | **Experimental** | Off by default (`unified_alt_tab: false`). Can be enabled explicitly in Settings or Tray to search windows across both PCs. |
| Per-window H.264 video streaming & drag-window-to-edge stream | **Experimental** | Off by default (`window_streaming_enabled: false`). Opens a streamed remote DXGI viewer (`Yest KVM Streamed Window`), not a native local window. |
| Remote display streaming (`Extend` / `Mirror` + optional IddCx VDD) | **Experimental** | Renders remote display in a taskbar-safe maximized DXGI viewer (`Yest KVM Remote Display Viewer`), not a native OS multi-monitor desktop. |
| File drag-and-drop transfer with progress & resume | **Planned** | Not yet implemented; never fakes file drops as window moves. |
| Audio, Microphone, USB, Gamepad, Printer redirection | **Planned** | Decoupled from core KVM; zero dependency on peripherals for mouse/keyboard operation. |
| macOS / Linux host & capture parity | **Planned** | Core protocol and logic compile cross-platform; Win32 backends are implemented and tested on Windows. |

---

## Verification & Test Coverage

### Automated Test Suites (`cargo test --workspace`)

- `kvm-core`: 8000 Hz coalescer summation, packet reduction math, `ModifierState` + `MouseButtonState` drain behavior, `EdgeDetector` deadzones/hysteresis, `DpiDeltaScaler` sub-pixel remainders, proportional multi-DPI `MonitorTopology`, MRU window aggregator.
- `kvm-proto`: Authenticated fast datagrams, spoofed UDP rejection, `ReplayGuard`, focus priority preemption, single/multi-chunk AEAD cipher roundtrips.
- `kvm-discovery`: Symmetric TOFU code derivation, keystore persistence, pinned peer management.
- `kvm-input-capture` & `kvm-input-emulation`: Lock-free panic chord detection (`ScrollLock x2`, `Ctrl+Alt+Backspace`), raw mouse decoding, synthetic `SendInput` `YESTKVM_INJECT_TAG` builders.
- `kvm-stream`: Annex-B H.264 parsing, encoder/decoder loopback (`MfH264Encoder`/`MfH264Decoder`), video cipher, `LatestFrameSlot`, local OS shortcut bypass logic in `win_viewer`.
- `kvm-daemon` integration tests (`phase1a_loopback`, `phase1b_unified_alttab`, `phase1c_polish_and_edge`, `phase3_window_stream`):
  - Encrypted TOFU & pinned Noise IK pairing and spoof rejection.
  - Modifier + held mouse button release on forced disconnect and edge transitions.
  - Click-safe outbound and return edge blocking while mouse buttons are held.
  - `cursor_locked` edge blocking and safe remote leave.
  - Unified switcher focus, UIPI `ElevatedDenied` handling, clipboard loop prevention, drag-to-edge dwell & clamp, extended-display pause & local focus fullscreen exit.
- `kvm-ui` & `kvm-cli`: PowerShell VDD installer safety checks, input parsing, tray icon generation, CLI subcommands (`lock`, `unlock`, `stream`, `p2p`).

### Manual Dual-PC Verification Checklist (Rule K)

Before releasing builds, verify on two real Windows PCs (`PC1` + `PC2`):

1. **Disconnect / Kill Safety:** Force-close `yestkvm` on `PC2` while `PC1` holds `Shift` + Left Mouse Button -> verify `PC1` immediately regains local mouse/keyboard with no stuck keys/buttons.
2. **Click-Safe Drag Near Edge:** Drag a scrollbar or highlight text up against the linked monitor edge -> verify control does NOT accidentally jump to `PC2` while mouse button is down.
3. **Cursor Lock & Reclaim:** Toggle `Lock cursor to this PC` (Tray / Settings / `yestkvm lock`) and press `Ctrl+Alt+Backspace` while controlling `PC2` -> verify immediate local ownership recovery.
4. **Native Alt+Tab Default:** Verify clean default install keeps `Unified Alt+Tab` OFF and `Alt+Tab` switches native windows on whichever PC owns input.
5. **VDD & Viewer Safety (Experimental):** Test `Install VDD` in Settings on a clean user-scoped Windows session (confirm no WinGet `0x8A15007D` admin context error) and verify Display Viewer opens maximized above the taskbar and passes `Win` / `Alt+Tab` / `Alt+F4` locally when Game Lock is off.
