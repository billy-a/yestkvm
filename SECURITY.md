# Security

## Reporting a problem

Please don't open a public issue for a security problem. Use [Report a vulnerability](https://github.com/billy-a/yestkvm/security/advisories/new) on GitHub, which only the maintainer can read. Include the version, the Windows build and the steps to reproduce it.

This is a hobby project of one person, so there is no guaranteed response time and no bounty. Fixes go into the newest version. Older versions don't get updates.

## What to know before you use it

A paired PC can do everything the mouse and keyboard can do on yours, and it receives what you copy. Only pair PCs that you trust as much as your own.

Pairing shows the same 6-digit code on both PCs, and both have to click Codes match. If the codes differ, click Cancel: somebody may be between the two PCs. The code is made from both PCs' keys and from random numbers that each PC commits to before it sees the other's, so a matching code can't be prepared in advance. After pairing, the PCs know each other's key and don't ask again. The Devices tab removes a PC you no longer trust.

`yestkvm --daemon --pair` accepts the first new PC without asking. Use it only on a network where nobody else can connect.

## How it is protected

- Everything between the PCs is encrypted: Noise (X25519, ChaCha20-Poly1305) for the connection, and keys taken from it for mouse packets and video. Changed and repeated packets are dropped.
- The private key and the keys of paired PCs are in Windows Credential Manager.
- An unpaired PC only gets as far as the pairing question.
- Only files that the user copied can be read by the other PC, and it can't choose a path.
- Text that a password manager marks as private is kept out of the clipboard history and cloud clipboard of the other PC.
- Drivers are downloaded only after a click on Install. VB-CABLE and ViGEmBus must match a SHA-256 that is built into Yest KVM. The virtual monitor driver comes from WinGet.
- There is no telemetry, account or server.

## What it does not protect against

- Malware that runs under your own Windows account. It can read the same keys and clipboard as you.
- Someone on your network who wants to stop you from connecting. They can't read or control anything, but they can keep the port busy.
- Being seen on the network. Yest KVM announces the PC name and a device ID so that your other PC can find it.

More in [Limitations](docs/LIMITATIONS.md) and [Privacy](PRIVACY.md).

## Checking a download

The files are not code-signed yet. Each release has a `SHA256SUMS.txt`, and from 1.0.0 on GitHub also keeps a signed record that the file was built from this repository:

```powershell
Get-FileHash .\yestkvm-1.1.0-windows-x86_64-setup.exe
gh attestation verify .\yestkvm-1.1.0-windows-x86_64-setup.exe -R billy-a/yestkvm
```
