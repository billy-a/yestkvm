#!/usr/bin/env bash
# Writes the version and checksums of a published release into the Scoop and WinGet manifests:
# scripts/update-packaging.sh 1.0.0
set -euo pipefail
ver="$1"
cd "$(dirname "$0")/.."
sums="$(gh release download "v$ver" -R billy-a/yestkvm -p SHA256SUMS.txt -O -)"
hash_of() {
  awk -v name="yestkvm-$ver-windows-x86_64$1" '$2 == name { print $1 }' <<< "$sums" | grep -E '^[0-9a-f]{64}$'
}
zip="$(hash_of .zip)"
setup="$(hash_of -setup.exe)"
date="$(gh release view "v$ver" -R billy-a/yestkvm --json publishedAt -q '.publishedAt[:10]')"

sed -i -E \
  -e "s/^(  \"version\": )\"[^\"]*\"/\1\"$ver\"/" \
  -e "s#download/v[0-9][^/]*/yestkvm-[0-9].*-windows-x86_64\.zip#download/v$ver/yestkvm-$ver-windows-x86_64.zip#" \
  -e "s/^( *\"hash\": )\"[^\"]*\"/\1\"$zip\"/" \
  packaging/scoop/yestkvm.json
sed -i -E \
  -e "s/^(PackageVersion: ).*/\1$ver/" \
  -e "s#download/v[^/]*/yestkvm-.*\.exe#download/v$ver/yestkvm-$ver-windows-x86_64-setup.exe#" \
  -e "s/^( *InstallerSha256: ).*/\1${setup^^}/" \
  -e "s/^(ReleaseDate: ).*/\1$date/" \
  -e "s#releases/tag/v.*#releases/tag/v$ver#" \
  packaging/winget/*.yaml
git diff --stat packaging
