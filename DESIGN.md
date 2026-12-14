# DESIGN.md — yestkvm Control Center

> Single source of truth for visual direction, design tokens, component standards, and desktop UI craft in `yestkvm`.

- **Last Verified:** `2026-12-14`
- **Archetype / Trade:** Software / Tech · Signature Teal & Gold Desktop KVM Workspace (`saas-dashboard` adapted into original top-command-bar workbench)
- **Primary Surface:** Windows 11 Desktop Utility (`960x680` Control Center + non-activating dark Teal & Gold Alt+Tab switcher overlay)
- **Primary User Action:** Pair/connect local LAN or Wi-Fi Direct PCs and tune screen edge, cursor speed, and transport diagnostics in one glance

---

## 1. Art Direction & Taste Dials

- **Direction Name:** **Abyssal Teal & Burnished Gold Workbench**
- **3-Word Mood:** Precise, Warm, Sovereign
- **Taste Dials (1–10):**
  - **Layout Symmetry vs. Asymmetry:** `4` (full-width command header + horizontal workspace tabs + asymmetric 58/42 LAN desk split)
  - **Spacing & Data Density:** `7` (operational workstation density with clean breathing room and zero marketing filler)
  - **Motion & Tactile Feel:** `2` (crisp instant hover/active feedback without distracting animation)
  - **Border & Contrast Crispness:** `6` (1px hairline teal-tinted dividers `#DCE7E9` / `#B7E2E8` over `#F3F7F7` low-glare canvas)
  - **Corner & Surface Geometry:** `5` (`6–10px` clean cards/buttons, `1px` rules, signature `2px` gold header underline)
  - **Typographic Personality:** `4` (native Windows UI sans with tabular clarity on IPs, percentages, TOFU codes, and RTT)
- **Original Identity Statement:** Distinct from TeamViewer/AnyDesk clones — uses a deep abyssal teal top command bar (`#112226`) edged with burnished gold (`#C9A05A`), horizontal task tabs, and a workstation desk header strip instead of a generic blue sidebar.
- **Explicit Anti-References:** Blue TeamViewer sidebar clones, generic purple-pink AI gradients, fake numeric eyebrow labels (`001`), bloated marketing banners.

---

## 2. Color System (60-30-10 Architecture)

- **Theme Polarity:** Low-Glare Warm-Teal Light Workspace (`Control Center`) + Dark Abyssal Teal & Gold Chrome / Task Switcher (`Command Header`, `Tray`, `UnifiedOverlay`)

| Role | Share | Token (`theme.slint`) | Light Value | Dark Value (Header / Overlay) | Usage |
| --- | --- | --- | --- | --- | --- |
| Canvas / Ground | 60% | `Theme.bg-canvas` / `#112226` | `#F3F7F7` | `#112226` | Main workspace backdrop / dark switcher ground |
| Structural Surface | 30% | `Theme.bg-surface` / `Theme.bg-header` | `#FFFFFF` | `#12323A` | Cards, tab strip, status footer / dark header chips |
| Teal Accent | 10% | `Theme.teal` | `#1F8A96` (`--teal`) | `#3BB3C2` (`--teal` dark) | Primary `Connect` / `Approve`, active tab, edge pills, P2P switch |
| Teal Bright | — | `Theme.teal-bright` / `Theme.teal-dark-bright` | `#4EC4D4` (`--teal-bright`) | `#6FD8E6` (`--teal-bright` dark) | Active focus highlights, selected card border in overlay |
| Teal Soft & Border | — | `Theme.teal-soft` / `Theme.teal-border` | `#E8F6F8` / `#B7E2E8` | `#12323A` / `#1E5862` | Connected peer highlight, active tab wash, container borders |
| Gold Accent & Ink | — | `Theme.gold` / `Theme.gold-ink` | `#C9A05A` / `#825F1F` | `#C9A05A` / `#E2C084` | Brand monogram, header rule, `Alt+Tab Switcher` CTA, `Apply` cursor speed, remote pill |
| Gold Soft, Border & Ink | — | `Theme.gold-soft` / `Theme.gold-border` / `Theme.on-gold` | `#FBF4E4` / `#E6CD9B` / `#112226` | `#2A2416` / `#5E4B26` / `#112226` | TOFU pairing banner, firewall warning, display count pill, text on gold |
| Semantic Status | — | `Theme.success` / `Theme.warning` / `Theme.danger` | `#0D7F6B` / `#825F1F` / `#C53030` | — | Connected status, warnings, isolated destructive `Disconnect` / `Panic Reclaim` |

