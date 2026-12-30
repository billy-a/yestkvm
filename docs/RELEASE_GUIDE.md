# Release guide

[`release.yml`](../.github/workflows/release.yml) builds a tag on GitHub, tests it, and leaves a draft release. Publishing the draft is done by hand.

## Making a release

1. Set the version in [`Cargo.toml`](../Cargo.toml) (`workspace.package.version`) and run `cargo check` so that `Cargo.lock` follows.
2. Add a section for the version to [`CHANGELOG.md`](../CHANGELOG.md). It becomes the release notes. Preview them with `bash scripts/release-notes.sh 1.0.0`.
3. Go through the two-PC checklist in [Feature status](FEATURE_STATUS.md) with a local build.
4. Run what CI runs:
   ```powershell
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo test --workspace --locked
   cargo audit
   ```
5. Push `main` and wait for CI. If it doesn't start by itself, run `gh workflow run ci.yml`.
6. Tag that commit and push the tag:
   ```sh
   git tag -a v1.0.0 -m "Yest KVM 1.0.0"
   git push origin v1.0.0
   ```
   If the release workflow doesn't start by itself, run `gh workflow run release.yml --ref v1.0.0`.

The workflow stops if the tag, `Cargo.toml` and the changelog don't agree, if a test fails, if the exe needs the Visual C++ runtime, or if the installer doesn't install and uninstall.

## Publishing the draft

1. Run `bash scripts/sign-release.sh 1.1.0`. It downloads the files into `target/release-1.1.0`, compares them with `SHA256SUMS.txt`, checks that the workflow built them from the tag, and adds `SHA256SUMS.txt.sig` to the draft. Without that file no installed copy offers the version.
2. Install the `setup.exe` on a PC and start it.
3. Publish: `gh release edit v1.0.0 --draft=false --latest`. Leave out `--latest` for a version with a suffix such as `-beta.1`; the workflow marks those as a pre-release.

With immutable releases turned on in the repository settings, the files and the tag can't be changed after this, and the name of a deleted tag can't be used again. A mistake is fixed with a new version.

## The release key

Installed copies only accept an update that is signed with this key, so somebody who gets into the GitHub account can't send one. The public half is `PUBLIC_KEY` in [`kvm-update`](../crates/kvm-update/src/lib.rs). The private half is in the Credential Manager of the PC that signs releases, as "Yest KVM release key", and nowhere on GitHub.

Keep a copy away from that PC. If the key is lost, everybody has to install the next version by hand:

```sh
cargo run -p kvm-update --example sign_release -- back-up <file>
cargo run -p kvm-update --example sign_release -- restore <file>
```

Write the file outside of this repository, git doesn't ignore it. Whoever has it can sign updates. If it gets into other hands, make a new key with `new-key`, put its public half in `PUBLIC_KEY`, and release a version that people install by hand.

## Trying an update before it is published

Put the `setup.exe` of a higher version into a folder, write the list and sign it:

```sh
sha256sum yestkvm-*-setup.exe > SHA256SUMS.txt
cargo run -p kvm-update --example sign_release -- sign SHA256SUMS.txt
```

Then set the environment variable `YESTKVM_UPDATE_FOLDER` to that folder, start an installed copy of the lower version and click Settings > Startup and updates > Check now. Once the folder is gone, that copy looks on GitHub again.

## After publishing

Run `bash scripts/update-packaging.sh 1.0.0` and commit the result. It writes the version, the checksums and the release date into the Scoop and WinGet manifests. Leave the manifests on the last stable version for a pre-release.

For WinGet, test the manifest with `winget validate --manifest packaging/winget`, then put the three files in `manifests/b/billy-a/YestKVM/<version>/` of a fork of [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs) and open a pull request, one version each. The title is `New package: billy-a.YestKVM version 1.1.0` the first time and `Update: billy-a.YestKVM to 1.1.1` after that. Its template names the manifest schema to use.

## macOS

CI and releases only build Windows for now, because GitHub often has no free macOS runner and the whole release then fails. To build macOS again: `gh variable set BUILD_MACOS --body true`.
