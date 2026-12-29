# Roadmap

What may come after 1.0, in no fixed order and without dates. [Feature status](FEATURE_STATUS.md) says what is there now, and [Limitations](LIMITATIONS.md) what is missing.

## Next

- Signed releases through SignPath Foundation, so that SmartScreen stops warning. See the [checklist](SIGNPATH_CHECKLIST.md).
- Yest KVM in the public WinGet repository.
- Choosing which monitor faces the other PC, and more than one edge per PC.
- An option to start with Windows.

## After signing

These need trust in the file first, so they stay off until releases are signed.

- An updater that checks the signature.
- `uiAccess="true"`, so that administrator windows work without running everything as administrator.
- An optional service for the lock screen and administrator prompts. Windows only lets a service with system rights type there, so a mistake in it gives any program on the PC those rights (Deskflow had one, CVE-2026-41477). It has to be small, separate from the rest, and only take orders from a signed Yest KVM. Until then the mouse goes back to its own PC when a lock screen or prompt shows up.

## Later

- macOS. The shared logic exists and has tests, but input capture and control are stubs.

## Rules that stay

1. Nothing slow in the keyboard hook: no network, no locks, no large allocations, no logging. Windows silently removes a hook that takes too long.
2. Raw Input only for mice. With a keyboard registered, the hook stops working while a window of the same process has the focus.
3. Never call `SendMessageW(WM_GETICON)` without a timeout. One frozen program would freeze the daemon.
4. No secrets in settings files.
5. Icons, clipboard and files are sent in pieces, after focus requests and keys.
