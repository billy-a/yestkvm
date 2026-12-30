# Limitations

What Yest KVM 1.0 can't do, or only does under conditions. [Feature status](FEATURE_STATUS.md) says how each feature was tested.

## Windows itself

- Ctrl+Alt+Del, the lock screen and administrator (UAC) prompts can't be controlled from the other PC. The mouse comes back when one shows up. Use that PC's own keyboard, then cross over again.
- A PC that is asleep can't be reached until you wake it. Settings > Keep the other PCs awake prevents that while you use one of them. It doesn't stop a screen saver.
- Wake works for a PC on a cable whose network adapter may wake it (Device Manager > the adapter > Power Management). Waking one that is shut down depends on its BIOS or UEFI settings, and Fast Startup often prevents it. Yest KVM can only connect once someone has signed in there and it is running.
- Windows of programs that run as administrator, such as Task Manager, ignore the other PC's mouse and keyboard until you turn on Settings > Run as administrator on the PC where they run.
- Windows 10 and 11, 64-bit Intel and AMD only. On the N editions, install Microsoft's Media Feature Pack first.
- There is no macOS or Linux version.

## Installing and updating

- The files are not code-signed, so SmartScreen warns the first time.
- Updates need your click on every PC. The settings and paired PCs stay. While one restarts, the other PC loses the connection for a moment.
- Only a copy from the installer (1.1.0 or later) can update itself. With the zip or Scoop, Yest KVM tells you about a new version and you download it.
- Use the same version on all PCs. New pairing needs 1.0 or later on both. A beta that is already paired can still connect.
- It starts with Windows only after you turn that on in Settings > Startup and updates. It opens after you sign in, not on the sign-in screen. With Run as administrator on, Windows asks on that PC each time and Yest KVM waits for the answer.
- Uninstalling leaves the settings in `%LOCALAPPDATA%\yestkvm`, the keys in Credential Manager and any drivers you installed. Remove the drivers in Settings first. [Privacy](../PRIVACY.md) explains the rest.

## Network

- The PCs have to reach each other directly on TCP 24800 and on UDP. There is no relay, so it doesn't work over the internet without a VPN.
- The first time, Windows asks whether Yest KVM may use the network. Allow it for private networks, which needs an administrator. Otherwise the other PC can't connect to this one. Yest KVM then shows a warning in its window, with an Allow button.
- PCs connect over IPv4 only.
- Networks that keep devices apart, such as guest Wi-Fi, block it. On a network that Windows calls Public, the firewall usually blocks it too.
- PCs in different subnets don't find each other by themselves. Type the IP address.
- Over Wi-Fi the cursor can stutter when the network is busy. A cable is better.
- Direct Wi-Fi needs an adapter that supports Wi-Fi Direct on both PCs, and Mobile hotspot has to be off. It works best when the Wi-Fi of one PC is not connected to a network, for example because that PC is on a cable. When both are on Wi-Fi, the PCs have to find each other with a Wi-Fi Direct search, which some cards can't do.
- While direct Wi-Fi is on, the card that is also on your own network does two jobs, so the internet of that PC can get slower. It doesn't make a connection over a good cable faster.

## Mouse, keyboard and screens

- Up to four other PCs, one at each edge of the screen.
- Settings links one edge on the first monitor. With several monitors you can't choose which of them faces the other PC.
- The cursor doesn't cross while a mouse button is held, so that a drag doesn't end on the wrong PC. Dragging a window to use it on the other PC is the exception.
- The other PC uses its own keyboard layout and input method.
- Games that take over the mouse can keep the cursor from crossing. Set a shortcut to switch PCs in Settings for that.

## Clipboard and files

- Text and images up to 8 MB.
- Files can't be dragged to the other PC. Copy and paste them.
- Files are copied while you paste them, so the first PC has to stay on and connected. About 10 MB/s.
- Up to 10,000 files and folders at once, with paths of up to 259 characters.
- Pasting works in Explorer and in programs that accept files from the clipboard. Some programs only accept files that are already on the disk.
- Files copied on one PC can't be pasted on a PC that it only reaches through another one.
- Formatted text arrives as plain text.

## Streaming windows

- Off by default, and with one PC at a time. The same goes for Alt+Tab over both PCs and for direct Wi-Fi.
- What you see is a video of the window. The program keeps running on the first PC and closes with it.
- To take a window off the first screen, the free Virtual Display Driver is needed. Settings installs it.
- When the first window goes to the other PC, the mouse can stop for two to three seconds. Windows turns on the virtual monitor then and holds up every program. The next windows don't have that.
- At most four windows at once. Windows of administrator programs can't be moved.
- Menus that reach outside the window are cut off, and need Windows 11 24H2 to show up at all.
- Both PCs share one cursor and one active window while you use a streamed program.
- Programs that block screenshots, such as some video services, show black.
- HEVC needs a graphics card that can do it in both PCs, and Microsoft's HEVC Video Extensions on the PC that shows the window. Many PCs come with them. Without either, windows are sent as H.264.

## Sound, microphone and gamepads

- Sound needs Windows 10 2004 or later on the PC that plays it, and is about 60 ms behind.
- The microphone needs [VB-CABLE](https://vb-audio.com/Cable/) on the receiving PC, and gamepads need [ViGEmBus](https://github.com/nefarius/ViGEmBus). Settings installs both. ViGEmBus is no longer developed.
- Only gamepads that work like an Xbox one (XInput), up to four, without vibration.
- Other USB devices can't be shared.

## Not tested much yet

These work in automated tests and partly on real PCs, but have had little use: three or more PCs at once, installing and removing the drivers on different PCs, the microphone and gamepads between two PCs, and reconnecting after sleep. Please [open an issue](https://github.com/billy-a/yestkvm/issues) if one of them fails for you.

## Security

A paired PC has full control over the other. [Security](../SECURITY.md) explains what is protected and what is not.
