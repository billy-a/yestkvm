<p align="center">
  <img src="crates/kvm-ui/assets/yest-logo-light.png" width="96" alt="Yest KVM logo">
</p>

<h1 align="center">Yest KVM</h1>

<p align="center">
  <strong>One mouse, one keyboard and one Alt+Tab for the Windows PCs on your desk.</strong><br>
  Move the cursor past the edge of the screen, or Alt+Tab to a window of the other PC, and you are there.
</p>

<p align="center">
  <a href="https://github.com/billy-a/yestkvm/releases">Download</a> ·
  <a href="#setup">Setup</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="docs/LIMITATIONS.md">Limitations</a> ·
  <a href="SECURITY.md">Security</a> ·
  <a href="PRIVACY.md">Privacy</a>
</p>

<p align="center">
  <a href="https://github.com/billy-a/yestkvm/actions/workflows/ci.yml"><img src="https://github.com/billy-a/yestkvm/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/billy-a/yestkvm/releases"><img src="https://img.shields.io/github/v/release/billy-a/yestkvm" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="GPL-3.0-or-later"></a>
  <a href="https://github.com/sponsors/billy-a"><img src="https://img.shields.io/badge/Sponsor-billy--a-EA4AAA?logo=githubsponsors&logoColor=white" alt="Sponsor on GitHub"></a>
</p>

<p align="center">
  <img src="docs/media/yestkvm-demo.gif" width="860" alt="Animation: two PCs show the same pairing code, the cursor crosses from one screen to the other, Alt+Tab lists the windows of both and goes to the one picked, text and a file are pasted on the second PC, a window is used from there, and sound, microphone and gamepad are shared.">
</p>

<p align="center"><sub>An animation of how it works, with the real Yest KVM window. <a href="docs/media/yestkvm-demo.mp4">Sharper version (MP4)</a></sub></p>

If you have two PCs on your desk, you do not need two keyboards. Yest KVM lets one mouse and keyboard control both, and up to four other PCs if you have more. It is free and open source, there is no account and no cloud server, and traffic between the PCs is encrypted.

It is also very light: a download of 7 to 8 MB and a single exe of about 17 MB. Task Manager shows about 40 MB of memory and 1 to 2% of the processor on a laptop while one of its apps is used on the other PC, and less when nothing is. There is no browser engine inside and no background service, and settings and logs stay under 5 MB.

Alt+Tab can list the windows of both PCs, each with a preview and the name of its PC. Pick one on the other PC and the mouse and keyboard go there with you. It is off at first, because it replaces the Alt+Tab of Windows. Turn it on in Settings.

Copy text or an image on one PC and you can paste it on the other. Files and folders work too, in Explorer and in apps that accept files from the clipboard. You can also hear the other PC on this one, and share your microphone and gamepad with it. Those two need a free driver on the other PC, VB-CABLE or ViGEmBus. Settings there has a button to install or remove each. Until then the switch to share stays off and says which PC is missing what.

You can also drag a window to the screen edge and use it on the other PC while it keeps running on the first, or pick an app of the other PC from a list and open it here. This is off by default too.

> For Windows 10 and 11 only. Read the [limitations](docs/LIMITATIONS.md) before you rely on it. [Feature status](docs/FEATURE_STATUS.md) says how each part was tested, and which parts have had little use so far.

## Setup

You need Yest KVM on both PCs, in the same version. Get it from [Releases](https://github.com/billy-a/yestkvm/releases): either the installer (`setup.exe`, no administrator rights needed), or the zip if you would rather just run `yestkvm.exe` from a folder. It is a single file and needs nothing next to it.

1. Open Yest KVM on both PCs. A settings window opens and an icon appears in the tray. If Windows asks about the network, allow it for private networks.
2. On one PC, click Connect next to the other PC. If it is not listed, type its IP address.
3. Both PCs show a 6-digit code. If the codes are the same, click Codes match on both. A paired PC can control the other one, so only do this with PCs you trust.
4. Pick the screen edge that faces the other PC: left, right, top or bottom.
5. More PCs? Connect them the same way and give each its own edge.

Now push the cursor past that edge. If it ever gets stuck on the wrong side, press `Ctrl+Alt+Backspace` or tap `Scroll Lock` twice and you have your mouse back.

The files are not code-signed yet, so Windows SmartScreen will warn you the first time. [Security](SECURITY.md#checking-a-download) shows how to check that a download was built from this repository.

When there is a new version, Yest KVM says so in its window and in a notification. Click Update and restart, on every PC. With the zip or Scoop you download it yourself. Settings > Startup and updates turns the daily check off, and can start Yest KVM when you sign in to Windows.

## Command line

You do not need any of this for normal use.

```powershell
yestkvm                 # tray icon and settings window
yestkvm --tray          # start in the tray only
yestkvm --check         # quick self test
yestkvm diag            # connection, network profile and firewall of the running app

yestkvm status
yestkvm config
yestkvm monitors
yestkvm peers
yestkvm connect 192.168.1.50
yestkvm disconnect
yestkvm clipboard on
yestkvm set             # list the options you can change, such as shortcuts and sound
yestkvm windows code    # search open windows for "code"
yestkvm wake OFFICE     # wake a paired PC over the network
yestkvm unpair <peer-hex-prefix>

# Without the settings window
yestkvm --daemon --listen 24800 --udp-port 24801 --pair
yestkvm --daemon --connect 192.168.1.50:24800 --pair
```

## Building it yourself

With Visual Studio Build Tools (Desktop development with C++, plus the Windows 10 or 11 SDK):

```powershell
cargo test --workspace
cargo build --release --workspace
```

No Visual Studio? The `x86_64-pc-windows-gnu` target works too and needs no administrator rights. It does need a portable MinGW-w64 for `dlltool.exe` and `as.exe`:

```powershell
winget install --id BrechtSanders.WinLibs.POSIX.MSVCRT --exact
```

Before sending a change, run what CI runs:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

[How it works inside](docs/ARCHITECTURE.md) explains the network protocol, the input path and what each crate does.

## Releases

GitHub Actions builds every release from this repository ([`release.yml`](.github/workflows/release.yml)). Each one has a zip, an installer that needs no administrator rights, and their checksums. With [Scoop](https://scoop.sh/) you can install it from the manifest here:

```powershell
scoop install https://raw.githubusercontent.com/billy-a/yestkvm/main/packaging/scoop/yestkvm.json
```

An update is only installed when you ask for it, and only if its signature fits a key that is not on GitHub. Yest KVM does not run as a system service. That stays off until the files are signed through SignPath Foundation. The plan is in the [code signing policy](CODE_SIGNING_POLICY.md) and the [SignPath checklist](docs/SIGNPATH_CHECKLIST.md), and the [release guide](docs/RELEASE_GUIDE.md) covers how a release is made.

## Contributors

Made by [Billy](https://github.com/billy-a). Bug reports and pull requests are welcome. If something breaks between two PCs, please mention the version and Windows build on each. For security problems, see [Security](SECURITY.md).

## License

[GPL-3.0-or-later](LICENSE).
