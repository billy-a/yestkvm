# Yest KVM: Core KVM Behavior Rules & Engineering Requirements

This document is the canonical behavioral specification for Yest KVM. All implementation decisions, protocol changes, and UI controls are governed by these rules.

**Primary principle:** Reliability, predictable input ownership, security, and low-latency correctness always take priority over visual appearance or feature count. Never fake functionality that is not technically implemented.

---

## Windows System-Reserved Shortcuts & Security Boundaries

| Shortcut / Action | Windows OS Behavior | Yest KVM Behavior & Boundary |
|---|---|---|
| `Ctrl+Alt+Del` (SAS) | Intercepted exclusively by the Windows kernel Secure Attention Sequence. | **Unsupported** for ordinary remote `SendInput` injection. Never claim ordinary user-mode input injection can trigger SAS. |
| `Win+L` (Lock PC) | Locks the active Windows session and transitions to the Winlogon Secure Desktop. | Works while controlling an unlocked active desktop, subject to OS policy. Once locked, the Secure Desktop blocks unprivileged `SendInput` and screen capture, so the mouse goes back to its own PC and can't cross until the PC is unlocked. The same goes for a UAC prompt. |
| Elevated (Admin) Windows | Protected by Windows UIPI (User Interface Privilege Isolation). | An unelevated daemon cannot focus or inject input into elevated windows; surfaced explicitly as `ElevatedDenied`. |
| Local Emergency Reclaim | Always processed locally inside `WH_KEYBOARD_LL` before forwarding. | `Ctrl+Alt+Backspace` or double-tapping `Scroll Lock` (`2x Scroll Lock` within 400 ms) immediately returns mouse/keyboard ownership to the local PC and releases held remote modifiers and mouse buttons. |
| Viewer Local OS Shortcuts | `Win`, `Alt+F4`, `Alt+Space`, `Alt+Tab`, `Alt+Esc` inside a non-locked DXGI viewer window. | Kept on the local PC when FPS Game Mouse Lock (`Ctrl+Alt+G`) is OFF so the local desktop remains controllable. |

---

## Core KVM Behavior Rules

### 1. Core Principle

Yest KVM must make multiple physical computers behave as closely as possible to one unified workstation.

- The user must not feel that they are switching between two separate computers.
- All connected computers must behave as parts of one continuous workspace.
- Prioritize seamless interaction, predictable behavior, low latency, input accuracy, connection reliability, and no unexpected focus changes.
- Never fake functionality that is not technically implemented.

### 2. Monitor Layout Rules

1. Every connected computer must have a configurable screen position.
2. Users can arrange screens horizontally or vertically.
3. Support left, right, top, and bottom positioning.
4. Monitor positions must match their actual physical arrangement.
5. Support different monitor resolutions.
6. Support different aspect ratios.
7. Support different DPI scaling settings.
8. Support primary monitor designation.
9. Support multiple monitors per computer.
10. Monitor arrangement must persist after application restart.

The virtual workspace must accurately represent the physical screen layout.

### 3. Mouse Behavior Rules

1. Mouse movement must be continuous between connected computers.
2. Crossing a configured screen boundary transfers mouse control to the adjacent computer.
3. Mouse movement must preserve relative position when crossing screens.
4. Do not reset the cursor to the center when switching computers.
5. Mouse movement must not jump unexpectedly.
6. Support different screen resolutions and scaling.
7. Mouse movement must follow the configured monitor arrangement.
8. Prevent accidental switching when the cursor touches unrelated screen edges.
9. Support configurable transition boundaries.
10. Support configurable switching hotkeys.
11. Allow users to lock mouse control to one computer.
12. Provide an emergency escape shortcut.
13. Restore mouse control to the local computer if a remote connection fails.
14. Never allow mouse control to become permanently trapped on a disconnected computer.

#### Mouse Buttons

- Left click must work correctly.
- Right click must work correctly.
- Middle click must work correctly.
- Mouse wheel scrolling must work correctly.
- Horizontal scrolling should be supported.
- Additional mouse buttons (`X1`/`X2`) should be supported when possible.
- Preserve button-down and button-up states.
- Prevent stuck mouse buttons after disconnects or peer switches.

