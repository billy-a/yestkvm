# Yest KVM: Implementation Integrity & Feature Status Matrix

This matrix reflects the verified state of `yestkvm` as of this revision, following the strict classification rules in [`KVM_BEHAVIOR_RULES.md`](KVM_BEHAVIOR_RULES.md):

- **Implemented:** End-to-end functional and verified by automated tests and/or live hardware checks.
- **Partial:** Core functionality works with explicit scope constraints or platform/OS limits.
- **Experimental:** Functional opt-in capability with active edge cases. This page says which; the app itself has no label for it.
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
| Shortcuts to switch PC and to lock the cursor | **Experimental** | Off until set in Settings or with `yestkvm set`. Matched in the keyboard hook without locks. With several PCs it goes to the next one each time, and then back. Tested with mock input between in-process peers; not yet pressed on real PCs. |
| Emergency local reclaim (`Ctrl+Alt+Backspace`, `2x Scroll Lock`) | **Implemented** | Handled lock-free inside `WH_KEYBOARD_LL` (`PanicChordDetector`) plus UI/IPC `PanicReclaim`. |
| Standard OS-native `Alt+Tab` when controlling active PC | **Implemented** | `unified_alt_tab` defaults to `false` so Windows native `Alt+Tab` runs cleanly on whichever PC currently owns input. |
| Mixed-DPI proportional edge mapping & sub-pixel `DpiDeltaScaler` | **Implemented** | `MonitorTopology` + `DpiDeltaScaler` in `crates/kvm-core/src/topology.rs`. Corners cross like the rest of the edge. Re-arm hysteresis (16 px, or 250 ms once the cursor was off the edge). |
| Multi-monitor per PC & configurable edge directions (Left/Right/Top/Bottom) | **Partial** | Reciprocal monitor-edge links; each paired PC keeps its own edge. Settings offers one edge per PC on the first monitor. |
| Up to 4 PCs at the same time | **Experimental** | One session per PC, each at its own edge (`crates/kvm-input-capture/src/hub.rs`, `crates/kvm-daemon/src/peers.rs`). Mouse, keyboard, clipboard text and images, file copy, sound, microphone and gamepads work with all of them. The cursor also passes through a PC in the middle to the next one. Streaming, the shared Alt+Tab and Wi-Fi Direct work with one PC at a time: the one that connected first, and the next one when it is gone. Files copied on one PC can't be pasted on a PC it only reaches through another. The gamepad of a PC stops at the first PC. Tested with three PCs simulated in one process over real encrypted sessions with mock input and screens, and with three real daemons on one PC for connecting and dropping out. Not yet used with three real PCs. |
| Automated Windows resolution / DPI change hot-reload mid-session | **Partial** | A hidden window listens for `WM_DISPLAYCHANGE` and re-syncs the monitor list and the streamed virtual display rectangle. Not yet verified live mid-session. |
| Mouse stays off a PC that is locked, shows a UAC prompt or stops answering | **Experimental** | Each PC checks its session lock and input desktop every 250 ms and tells the others (`InputBlocked`). After 2 s without a packet the mouse comes home, and after 5 s the session ends. Tested between two in-process peers, also over a simulated bad network. Not yet tried with a real lock screen or prompt. |
| PCs in use stay awake | **Experimental** | Every 25 s, if someone used this PC since the last time, it restarts its own idle timers while its mouse is away (Windows doesn't count input that the hooks keep from it) and sends `StayAwake` to a PC that it controls or shows a window of. With Settings > Keep the other PCs awake it always sends that. Uses `SetThreadExecutionState` without a lasting request, so a PC nobody uses still goes to sleep. Tested with mock window managers, not yet over a real sleep timeout. |
| `Ctrl+Alt+Del` (Secure Attention Sequence) remote injection | **Unsupported** | Blocked by Windows kernel security boundary (`SendInput` cannot invoke SAS). Documented honestly. |
| Controlling elevated (Admin) windows from an unelevated daemon | **Unsupported** | Blocked by Windows UIPI; surfaces `ElevatedDenied`. Turn on Settings > Run as administrator (or start `yestkvm` as Administrator) on the PC with the admin window. The setting restarts Yest KVM through the normal administrator prompt, once per start; declining keeps it running without admin rights. The launch arguments are tested and the elevation check was compared with `net session` on one PC; the prompt and admin windows such as Task Manager are not yet checked by hand. A command line `yestkvm` that is not elevated cannot talk to an elevated one. |
| Cross-layout IME / dead-key translation parity across mixed OS locales | **Partial** | Raw scan codes and VKs pass cleanly when active PC handles IME; cross-OS macOS/Linux backend parity is **Planned**. |

---

## Networking, Security & Discovery

| Capability | Status | Implementation & Notes |
|---|---|---|
| Automatic LAN discovery (mDNS `_yestkvm._tcp.local.`) | **Implemented** | `crates/kvm-discovery` + manual LAN IP connect/fallback (`add-peer`, `connect`). |
| Explicit TOFU 6-digit pairing & Noise XX/IK authenticated sessions | **Implemented** | `crates/kvm-proto`, OS `SecretStore` keystore (`unpair` revokes pinned peers cleanly). Since 1.0 both users confirm, and the code depends on random numbers of both PCs. Tested in one process over real encrypted sessions, including a no from either PC and an older version; not yet clicked through on two PCs. |
| Encrypted TCP control + AEAD UDP fast input path + replay guard | **Implemented** | `ChaCha20-Poly1305`, `ReplayGuard`, strict input prioritization ahead of bulk transfers. |
| Live telemetry (RTT, jitter, TX/RX/drops, clipboard & stream stats) | **Implemented** | Real measured counters surfaced in Diagnostics UI and `yestkvm diag`. |
| Automatic reconnect after a drop, sleep or restart | **Partial** | Disconnect/timeout restores local input safely. Retries every 2 to 15 s, also after a restart, alternating between the last address and the one announced over mDNS. Every PC has its own retries. When two PCs dial each other at the same moment, both keep the same one of the two connections. The rules, a PC that drops out, and dialing at the same moment are tested in one process; sleep, restart and a changed address are not yet checked on two PCs. Disconnecting by hand on either PC turns it off until someone connects again; checked on two PCs before the restart part was added. |
| Wake a paired PC (Wake-on-LAN) | **Experimental** | `crates/kvm-discovery/src/wake.rs`. Each PC tells its paired PCs the addresses of its network adapters, and which of them has a network and may wake it. The magic packet goes out as a broadcast on every network of the PC that asks. The packet and the list of adapters were checked on one PC; no real PC has been woken yet. |
| Direct Wi-Fi P2P (`net-merge` link) | **Experimental** | Supported on capable Windows Wi-Fi Direct adapters (`crates/kvm-daemon/src/p2p.rs`); falls back to LAN cleanly. |

---

## Workspace Features, Streaming & Peripherals

| Capability | Status | Implementation Integrity Notes |
|---|---|---|
| Bidirectional shared clipboard (UTF-8 text + PNG image, loop-safe) | **Implemented** | `crates/kvm-daemon/src/clipboard.rs` (16 KiB chunking, SHA-256 loop guard, toggleable). Text marked as private by a password manager keeps that mark on the other PC; checked with the real clipboard of one PC. Direction (both, send, receive) and types (text, images, files) can be set on each PC; the filters are tested with two in-process engines, not yet on two PCs. |
| Copy files and folders on one PC, paste on the other | **Experimental** | `clipboard_files.rs`, `clipboard_virtual.rs`. The list is sent on copy, contents are pulled while pasting; the sending PC only reads files it listed. Tests on one PC cover a paste of a folder tree through the Windows shell, the encrypted session between two in-process peers, and clearing the clipboard on disconnect. Not yet checked: Ctrl+V in Explorer between two PCs, and pasting while Yest KVM runs as administrator. Works only in apps that accept virtual files. A paste waits up to 60 s for a dropped connection and goes on from the same byte; tested in one process, not yet with a real drop. About 10 MB/s. |
| Unified cross-PC `Alt+Tab` overlay switcher | **Experimental** | Off by default (`unified_alt_tab: false`). Can be enabled explicitly in Settings or Tray to search windows across both PCs. A streamed app is listed once, on the PC where it is shown. |
| Per-window video streaming & drag-window-to-edge stream | **Experimental** | Off by default (`window_streaming_enabled: false`). Opens a streamed remote DXGI viewer (`Yest KVM Streamed Window`), not a native local window. An app can be sent by dragging or with Stream in the list, or fetched from the other PC with Open here; fetching is tested between two in-process peers with mock windows, not yet on two PCs. Quality (Lite, Balanced, Game or Custom resolution, fps and bitrate) is set on the PC that shows the stream and applies to open streams too; the live change is tested with the real encoder on one PC, not yet between two. App size (Auto or 100% to 200%) is also set there and changes the scale of the virtual monitor on the sending PC; not yet checked between two PCs. Parts of the window that stay still are also sent without loss and drawn over the video while the viewer shows it at its own size, so text stays sharp; a test on one PC checks that still ClearType text arrives pixel for pixel next to a moving part, not yet checked between two PCs. |
| HEVC for streamed windows and displays | **Experimental** | On by default (Settings > Sharper video, option `hevc`), and used when the viewer's graphics card decodes HEVC and the sending PC has a hardware encoder for it. Each PC tells the other at the start of a session (`VideoCodecs`); an older version says nothing and gets H.264. A running stream changes codec without a restart, and a viewer that gets no picture for 2 s asks for H.264. Measured on one laptop with an AMD card at 2560x1440: about the same quality as H.264 with 40% less bitrate. Tested there from capture to viewer, also on a network limited to 1.5 Mbps. Not yet tried between two PCs, or with NVIDIA or Intel. |
| Remote display streaming (`Extend` / `Mirror`) | **Experimental** | Renders remote display in a taskbar-safe maximized DXGI viewer (`Yest KVM Remote Display Viewer`), not a native OS multi-monitor desktop. |
| Apps on the virtual monitor (`stream vdd`, Settings) | **Experimental** | The virtual monitor is a hidden place on this PC for apps used from the peer. An app dragged to the linked edge moves there and opens on the peer as its own window; closing that window, a refusal, Detach, disconnect or quit brings it back. An app can be dragged from either PC with either mouse, and dragging the streamed window back to the edge also returns it; both are covered by tests with mock windows only. Resizing the window on the peer resizes the app. Its taskbar button on its own PC works on the window on the peer like a Windows 11 taskbar button (front or minimized, one window per click); the message path and click rules are tested, the click on two PCs is not yet checked. Each viewer has its own taskbar button, with the app's icon and a small Yest KVM logo in the corner. The viewer shows the app's own cursor (text, hand, loading, resize, custom); not yet checked on two PCs. Verified on one PC with two daemons, except the mouse drag itself; not yet on two PCs. Both PCs share one cursor and focus on the host. Menus need Windows 11 24H2 and are cut off at the app window edge. At most 4 apps at once. Elevated windows cannot be moved. |
| Virtual Display Driver installation | **Experimental** | Official WinGet package, then the signed `MttVDD.inf` through SetupAPI after one administrator prompt. No scripts. Not yet run on a PC without the driver. |
| Sound of the other PC | **Experimental** | `crates/kvm-audio`, off by default. 48 kHz 16-bit stereo, uncompressed (about 1.5 Mbit/s, nothing during silence), 60 ms buffer. Records everything except Yest KVM itself, so both PCs can listen to each other. Heard between two PCs. Needs Windows 10 2004 or later on the PC that sends. |
| Microphone of the other PC | **Experimental** | Off by default, turned on at the PC the microphone is plugged into. Sent like sound. Programs only see it as a microphone through a virtual cable, so the receiving PC needs [VB-CABLE](https://vb-audio.com/Cable/), see Drivers below; programs there pick `CABLE Output`. Both PCs tell each other what they have: sharing can only be turned on when this PC has a real microphone and a connected PC has the driver, and Settings shows what each PC is missing. Nothing is recorded while the other PC lacks the driver. The exchange is tested between three simulated PCs. Opening the microphone was checked on one PC. Not yet checked: the way into VB-CABLE, and between two PCs. |
| Gamepads of the other PC | **Experimental** | `crates/kvm-gamepad`, off by default. Reads Xbox-compatible (XInput) gamepads, up to 4, while the mouse is on the other PC or a window streamed from it is in front. Games only see them through the [ViGEmBus](https://github.com/nefarius/ViGEmBus) driver on the receiving PC, see Drivers below. Sharing can only be turned on when it is there. That driver is no longer developed; version 1.22.0 is the last. No vibration. When changes are sent and buttons let go is unit tested. Not yet checked: with the driver, a real gamepad, or two PCs. |
| Drivers: install and uninstall (Settings, `yestkvm drivers`) | **Experimental** | `crates/kvm-drivers`. VB-CABLE Pack46 and ViGEmBus 1.22.0 come from their makers with a fixed SHA-256, after one administrator prompt and without scripts. VB-CABLE goes in through SetupAPI with its Microsoft-signed driver, and the default speakers and microphone are put back afterwards. A PC that shares its microphone or gamepads then starts by itself. The Virtual Display Driver can be removed here too. Downloads, hashes, unpacking and setting the default device were checked on one PC. Installing and removing the drivers themselves has not been run yet. |
| macOS / Linux host & capture parity | **Planned** | Core protocol and logic compile cross-platform; Win32 backends are implemented and tested on Windows. |

---

## Verification & Test Coverage

### Automated Test Suites (`cargo test --workspace`)

- `kvm-core`: 8000 Hz coalescer summation, packet reduction math, `ModifierState` + `MouseButtonState` drain behavior, `EdgeDetector` corners/hysteresis, `DpiDeltaScaler` sub-pixel remainders, proportional multi-DPI `MonitorTopology`, MRU window aggregator.
- `kvm-proto`: Pairing codes and what happens when a number or key is changed on the way, authenticated fast datagrams, spoofed UDP rejection, `ReplayGuard`, focus priority preemption, single/multi-chunk AEAD cipher roundtrips.
- `kvm-discovery`: Broken discovery records, keystore persistence, pinned peer management.
- `kvm-input-capture` & `kvm-input-emulation`: Sharing the capture between sessions, lock-free panic chord detection (`ScrollLock x2`, `Ctrl+Alt+Backspace`), raw mouse decoding, synthetic `SendInput` `YESTKVM_INJECT_TAG` builders.
- `kvm-stream`: Annex-B H.264 and HEVC parsing, encoder/decoder loopback (`MfVideoEncoder`/`MfVideoDecoder`), bitrate control, video cipher, `LatestFrameSlot`, local OS shortcut bypass logic in `win_viewer`. Virtual display classification and placement, INF lookup and WinGet result handling, decoder following a resolution change.
- `kvm-daemon` integration tests (`phase1a_loopback`, `phase1b_unified_alttab`, `phase1c_polish_and_edge`, `phase3_window_stream`, `several_pcs`):
  - Encrypted TOFU & pinned Noise IK pairing and spoof rejection.
  - Modifier + held mouse button release on forced disconnect and edge transitions.
  - Click-safe outbound and return edge blocking while mouse buttons are held.
  - `cursor_locked` edge blocking and safe remote leave.
  - Unified switcher focus, UIPI `ElevatedDenied` handling, clipboard loop prevention, drag-to-edge dwell & clamp, extended-display pause & local focus fullscreen exit.
  - Three PCs: reaching both neighbours, passing through the middle one and back, a ring, the switch shortcut, clipboard without loops, one PC dropping out.
- `kvm-gamepad`: which changes are sent, and letting go of buttons.
- `kvm-audio`: buffer order, underrun, and constant delay with a faster or slower sender.
- `kvm-ui` & `kvm-cli`: launch mode parsing, input parsing, tray icon generation, CLI subcommands (`lock`, `unlock`, `stream`, `p2p`).

### Manual Dual-PC Verification Checklist (Rule K)

Before releasing builds, verify on two real Windows PCs (`PC1` + `PC2`):

0. **Pairing:** Unpair both PCs and connect. Confirm both show the same code and the settings window opens on both, that nothing works until Codes match is clicked on both, and that Cancel on either ends it on the other.
1. **Disconnect / Kill Safety:** Force-close `yestkvm` on `PC2` while `PC1` holds `Shift` + Left Mouse Button -> verify `PC1` immediately regains local mouse/keyboard with no stuck keys/buttons.
2. **Click-Safe Drag Near Edge:** Drag a scrollbar or highlight text up against the linked monitor edge -> verify control does NOT accidentally jump to `PC2` while mouse button is down.
3. **Cursor Lock & Reclaim:** Toggle `Lock cursor to this PC` (Tray / Settings / `yestkvm lock`) and press `Ctrl+Alt+Backspace` while controlling `PC2` -> verify immediate local ownership recovery.
4. **Native Alt+Tab Default:** Verify clean default install keeps `Unified Alt+Tab` OFF and `Alt+Tab` switches native windows on whichever PC owns input.
5. **Viewer Safety (Experimental):** Verify the Display Viewer opens maximized above the taskbar and passes `Win` / `Alt+Tab` / `Alt+F4` locally when Game Lock is off.
6. **Apps on the other PC:** Turn on Window & display streaming on both PCs, connect, drag a browser to the `PC2` edge. Confirm the virtual monitor turns on by itself, the browser leaves the `PC1` screen and only the browser opens on `PC2`, then click, type, open a menu and resize it there. Close it on `PC2` and confirm it returns to its old place on `PC1`. Drag it over again, then drag its window back from `PC2`. Drag an app of `PC2` to `PC1`, once with each mouse. While one is streaming, open Unified Alt+Tab on both PCs and confirm it is listed once. Repeat and unplug the network instead.
7. **Files:** Copy a folder in Explorer and paste it in a folder on the other PC, then once in the other direction. Do the same with Yest KVM running as administrator on one PC. Paste a file of a few GB, unplug the network for 20 seconds and confirm the copy goes on and the file is identical.
8. **Sound:** Turn on the other PC's sound on both PCs, play music on one, then on both. Confirm there is no echo, and that switching the default speakers keeps it playing.
9. **Shortcuts and Reconnect:** Set a shortcut to switch PC and use it from both keyboards while typing. Restart one PC, then put one to sleep and wake it; confirm they connect by themselves. Click Disconnect, restart Yest KVM and confirm it stays disconnected.
10. **Waiting Cursor:** While controlling the other PC, close the last streamed app so the virtual monitor turns off. Confirm no cursor stays in the middle of the first PC's screen.
11. **Microphone:** Open Settings on `PC1` and confirm that sending its microphone can't be turned on and that it names `PC2`. Click Install next to Receive a microphone on `PC2`, confirm its default speakers stay the same and that the switch on `PC1` becomes available. Turn it on. Record `CABLE Output` on `PC2`. Then click Uninstall and confirm the device is gone.
12. **Gamepad:** Click Install next to Receive gamepads on `PC2`, share the gamepads of `PC1`, move the mouse to `PC2` and play. Hold a button, move the mouse back and confirm the button is let go on `PC2`. Unplug the gamepad. Click Uninstall.
13. **Three PCs:** Connect `PC2` and `PC3` to `PC1` and pick an edge for each. Go to both and back, then from `PC2` through `PC1` to `PC3` and back. Type, copy text and copy a file in each direction. Close Yest KVM on `PC3` while the mouse is there and confirm `PC1` has it back and `PC2` stays connected.
14. **Driver Install:** On a PC without the driver, press `Install driver`, approve the prompt and confirm the driver shows under Display adapters.
