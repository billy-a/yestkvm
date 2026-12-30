#!/usr/bin/env bash
# Checks the files of a draft release and adds the signature that Yest KVM asks for before it
# updates itself: scripts/sign-release.sh 1.1.0
# Needs the release key on this PC, see docs/RELEASE_GUIDE.md.
set -euo pipefail
ver="$1"
repo=billy-a/yestkvm
cd "$(dirname "$0")/.."
folder="target/release-$ver"
rm -rf "$folder"
mkdir -p "$folder"
gh release download "v$ver" -R "$repo" -D "$folder"
(
  cd "$folder"
  sha256sum -c SHA256SUMS.txt
  for file in yestkvm-*; do
    grep -q -F "$file" SHA256SUMS.txt || { echo "$file is not in SHA256SUMS.txt" >&2; exit 1; }
    # Only files that the release workflow built from this tag.
    gh attestation verify "$file" -R "$repo" --source-ref "refs/tags/v$ver" \
      --signer-workflow "$repo/.github/workflows/release.yml"
  done
)
cargo run -q --locked -p kvm-update --example sign_release -- sign "$folder/SHA256SUMS.txt"
gh release upload "v$ver" -R "$repo" "$folder/SHA256SUMS.txt.sig" --clobber