### 4. Keyboard Behavior Rules

1. Keyboard input must follow the currently active computer.
2. Only one computer receives normal keyboard input at a time.
3. Preserve keyboard layout where possible.
4. Preserve modifier key states cleanly across switches.
5. Handle key-down and key-up events correctly.
6. Support Shift, Ctrl, Alt, Windows key, and function keys.
7. Prevent stuck modifier keys.
8. Do not duplicate keyboard events.
9. Do not silently drop key events.
10. Support configurable keyboard shortcuts.

#### Special Shortcut Rules

- `Ctrl+C`: Copy on active computer.
- `Ctrl+V`: Paste on active computer.
- `Ctrl+X`: Cut on active computer.
- `Ctrl+Z`: Undo on active computer.
- `Alt+Tab`: Switch applications on active computer.
- `Win+D`: Show desktop on active Windows computer.
- `Win+L`: Lock the active Windows computer, subject to OS security restrictions.
- `Ctrl+Alt+Del`: Handle according to Windows security restrictions. Never claim ordinary remote input injection can bypass the secure attention sequence.

### 5. Alt+Tab & Window Focus Rules

1. `Alt+Tab` must operate on the computer currently receiving keyboard input.
2. Switching between computers must not accidentally trigger `Alt+Tab` on both computers.
3. Application focus must remain predictable.
4. When the mouse crosses to another computer, keyboard focus follows cleanly.
5. The previous computer must not continue receiving keyboard events.
6. Focus must recover correctly after reconnecting.
7. Window switching must remain native to each OS in standard KVM mode (`unified_alt_tab: false` by default).

#### Unified Desktop / Streaming Mode

When remote streaming or Unified Alt+Tab is explicitly enabled:

- Support global window switching only as an explicit opt-in overlay.
- Support cross-display streaming viewers where technically possible.
- Preserve application state during transitions.
- Do not pretend remote windows are native local windows.
- Clearly distinguish streamed remote applications and displays from native local applications.

### 6. Clipboard Rules

1. Support clipboard synchronization between paired computers.
2. Text copying must work in both directions.
3. Image copying should be supported.
4. File clipboard transfer should be supported where possible.
5. Preserve clipboard content types.
6. Prevent synchronization loops.
7. Prevent duplicate clipboard events.
8. Allow clipboard synchronization to be disabled.
9. Support configurable synchronization direction.
10. Handle large clipboard content safely.
11. Never transfer clipboard content to untrusted or unpaired devices.
12. Keep text that its program marked as private (password managers) out of the clipboard history and cloud clipboard of the other PC, and remove it there when that program clears it.

### 7. File Transfer & Window Drag Rules

1. Support file transfer between connected computers by copy and paste. Files held at the screen edge stay on their PC.
2. Show transfer progress.
3. Allow transfer cancellation.
4. Handle interrupted transfers.
5. Avoid duplicate file transfers.
6. Validate file names and destination paths.
7. Never overwrite existing files silently.
8. Clearly indicate whether an operation is a file transfer or an actual cross-display window stream.

#### Cross-Computer Window Dragging (Streaming)

- Opt-in only (`window_streaming_enabled` + `drag_to_stream_enabled`).
- When dragged to a linked edge for the hold dwell (50 ms), opens a remote DXGI stream viewer window rather than faking a native OS window migration. If the virtual monitor is on, the real window is moved there so it leaves the local screen, and returns when the viewer closes or is dragged back to the linked edge. The same applies when the window is dragged with the peer's mouse.
- Preserve size/aspect ratio where possible.
- Handle unsupported applications gracefully.
- Do not implement a visual-only fake window transfer.

### 8. Connection Rules

