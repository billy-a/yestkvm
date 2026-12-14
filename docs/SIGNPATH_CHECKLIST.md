# SignPath Foundation Readiness Checklist (`yestkvm`)

Free code signing via [SignPath Foundation](https://signpath.org/) requires clear open-source governance, build provenance, and strict privacy compliance. This checklist tracks `yestkvm`'s pre-application and Phase 1.5 onboarding items.

## Pre-Application Requirements (Verified Present)

- [x] Pure OSI-approved copyleft license (`GPL-3.0-or-later`) in [`LICENSE`](../LICENSE), with Slint strictly under GPLv3 (no Royalty-Free 2.0 dependency).
- [x] Zero telemetry, zero analytics, zero cloud account/relay in [`PRIVACY.md`](../PRIVACY.md).
- [x] Documented signing & manual approver policy in [`CODE_SIGNING_POLICY.md`](../CODE_SIGNING_POLICY.md).
- [x] Reproducible public GitHub Actions builds in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) and [`.github/workflows/release.yml`](../.github/workflows/release.yml).
- [x] Consistent Windows PE version resources via `winresource` (`yestkvm-daemon.exe`, `yestkvm-ui.exe`, `yestkvm-cli.exe`).
- [x] Clean per-user WiX v4 MSI installer ([`packaging/wix/yestkvm.wxs`](../packaging/wix/yestkvm.wxs)) without `ServiceInstall` or `uiAccess="true"` pre-signing.
- [x] `SHA256SUMS.txt` published for every release artifact.

## Post-Launch SignPath Application Steps (Phase 1.5)

1. Verify public repository traction (active releases, reproducible tag builds, visible README/LICENSE/PRIVACY links).
2. Submit application to [SignPath Foundation](https://signpath.org/projects/submit) linking [`CODE_SIGNING_POLICY.md`](../CODE_SIGNING_POLICY.md) and public release CI logs.
3. Configure SignPath Organization with two distinct roles:
   - **Submitter**: GitHub Actions release workflow (`signpath/github-action-submit-signing-request`) triggered only on protected `v*` tags.
   - **Approvers**: Human maintainers manually approving each release artifact hash.
4. Once EV Authenticode signing is active, unlock Phase 1.5 opt-in features:
   - Windows `uiAccess="true"` manifest in Program Files install for full UIPI Admin window focus control.
   - Optional `NT AUTHORITY\SYSTEM` service with quoted binary paths and strictly local ACL-restricted config.
   - Verified Ed25519 / Authenticode-checked in-app auto-updater.
