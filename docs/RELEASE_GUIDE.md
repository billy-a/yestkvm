# yestkvm Release & Distribution Guide (`$0` Public Pipeline)

`yestkvm` uses automated **GitHub Actions** ([`.github/workflows/release.yml`](../.github/workflows/release.yml)) on `$0` open-source infrastructure with zero self-hosted runners.

## Cutting a Release

1. Ensure the workspace passes formatting, clippy (`-D warnings`), and all tests locally:
   ```powershell
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo build --release --workspace
   ```
2. Bump crate/package versions consistently across:
   - [`Cargo.toml`](../Cargo.toml) (`workspace.package.version`)
   - [`packaging/scoop/yestkvm.json`](../packaging/scoop/yestkvm.json)
   - [`packaging/winget/yestkvm.yaml`](../packaging/winget/yestkvm.yaml), [`yestkvm.installer.yaml`](../packaging/winget/yestkvm.installer.yaml), [`yestkvm.locale.en-US.yaml`](../packaging/winget/yestkvm.locale.en-US.yaml)
   - [`packaging/macos/Info.plist`](../packaging/macos/Info.plist) and [`packaging/homebrew/yestkvm.rb`](../packaging/homebrew/yestkvm.rb)
3. Add a section for the version to [`CHANGELOG.md`](../CHANGELOG.md). It becomes the release notes; preview them with `bash scripts/release-notes.sh 0.1.0`.
4. Tag and push to `main`:
   ```sh
   git tag -a v0.1.0 -m "Release v0.1.0"
   git push origin main --tags
   ```
   A tag with a suffix, such as `v0.1.0-beta.1`, is published as a pre-release. Leave the package manifests on the last stable version.
5. Once GitHub Actions finishes:
   - Inspect generated `SHA256SUMS.txt` on the GitHub Release page.
   - Replace `REPLACE_WITH_RELEASE_SHA256` placeholders in Scoop / WinGet / Homebrew manifests with the exact hashes from `SHA256SUMS.txt`.

## macOS builds

CI and releases only build Windows for now, because GitHub often has no free macOS runner and the whole release then fails. To build macOS again, set the repository variable: `gh variable set BUILD_MACOS --body true`.

## User Verification (`Pre-SignPath` / `Pre-Notarization`)

### Windows
- Verify `.zip` or per-user `.msi` checksum:
  ```powershell
  Get-FileHash yestkvm-0.1.0-windows-x86_64.msi -Algorithm SHA256
  ```
- SmartScreen may display *"Unknown publisher"* until SignPath Foundation EV Authenticode signing is enabled in Phase 1.5; confirm the hash matches `SHA256SUMS.txt` and inspect the linked GitHub Actions log before clicking **More info -> Run anyway**.

### macOS (Phase 2 Preview Bundle)
- Install `yestkvm.app` (via Homebrew Cask or `.tar.gz`), then clear macOS Gatekeeper quarantine once:
  ```sh
  xattr -cr /Applications/yestkvm.app
  ```
- Grant **Accessibility** and **Input Monitoring** under *System Settings -> Privacy & Security*. Screen Recording permission is **not** required.