1. Discover available devices on the local network.
2. Allow manual IP connection.
3. Require explicit pairing before control.
4. Authenticate every connected device.
5. Encrypt all network communication.
6. Monitor connection health.
7. Show live connection latency (RTT and jitter).
8. Reconnect automatically when possible.
9. Handle Wi-Fi interruptions gracefully.
10. Support Ethernet connections.
11. Detect sleeping and unavailable computers.
12. Prevent stale sessions.
13. Do not accept unauthorized connections.
14. Do not block local computer input when a remote computer becomes unavailable.

### 9. Multiple Computer Rules

1. Support at least two computers.
2. Architecture allows additional computers.
3. Every computer has a unique device identity.
4. Every screen has a unique identifier.
5. Screen positions are configurable per link.
6. Mouse transitions follow adjacent screen boundaries.
7. Input routing identifies the active destination unambiguously.
8. Disconnecting one peer restores local control without disrupting local workflows.
9. Users can disconnect cleanly without restarting the daemon.
10. Up to four PCs can be connected at once, each at its own edge. Putting a PC at an edge that is taken moves the other one to a free edge.
11. Only one PC has the mouse and keyboard at a time. What a PC in the middle passes on ends when its peer takes the mouse back or disconnects.
12. Features that work with one PC at a time (streaming, shared Alt+Tab, Wi-Fi Direct) say so and stay with the PC that connected first.

### 10. Resolution & Display Rules

1. Detect display resolution changes.
2. Detect monitor connection and disconnection.
3. Handle different DPI scaling settings.
4. Support different refresh rates.
5. Handle orientation changes cleanly.
6. Recalculate screen boundaries when display configurations change.
7. Avoid mouse coordinate mismatches.
8. Recover from remote display resolution changes.
9. Provide safe fallback bounds for virtual displays.

### 11. Performance Rules

1. Mouse movement must feel immediate.
2. Keyboard input must have minimal delay.
3. Avoid unnecessary network round trips.
4. Never block the UI thread on capture, IPC, or network I/O.
5. Separate TCP control and UDP high-frequency input datagrams.
6. Prioritize input events and focus requests over bulk icon/clipboard transfers.
7. Use hardware acceleration (D3D11 + Media Foundation hardware H.264 or HEVC) for streaming where available.
8. Avoid unnecessary screen capture when streaming is off or inactive.
9. Expose real measured RTT, jitter, packet counters, FPS, and encoder stats.
10. Recover gracefully from latency spikes.

All performance figures reported to the user or logs must be measured on real hardware/networks; never display simulated values as real telemetry.

### 12. Failure & Recovery Rules

1. If remote connection fails, immediately restore local mouse and keyboard control.
2. Handle remote sleep/drop cleanly via timeout and heartbeat monitoring.
3. Support re-authentication via pinned Noise IK keys on reconnect.
4. Release all held injected keys and mouse buttons after disconnect or focus return.
5. Handle UI or viewer exits without trapping local OS input.
6. Handle display topology changes during an active session.
7. Surface clear error messages.
8. Keep diagnostic logs and counters free of sensitive clipboard/keystroke payloads.
9. Never silently lose or stick input ownership.
10. Never require a full OS restart for recoverable transport errors.

### 13. Security Rules

1. Require explicit Trust-On-First-Use (TOFU) 6-digit code verification before pinning a peer. The user has to confirm on both PCs, and the code has to depend on random numbers of both that neither can choose after seeing the other's. `--pair` skips the question for the first new PC only.
2. Encrypt transport sessions (Noise XX/IK + ChaCha20-Poly1305 + per-stream tokens).
3. Authenticate every reconnecting peer against the local OS keystore.
4. Reject unauthenticated TCP/UDP/video packets.
5. Provide immediate disconnect and Cursor Lock controls.
6. Store identities and pinned keys via the OS credential store (`SecretStore`), never plaintext secrets in UI logs.
7. Validate IPC and stream preambles strictly. Whatever an unpaired PC sends (discovery records, handshakes, names) must be bounded in size, number and time.
8. Respect Windows UIPI and Secure Desktop boundaries.
9. Clearly surface active control/viewing state in tray, status bar, and viewer title bars.
10. Allow users to unpair trusted devices anytime.

### 14. Absolute UX Rules

