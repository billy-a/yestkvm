# Privacy Policy (`yestkvm`)

`yestkvm` is a 100% free, open-source, local-first Software KVM built in Rust. It is designed from first principles to keep all keyboard input, mouse movements, window metadata, and clipboard contents strictly within your local network.

## Core Privacy Commitments

1. **100% Local LAN Operation — Zero Cloud / Relay Servers**
   All discovery, pairing, input forwarding, window enumeration, and focus switching happen directly between your own devices over your local area network (LAN / Wi-Fi / direct Ethernet). `yestkvm` never connects to external servers, cloud relays, or analytics endpoints. The only downloads are drivers, and only when you click Install in Settings: the virtual display driver through Windows Package Manager (WinGet), VB-CABLE from vb-audio.com and ViGEmBus from github.com.

2. **Zero Telemetry**
   `yestkvm` collects, records, and transmits **zero** telemetry, usage analytics, crash reports, or keystroke logs.

3. **Explicit 6-Digit TOFU Pairing Required Before Input Routing**
   No keyboard event, mouse delta, window title, icon, or clipboard item is transmitted to or accepted from another machine until both sides complete an explicit **Trust On First Use (TOFU)** pairing handshake verified by an identical 6-digit confirmation code shown on both screens. All traffic is end-to-end encrypted using the Noise Protocol (`X25519 + ChaCha20-Poly1305`).

4. **System Input & Window API Disclosure**
   Because `yestkvm` functions as a Software KVM with Unified Alt+Tab switching, it uses OS-level input and window management APIs strictly while running with user consent:
   - **Windows**: `WH_KEYBOARD_LL` (to intercept `Alt+Tab` and forward keys when controlling a paired peer), Raw Input for mouse deltas (high-polling-rate support), `EnumWindows` / DWM attributes / `SendMessageTimeoutW` (to display active windows and icons in the local switcher), and `SendInput` / `SetForegroundWindow` on the active paired target.
   - **macOS (Phase 2)**: `CGEventTap`, `CGEventPost`, and `AXUIElement` (Accessibility-first design without requiring Screen Recording permissions for core switching).
   - No captured input or window metadata ever leaves your paired local peers.

5. **Sound, Microphone, Gamepads and Files Only When You Ask**
   Sound is recorded only while the user of a paired PC has turned on "Play the other PC's sound here", and it is never stored. The microphone and the gamepads are off until you turn them on in Settings on the PC they are plugged into. Then the microphone goes to every connected PC, and is never stored. Copied or dragged files are read only while they are pasted or dropped on the paired PC. With several PCs connected, text and images copied on one reach all of them. The addresses of the connected PCs are kept in the local settings file so Yest KVM can connect to them again.

6. **Secure Credential Storage (No Plaintext Secrets)**
   Device identity private keys and pinned peer public keys are stored in the operating system's encrypted credential vault (Windows Credential Manager; macOS Keychain in Phase 2), never in plaintext JSON configuration files.

## Clean Uninstallation

`yestkvm` leaves no hidden background services or persistent telemetry state:
1. Quit `yestkvm` from the system tray (or stop `yestkvm-daemon`).
2. Uninstall via Windows Settings (`Apps -> Installed apps`), `winget uninstall`, `scoop uninstall`, or by deleting the portable folder.
3. Any stored pairing keys can be removed from Windows Credential Manager (`yestkvm/*`) or via `yestkvm-cli` once pairing management commands land in Phase 1A.
