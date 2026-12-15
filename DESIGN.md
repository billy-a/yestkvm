# DESIGN.md — Yest KVM Desktop Application

> Single source of truth for visual direction, design tokens, component hierarchy, and native Windows desktop UI craft in **Yest KVM**.

- **Last Verified:** `2026-12-14`
- **Archetype / Reference Craft:** Windows Native System Utility (inspired by Microsoft PowerToys, Windows 11 Settings, Tailscale, Parsec)
- **Primary Surface:** Resizable Windows 11 Desktop Utility (`preferred 980x680`, `min 740x540`) + Dark Charcoal Non-Activating Alt+Tab Switcher (`UnifiedOverlay`)
- **Primary User Action:** Pair or connect local LAN / Wi-Fi Direct PCs cleanly with zero visual noise

---

## 1. Brand Identity & Logo

- **Official Product Name:** **Yest KVM** (Git repository remains `yestkvm`)
- **Brand Mark:** Extracted transparent geometric **Y-Bridge** emblem (`crates/kvm-ui/assets/yest-logo-light.png` `#167C80` + `#20272B` on light header; `yest-logo-light-32.png` tight-padded `32x32` white titlebar `ICON_SMALL`; `yest-app-icon-48.png` rounded white-squircle tile for `ICON_BIG` on taskbar/Alt+Tab; `yest-logo-32.png` `#1E9B9F` + `#FFFFFF` for dark taskbar tray; multi-resolution `yest-kvm.ico` embedded PE resource for GNU and MSVC builds).
- **Personality:** Professional, Minimal, Technical, Modern, Reliable, Clean.

---

## 2. Color System

### Light Workspace (Main Settings & Control Window)

| Token (`theme.slint`) | Hex | Role |
| --- | --- | --- |
| `Theme.bg-canvas` | `#F4F5F6` | Neutral Windows window canvas |
| `Theme.bg-surface` | `#FFFFFF` | Header, tab strip, grouped settings panels, footer |
| `Theme.border-subtle` / `border-strong` | `#E1E5E7` / `#CBD3D7` | Clean 1px section dividers & input outlines |
| `Theme.accent` / `accent-hover` | `#167C80` / `#126B6F` | Primary actions (`Connect`, `Apply`), active tabs & sliders |
| `Theme.accent-subtle` | `#E7F2F1` | Active peer row highlight & TOFU pairing strip |
| `Theme.ink-primary` / `ink-secondary` | `#20272B` / `#68747B` | Headings, control labels, helper copy |
| `Theme.success` / `warning` / `danger` | `#16794B` / `#9A5B13` / `#C0352B` | Restrained status dots, firewall strip, isolated destructive controls |

### Dark Charcoal Chrome (Alt+Tab Task Switcher Overlay)

| Token (`theme.slint`) | Hex | Role |
| --- | --- | --- |
| `Theme.dark-canvas` | `#18282C` | Deep teal-charcoal overlay backing |
| `Theme.dark-surface` / `elevated` | `#20272B` / `#25363B` | Window card & selected card surfaces |
| `Theme.dark-border` | `#313E45` | Card outline & thumbnail frame |
| `Theme.dark-accent` | `#22A2A7` | Selected focus ring, filter bar outline, QPC readout |

---

## 3. Typography & Spacing

- **Primary UI Font:** `Segoe UI Variable Text` (native Windows 11 system UI family)
- **Technical / Monospace Font:** `Consolas` for LAN IPs, TCP/UDP ports, Peer IDs, latency metrics, percentage readouts, and diagnostic event logs
- **Spacing Scale & Radii:** Strict `4px` spacing multiples; restrained `6px` containers/buttons (`30px` button height, `32px` filter input height), `5px` inputs, native `40x20px` toggle switches (`WinToggle`), and uniform `24x24` `1.8px` Lucide-style stroke icons from `crates/kvm-ui/ui/icons.slint`.

---

## 4. Layout & Anti-AI-Slop Rules

- Flat `48px` white header (`Y-Bridge` logo + `"Yest KVM"`, version, quiet network state, `Refresh`, `Hide to Tray`) + `41px` underline tabs (`Link & Desk`, `Devices`, `Settings`, `Diagnostics`).
- **Single-home settings rule:** Zero duplicate controls across tabs — `Desk edge` and `Direct connect by LAN IP` live exclusively on `Link & Desk`; `Cursor speed`, `Automatic multi-DPI scaling`, `Direct Wi-Fi P2P`, `Shared clipboard`, `Unified cross-PC Alt+Tab switcher`, and `WINDOW & DISPLAY STREAMING` (strictly opt-in, OFF by default, including guided `Virtual Display Driver (IddCx)` setup) live exclusively on `Settings`; `Preview Alt+Tab` lives on `Diagnostics` and the system tray menu. When streaming is toggled ON, live stream controls, **Extend Display** rows (`WGC CreateForMonitor` borderless fullscreen mode), and the window picker appear contextually on `Link & Desk` without cluttering the default standby view.
- **Scrollable `Flickable` body:** Responsive down to `740x540` (and up through `1024x768`, `1280x720`, `1440x900`) without clipping or horizontal scrolling.
- **No AI-dashboard clutter:** Single flat `#FFFFFF` section containers separated by `1px` hairline rules instead of nested cards-within-cards, oversized empty boxes, decorative gradients, or pill-shaped buttons.