- One mouse, one keyboard, continuous multi-PC workspace.
- No manual switching required during normal screen-edge transitions (unless Cursor Lock is enabled).
- No unexpected cursor jumps or center-warping when crossing edges.
- No duplicate keyboard input.
- No stuck modifier keys or held mouse buttons.
- No lost local control.
- No unexpected focus switches.
- No silent connection failures.

### 15. Implementation Integrity

Every capability must be classified strictly as one of:

- `Implemented`: End-to-end functional and verified.
- `Partial`: Core mechanism exists with documented constraints.
- `Experimental`: Opt-in capability with known caveats or active stabilization.
- `Planned`: Not yet implemented.
- `Unsupported`: Technically blocked or restricted by the OS.

A UI toggle or control never counts as an implemented feature on its own.

---

## Additional Engineering Rules

### A. Input Ownership Management

1. Every connected computer has an explicit ownership state (`Local`, `Controlling Peer`, `Controlled by Peer`).
2. Only one computer owns normal keyboard and mouse forwarding at any instant.
3. Ownership transitions flush queued coalesced deltas before switching.
4. All held modifier keys and mouse buttons are released on the previous target before leaving or disconnecting.
5. Outbound and inbound modifier/button state machines are tracked independently.
6. Never leak key-up or button-up events to the wrong peer.
7. Recover local ownership automatically if the transport session drops.
8. Emergency reclaim (`Ctrl+Alt+Backspace` or `2x Scroll Lock`) always restores local control.
9. Synthetic injected events carry `YESTKVM_INJECT_TAG` so capture hooks never re-capture our own `SendInput` output.
10. Coalesced raw mouse deltas keep high-polling mice (`8000 Hz`) smooth without dropping fractional DPI remainders.

### B. Advanced Mouse Management

1. Supports mixed screen dimensions and aspect ratios via normalized `[0.0, 1.0]` span mapping.
2. Supports mixed Windows DPI scaling (`DpiDeltaScaler` with sub-pixel remainder accumulation).
3. The whole edge crosses, corners included. After it comes back the edge opens again once the cursor is 16 px away from it. After 250 ms one pixel is enough, which prevents bounce loops. A cursor that waits on the edge never crosses by itself. It is hidden there and shows again as soon as it moves, also when Yest KVM is closed or killed; only a small window of our own hides it, never the cursors of Windows. Movement from the other PC only counts while its mouse is here: what comes a little early is kept, what comes late is dropped. When the connection is lost, the cursor goes back to where it left the screen. A fast move through the corner that touches the virtual monitor counts as a move to the edge. While the mouse is on another PC, the windows of its apps here send no mouse input.
4. Partial-edge transitions map proportionally across matching monitor edges.
5. Edge switching is suppressed whenever any mouse button (`Left`, `Right`, `Middle`, `X1`, `X2`) is held, except for drag-to-stream (opt-in).
6. Inbound return-edge switching is suppressed while remote mouse buttons are held down.
7. Explicit drag-to-edge stream requires sustained dwell (50 ms) on a linked edge with Left button held.
8. Supports Cursor Lock to freeze control on the local PC.
9. Preserves entry/exit cursor coordinates instead of warping to screen center.
10. Recalculates monitor rectangles and DPI scaling on resync.

### C. Keyboard Compatibility

1. Passes hardware scan codes, extended-key flags (`0xE000`), and virtual keys faithfully.
2. Preserves active PC OS layouts and IME handling when the active computer handles key presses.
3. Distinguishes held modifiers (`Left`/`Right` Shift, Ctrl, Alt, Win) cleanly.
4. Releases all held remote/local modifiers atomically on switch/disconnect.
5. Respects UIPI and Windows SAS limits honestly without spoofing admin bypasses.
6. Leaves local OS shortcuts (`Win`, `Alt+F4`, `Alt+Space`, `Alt+Tab`, `Alt+Esc`) on PC1 when using an unlocked stream viewer window.

### D. Display & Streaming Architecture

