# Privacy

Yest KVM works between your own PCs, over your own network. There is no account, no server and no telemetry. Nothing about you or how you use it is sent to the developer or to anybody else. The only contact with the internet is listed under [What it downloads](#what-it-downloads).

## What goes to a paired PC

Nothing below is sent to a PC until both sides have confirmed the pairing code. After that everything between them is encrypted.

- Mouse movement, clicks and keys, while you use that PC.
- Text and images you copy, unless you turn the shared clipboard off or limit it in Settings. With several PCs connected, all of them get it. Text that a password manager marks as private is sent too, so that you can paste it there, but it stays out of that PC's clipboard history and is removed there when the password manager clears it.
- Names of files you copy. The files are only read when they are pasted on the other PC.
- Titles and icons of open windows and the layout of your screens. The shared Alt+Tab and the streaming list use them.
- The picture of a window or screen, only while you stream it.
- The sound of this PC, only while the user of the other PC has turned on hearing it.
- Your microphone and gamepads, only after you turn them on at the PC they are plugged into. The microphone goes to every connected PC that has the driver.

Sound, video and the microphone are never stored.

## What others on your network can see

Yest KVM announces the name of the PC, its address and a device ID, so that your other PC can find it. Nobody can control the PC or read anything else with that.

## What it downloads

- Once a day it asks github.com which version of Yest KVM is the latest. The request says nothing about you or your PC. Turn it off in Settings > Startup and updates.
- A new version from github.com, only when you click Update and restart.
- Drivers, only when you click Install: the virtual display driver through Windows Package Manager (WinGet), VB-CABLE from vb-audio.com and ViGEmBus from github.com.

Those sites see your IP address, as with any download.

## What is stored on your PC

- Settings, and the names and addresses of paired PCs, in `%LOCALAPPDATA%\yestkvm`.
- With Start with Windows turned on, an entry in the list of programs that Windows opens after you sign in.
- The private key of this PC and the public keys of paired PCs, in Windows Credential Manager.
- A log of what Yest KVM did, in `%LOCALAPPDATA%\yestkvm\logs`: when it connected, when the mouse went to another PC and where, and what went wrong. It has names and addresses of your PCs and names of apps, but no keys you typed, no clipboard contents and no window titles. It keeps the last few megabytes and is never sent anywhere.

Diagnostics shows recent events and counts. It never contains keys you typed or clipboard contents either, and it is gone when you close Yest KVM.

## Which Windows features it uses

A program that shares a keyboard has to see every key, so it is fair to ask how. Yest KVM uses a low-level keyboard and mouse hook and Raw Input to notice your input, and `SendInput` to repeat it on the other PC. It reads window titles and icons with `EnumWindows`, and streams windows with Windows Graphics Capture. Input that stays on this PC is not stored or sent.

## Removing it

1. Remove the drivers you installed with it. Settings has an Uninstall button for each. With the portable version, also turn off Start with Windows there if you turned it on.
2. Quit Yest KVM from the tray icon.
3. Uninstall it in Windows Settings > Apps, or delete the folder of the portable version.
4. Delete `%LOCALAPPDATA%\yestkvm`, and the entries that start with `yestkvm:` in Credential Manager > Windows Credentials.
