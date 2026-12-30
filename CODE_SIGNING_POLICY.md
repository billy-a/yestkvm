# Code Signing Policy (`yestkvm`)

This document describes the build provenance and code-signing policy for `yestkvm`, structured to meet the requirements of the **SignPath Foundation** free code signing program for open-source projects.

## Project Eligibility & Licensing

- **License**: `yestkvm` is licensed purely under **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)** with zero proprietary components and no commercial dual-licensing.
- **UI Stack Compliance**: The `kvm-ui` crate uses Slint strictly under its open-source **GPL-3.0** license (never Slint Royalty-Free 2.0).
- **Privacy Compliance**: As documented in [`PRIVACY.md`](./PRIVACY.md), `yestkvm` operates 100% locally on the user's LAN with explicit 6-digit TOFU pairing, zero telemetry, and clean uninstallation.

## Build Provenance & Reproducibility

1. All official release binaries (installer `setup.exe`, portable `.zip`) are compiled exclusively on public **GitHub Actions** runners (`windows-latest` targeting `x86_64-pc-windows-msvc`) directly from tagged commits on `main`.
2. Every release publishes a `SHA256SUMS.txt` checksum manifest alongside the build artifacts and links to the public GitHub Actions workflow run. From 1.0.0 on, the workflow also creates a GitHub build attestation for every file (`gh attestation verify <file> -R billy-a/yestkvm`).
3. Windows PE version resources embedded via `winresource` maintain consistent `ProductName` (`yestkvm`) and `ProductVersion` attributes matching the tagged crate version across all artifacts.

## Signing Workflow & Approver Policy

- **Pre-Signing ($0 Launch Phase)**: Prior to SignPath Foundation onboarding, releases are unsigned and accompanied by transparent Windows SmartScreen guidance, `SHA256SUMS.txt` verification hashes, and CI build logs. Windows `uiAccess="true"` / `NT AUTHORITY\SYSTEM` service installation is intentionally deferred until EV code signing is active.
- **In-App Updates**: From 1.1.0 on, the installed app can download and start the installer of a newer release when the user asks for it. It only does so if `SHA256SUMS.txt` has a valid ECDSA P-256 signature (`SHA256SUMS.txt.sig`) and the installer matches its hash there. The private key stays on the maintainer's PC and is not on GitHub.
- **SignPath Foundation EV Authenticode (Phase 1.5)**:
  - Free code signing will be provided by SignPath.io, certificate by SignPath Foundation.
  - Signing requests will be submitted solely by the official release GitHub Actions workflow via `signpath/github-action-submit-signing-request`.
  - Every release signing request requires **manual approval by a project maintainer** in the SignPath.io portal before signed binaries are published.
  - Team roles: Maintainers act as Approvers; the GitHub Actions release workflow acts as the sole Submitter.