1. Separates WGC/GDI capture, Media Foundation H.264 and HEVC encode/decode, encrypted multiplexed TCP video framing, DXGI presentation, and input forwarding (`kvm-stream`).
2. Uses hardware encoders (`AMF` / `NVENC` / `QSV`). HEVC only when the viewer said its graphics card decodes it and the sender has a hardware encoder. When that fails in the middle of a stream, H.264 takes over, and in the end the software H.264 encoder of Windows.
3. Offers quality presets (`Lite 30fps`, `Balanced 60fps`, `Game 60fps`). The virtual monitor gets the smallest size its driver has that the screen of the viewing PC fits in, and the scale that PC asks for: the one set under App size, or the scale of the screen the app is shown on. Setting the scale uses a request Microsoft does not document. When Windows refuses it, apps keep the scale they had.
4. Uses `LatestFrameSlot` single-slot handoff so stale frames drop cleanly without adding latency.
5. **Architectural honesty:** Remote display/window streaming renders inside a native DXGI window (`Yest KVM Remote Display Viewer` / `Yest KVM Streamed Window`) and does not pretend to create a kernel-native extended desktop across PCs.

### E. Distributed Window Management

1. Explicitly distinguishes local native windows from streamed DXGI viewer windows in UI titles and window lists.
2. Never simulates process migration when streaming a window video feed over TCP.
3. Focus handoff restores minimized windows and prevents elevated windows from failing silently (`ElevatedDenied`).
4. Auto-exits viewer `F11` borderless fullscreen if local PC focus moves to a non-viewer window.

### F. Network Reliability

1. Separates bulk/control/video channels (`TCP` control + video sockets, `UDP` fast mouse deltas).
2. Prioritizes input and focus requests ahead of bulk transfers.
3. Uses strict replay protection (`ReplayGuard`) and ChaCha20-Poly1305 AEAD on UDP datagrams and TCP streams.
4. Handles local network changes, direct IP connections, and LAN/Wi-Fi Direct transport cleanly.

### G. Peripheral & Audio Management

Optional extensions (sound, file transfer) stay separate from the core KVM, which keeps working without them. Sound, microphone and gamepads are off by default. The microphone and gamepads can only be turned on at the PC they are plugged into. They need a driver of someone else on the receiving PC (VB-CABLE, ViGEmBus). Settings installs and removes it, only when the user asks, from its maker and with a known hash; without it sharing can't be turned on, and Yest KVM says on which PC what is missing. Installing one must not change the default speakers or microphone. VB-CABLE has to be shown with its origin (www.vb-cable.com) and as donationware. USB and printer redirection are out of scope. Windows can share printers by itself.

### H. Session & Workspace Persistence

Persists workspace preferences (the edge and address of each PC, `dpi_scaling_enabled`, `mouse_sensitivity_pct`, `clipboard_enabled`, `unified_alt_tab`, `drag_to_stream_enabled`, `stream_quality_preset`, and safe `window_streaming_enabled: false` default) plus cryptographic identity and paired peer pins across restarts.

### I. Privacy & Security

1. Explicit visual indicators (`Controlling ...`, `Controlled by ...`, `Local PC (Cursor Locked)`, viewer title bars, tray status dots).
2. One-click Cursor Lock and Disconnect controls.
3. Device unpairing (`unpair`).
4. Diagnostic logs never dump clipboard text/images or keystroke contents.

### J. Performance Monitoring

Displays real observed RTT (min/avg/current), jitter, UDP TX/RX/dropped packet counts, TCP message counts, clipboard counts, window cache counts, and live stream FPS/codec stats.

### K. Testing Requirements

Critical behaviors are backed by workspace unit/integration tests (`cargo test --workspace`) and documented real-hardware dual-PC test procedures in [`FEATURE_STATUS.md`](FEATURE_STATUS.md).

### L. Implementation Integrity

Never upgrade a status to `Implemented` until it is end-to-end verified on Windows. Keep experimental features (`Unified Alt+Tab`, `Window & display streaming`, `Direct Wi-Fi P2P`) off by default, listed as experimental in `FEATURE_STATUS.md`, and non-blocking for standard KVM operation.