---

## 3. Typography System

- **Primary Family:** Native OS System UI Sans (Slint default font stack, zero network fonts)
- **Scale & Metrics:**
  - **Command Title / Card Heading:** `16px` / `14px` weight `700`
  - **Control Labels & Tabs:** `12px` weight `600–700`
  - **Helper / Metadata / Shortcuts:** `10–11px` weight `400–600`
  - **KPI Readout & TOFU Code:** `18px` / `24px` weight `700`

---

## 4. Layout, Navigation & Media Rules

- **Navigation Pattern:** `58px` Deep Abyssal Teal Top Command Header (`yestkvm` gold vector KVM emblem, Net profile pill, gold `Alt+Tab Switcher` button, `Refresh`, `Hide to Tray`) + `46px` crisp white Horizontal Workspace Tab Bar with Lucide-style Slint vector icons (`Link & Desk`, `Devices`, `Pointer & P2P`, `Diagnostics`) + `32px` bottom status footer.
- **Iconography Rules:** Zero letter badges (`K`, `RC`, `DV`) or emoji icons — all icons use uniform `24x24` `Path` vectors from [`icons.slint`](crates/kvm-ui/ui/icons.slint) with `1.9px` rounded strokes and pointer cursors on interactive targets.
- **First Screen (`Link & Desk`):** Full-width Workstation & Desk Edge bar (4px Teal stripe, local IP:port + `Copy IP`, instant `Left / Right / Top / Bottom` return-edge toggles) above an asymmetric 58/42 split: Nearby & Active PCs on the left, Direct Connect + Wi-Fi P2P + Cursor Speed summary on the right.
- **Media Policy:** Native Slint vector shapes, procedurally generated Teal/Gold RGBA tray icons, and live DWM window thumbnails only.

---

## 5. Component & Interactive State Standards

Every screen cleanly handles all **6 UI states**:
- `default` — scannable workstation bar, 2-column LAN cards, device directory, pointer presets (`75–200%` + typed `25–400%`), diagnostics
- `loading` — clear `LINKING...` P2P switch state and connection banners
- `empty` — helpful guidance cards on empty Nearby PCs, Paired Devices, Filter results, and Alt+Tab window list
- `error` — inline validation & daemon error banners in `Theme.danger-soft` preserving user input
- `success` — confirmation toasts in `Theme.teal-soft`, live status pills, and footer telemetry
- `disabled / recovery` — `OFFLINE` / `UNSUPPORTED` P2P labels, Windows Firewall `Network Settings` recovery action, and isolated `Disconnect` / `Panic Reclaim` buttons

---

## 6. Verification & Accessibility Policy

- Light mode inks (`#112226`, `#3E565C`, `#156D77` `Theme.teal-ink` >= `5.8:1` on `#FFFFFF` / `#F3F7F7`) and dark mode inks (`#FFFFFF`, `#9EC5CC` on `#112226`, `#112226` on `#C9A05A` gold = `7.6:1` contrast) maintain `>= 4.5:1` WCAG AA legibility across Windows 11 HiDPI (`150%`) displays.
- Native `Enter` submit works on both peer IP connection and manual cursor speed inputs.

---

## 7. Project Anti-Slop Guardrails

- Zero blue TeamViewer clones, zero purple-pink AI gradients, zero fake numbered `01 / 02` eyebrows, zero heavy stacked drop shadows.

---

## 8. Research & Decision Log

| Date | Source / Benchmark | Key Takeaway Applied |
| --- | --- | --- |
| `2026-12-14` | User signature Teal & Gold tokens + `yest-ui-blueprint` + `ui-ux-pro-max-skill` rules | Replaced Cobalt/TeamViewer sidebar with Deep Abyssal Teal (`#112226`) top command header + Burnished Gold (`#C9A05A`) rule/CTAs + `#1F8A96` interactive Teal accents, added `icons.slint` vector icon family replacing all letter badges, added pointer cursors and `#156D77` WCAG AA teal text ink |
