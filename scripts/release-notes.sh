#!/usr/bin/env bash
# Prints the GitHub release notes for a version: scripts/release-notes.sh 0.1.0-beta.2
set -euo pipefail
ver="$1"
cd "$(dirname "$0")/.."
changes="$(tr -d '\r' < CHANGELOG.md | awk -v head="## [$ver]" '$0 == head { on = 1; next } /^## / { on = 0 } on')"
if [ -z "${changes//[[:space:]]/}" ]; then
  echo "CHANGELOG.md has no section for $ver" >&2
  exit 1
fi
macos="there is no macOS build in this release."
if compgen -G "release-files/*macos*" > /dev/null; then
  macos="the \`macos-arm64\` file is a preview for developers. It cannot share a keyboard or mouse yet."
fi
cat <<NOTES
**Install:** download \`yestkvm-$ver-windows-x86_64.msi\` below and run it on both PCs (no admin needed). A portable zip is attached too. Not code-signed yet, so SmartScreen will warn: *More info > Run anyway*.

**macOS:** $macos
$changes

---
Check a download with \`Get-FileHash <file>\` against \`SHA256SUMS.txt\`, or with \`gh attestation verify <file> -R billy-a/yestkvm\`. Everything here is built from this repository by [GitHub Actions](https://github.com/billy-a/yestkvm/actions/workflows/release.yml).
NOTES
