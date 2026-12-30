# Changelog

Release notes are taken from the section that matches the tag, so add one before tagging.

## [Unreleased]

### Added
- Yest KVM tells you when there is a new version, in its window and once in a Windows notification. Click Update and
  restart and it installs it and opens again. It looks once a day; Settings > Startup and updates turns that off
  or looks right away. With the zip or Scoop you still download it yourself.
- An update is only installed if it was signed with the key of this project, which is not on GitHub.
- Settings > Start with Windows opens Yest KVM next to the clock after you sign in. It is off until you turn it on.

### Changed
- A new installer. It shows what it does, lets you pick the folder and a desktop shortcut, and opens Yest KVM at the
  end. The old one disappeared without a word. It replaces 1.0 and asks a running Yest KVM to quit by itself. From now
  on the file is a `setup.exe` instead of an `.msi`.

- Direct Wi-Fi has a new way to connect. The PC whose Wi-Fi is not in use, for example because it is on a cable, joins
  a network that the other one opens for the two of them. Nothing has to be found by a search any more. When both are
  on Wi-Fi it still searches, longer than before and in both directions. It needs this version on both PCs.

### Fixed
- Direct Wi-Fi leaves your connection alone until the new one has proven to work, says what it is trying and what went
  wrong, and can be cancelled on both PCs. When Windows Firewall would block it, it asks to open that network only.
- The mouse no longer stops for up to three seconds when the first window goes to the other PC on a laptop with two
  graphics cards. Yest KVM wakes the second card before Windows turns on the virtual monitor.
- Opening Yest KVM while it is already open shows its window, without a second icon and without asking for
  administrator rights again.
- Resizing the window of an app that runs on the other PC no longer holds up the mouse when that app is slow.

## [1.0.1]

### Fixed
- When its port is still in use at the start, for example by a copy that is just closing, Yest KVM opens it as soon as
  it is free. Before, no PC could connect until the next start.

## [1.0.0]

The first stable version. Use 1.0.0 on all PCs. A beta that is already paired still connects, but pairing needs 1.0.0
on both.

What it does:

- One mouse and keyboard for up to five Windows PCs. Move the cursor past the edge of the screen and you are on the
  next one.
- Alt+Tab over the windows of two PCs, with previews. Pick one and the mouse and keyboard go to its PC. Off until you
  turn it on.
- Copy text, images and files on one PC and paste them on the other.
- Hear the other PC on this one, and share your microphone and gamepads with it.
- Use a window of one PC on the other while it keeps running where it is. Off until you turn it on.
- Everything stays on your network and is encrypted. No account, no server, no telemetry.
- Very light: a download of 7 to 8 MB, one exe of about 17 MB, and about 40 MB of memory while an app is used on the
  other PC.

[Limitations](https://github.com/billy-a/yestkvm/blob/main/docs/LIMITATIONS.md) lists what it can't do.

### Security
- **Pairing asks on both PCs.** Before, only the PC that was connected to asked, so the one that clicked Connect could
  end up paired with a wrong PC. Both now show the code and wait for Codes match.
- The pairing code changes with every attempt. The old one came from two fixed keys, so someone on the same network
  could have searched for a key that gives the same code.
- Text that a password manager marks as private stays out of the clipboard history and cloud clipboard of the other PC,
  and is removed there when the password manager clears it.
- `--pair` accepts only the first new PC without asking, not every PC.
- A broken announcement on the network could close Yest KVM. It is ignored now, and connections that never finish their
  handshake are dropped after a few seconds.

### Added
- **App size.** Settings > Window & display streaming has a size for apps from the other PC: Auto, or 100% to 200%. Auto
  makes them as large as the other apps on your screen. It works right away, also for apps that are already open.
- When Windows Firewall blocks Yest KVM, for example because its question was clicked away, the window says so and has
  an Allow button. It asks for an administrator once and opens private networks only. `yestkvm diag` shows it too.
- The mouse stays off a PC where it would be stuck: one that is locked, shows an administrator prompt or has not
  answered for two seconds. It comes back by itself when that happens while it is there, and the window says why.
- **Sharper video (HEVC).** Apps from the other PC look better at the same bitrate when the graphics cards of both PCs
  can do HEVC, which matters most on a slow network. Yest KVM finds that out by itself and uses H.264 otherwise. It can
  be turned off in Settings > Window & display streaming.
- **Wake a PC.** A paired PC that is asleep has a Wake button on the first page, and there is `yestkvm wake <PC>`. That
  PC needs a cable and has to allow its network adapter to wake it. Connect to it once with this version first.
- **Keep the other PCs awake** (Settings, off until you turn it on). Connected PCs don't go to sleep while you use this
  one. A PC whose window you have open here, and your own PC while its mouse is on another one, stay awake without it.
- Yest KVM keeps a log on your PC, without keys, clipboard contents or window titles. Diagnostics > Open log folder shows
  it. It is never sent anywhere.

### Changed
- Balanced streams an app at its own size instead of 1080p at most, so text stays sharp on a larger screen.
- The installer adds one "Yest KVM" entry with an icon to the Start menu instead of two entries.
- Streaming keeps up on a slow network. The bitrate you pick is the most it uses: it goes down when the network can't
  take it and up again when it can, and old frames are skipped instead of queued.
- A file that changed after you copied it, such as a log that is still being written, is pasted as it is now. Before,
  the paste stopped with a network error.

### Removed
- Dragging files to the other PC, which the last betas had. Windows blocks it while Yest KVM runs as administrator, and
  copy and paste does the same job.

### Fixed
- Starting a stream, resizing a streamed app and changing the quality no longer freeze the picture, and the start no
  longer holds up the mouse. On a laptop with two graphics cards that took up to three seconds. Yest KVM also starts
  faster there.
- On a slow network streamed apps wait less behind the mouse, and recover sooner when the network does. Scrolling on
  after a short stop no longer freezes them for seconds, while the sharp text of what was on the screen before was sent.
- An app that hangs no longer takes the mouse with it when you switch to it with Alt+Tab, or when its window goes to or
  comes back from the other PC. Nor does one that takes a moment to draw itself there.
- Opening an app no longer stops the mouse for up to a third of a second. Yest KVM asked the app for its icon and waited,
  while the app was still starting. It also waited for its own window, for as long as that was busy.
- A program that watches the keyboard and doesn't answer no longer stops the mouse for 0.3 seconds with every key you
  type on the other PC. Nor does a streamed app that hangs while you scroll or type in it.
- Copying a screenshot, or something from an app that takes a while to hand it over such as Excel, no longer stops the
  mouse for that time. A copy made while another app was using the clipboard is no longer missed.
- Apps streamed from a PC with an AMD graphics card showed every change one picture late, so the last letter you typed
  could take a quarter of a second to appear. They also used up the whole bitrate on a still screen. Both came from
  padding that AMD's encoder adds, which is no longer sent.
- The cursor crosses to the other PC in the corners of the screen as well.
- The cursor no longer disappears for a moment when it crosses quickly from a window that shows an app of the other PC.
  That window still sent its last mouse position, which took the cursor to the hidden monitor where the app is.
- A click or scroll made just as the mouse went back to its own PC no longer lands on the PC it left. At the edge, that
  PC could take the mouse for its own and keep it.
- The cursor no longer stays on the hidden monitor when you drag something past the corner next to it with the mouse of
  the other PC.
- Pushing the cursor back over the edge right after it returned works. It had to move away from the edge first.
- The cursor of the PC you are not using is hidden. Before, it waited at the edge of the screen, where it brought up
  "Show desktop" or turned into a hand on whatever was there.
- When the connection is lost while the mouse is on the other PC, the cursor comes back where it left the screen. It
  used to stay where it waited, at the right. The same could happen when the mouse came back by itself while your hand
  was still moving.
- Locking your PC with Win+L while the mouse is on the other PC no longer leaves the Windows key held there.
- A bit of mouse movement could get lost when you clicked or typed at the same moment.
- The first part of a fast movement over the edge counts. On a slow network it was lost, or the cursor moved and then
  jumped back to the edge.
- Apps were blown up on a PC with a 2560x1600 screen, or any other size the virtual monitor doesn't have. That monitor
  stayed at 800x600 then. It now takes the next larger size.
- Without a virtual monitor, an app gets the shape of its window on the other PC, as large as its own screen allows, and
  its old size back when it returns.
- The network shown at the top is the one of your cable or Wi-Fi. A VPN such as Tailscale could make a public network
  look private. A change shows up after a few seconds, also in the IP address, without a restart.
- Messages in the window have an X to close them, and long ones are no longer cut off. An error goes away by itself once
  it no longer applies, for example when the PC is connected after all, and a PC that doesn't answer comes with what to
  check.
- A PC in the list could be offered with an IPv6 address, which Yest KVM doesn't use, so connecting to it failed.
- Quitting Yest KVM and opening it again right away works. While the first one was still closing, the new one came up
  with an empty window and without Alt+Tab over both PCs until the next start.
- The exe starts on a new Windows without the Visual C++ runtime.
- Copied files with names that end in a dot or space, which Windows can't handle, are refused.

## [0.1.0-beta.21]

### Changed
- Settings and the tray menu no longer say "Experimental" next to Alt+Tab over both PCs and streaming. Both stay off
  until you turn them on.

## [0.1.0-beta.20]

Use beta.20 on all PCs. An older version doesn't say which drivers it has, so sharing with it can't be turned on.

### Changed
- **Clearer microphone and gamepad settings.** They have their own section now, with what this PC sends and what it
  receives. Under each switch you see whether this PC has a microphone or gamepad, and whether each connected PC has
  the driver.
- Sharing can only be turned on when it can work. Otherwise the switch is off and the text says on which PC to click
  Install.
- The microphone is only opened while a connected PC has the driver for it.

### Fixed
- The virtual microphone of VB-CABLE is never shared, because that would send another PC's voice back to it.

## [0.1.0-beta.19]

### Added
- **Install drivers from the app.** Settings > Drivers installs and uninstalls what the microphone (VB-CABLE) and the
  gamepads (ViGEmBus) of another PC need, on the PC where you want to use them. The files come from their makers and
  are checked before use. Windows asks for permission once. Your default speakers and microphone stay as they are.
- The virtual monitor driver can be uninstalled there as well.
- When a driver was missing and gets installed, the other PC starts sending its microphone or gamepads by itself.
- `yestkvm drivers` does the same on the command line.

## [0.1.0-beta.18]

Use beta.18 on all PCs. With an older version on the other PC, the microphone and gamepads don't work, and moving it to
another edge leaves the old edge active there.

### Added
- **More than two PCs.** Connect up to four other PCs and give each its own edge of the screen. The mouse also passes
  through a PC in the middle to the next one. The shortcut to switch PC goes to each PC in turn. Copied text and images
  reach all PCs. Streaming, Alt+Tab over both PCs and Wi-Fi Direct still work with one PC at a time, the one marked in
  the list.
- **Share this PC's microphone.** Programs on the other PC can record it. Install
  [VB-CABLE](https://vb-audio.com/Cable/) on that PC and pick `CABLE Output` as the microphone there. Check your default
  speakers afterwards, because installing it can change them.
- **Share this PC's gamepads.** Games on the other PC get them while you control it. That PC needs the
  [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) driver. Works with Xbox gamepads and those that act like one,
  without vibration.
- `yestkvm disconnect <PC>` disconnects from one PC.

### Changed
- Every PC keeps its own edge, and is found again by itself after a restart.
- A PC can connect while another one is being used or is waiting for a pairing answer.

### Fixed
- Picking another edge no longer leaves the old one active as well.
- Connecting works when Windows has reserved UDP port 24801 for something else.

## [0.1.0-beta.17]

Use beta.17 on both PCs. An older version on the other PC drops the connection when you use a shortcut to switch PC or
turn on its sound.

### Added
- **Drag files to the other PC.** Hold files from Explorer at the linked screen edge, keep the button down and drop them
  on the other PC. Windows blocks this from a PC where Yest KVM runs as administrator; use copy and paste there.
- **Copies go on after a dropped connection.** A paste or drop that is running waits up to a minute for the other PC and
  continues where it was. If the file was changed in the meantime, it stops instead of mixing two versions.
- **Hear the other PC.** Settings > Play the other PC's sound here. It is off by default, needs Windows 10 version 2004
  or later on the PC that plays the sound, and does not mute that PC.
- **Shortcuts** to move the mouse and keyboard to the other PC and back, and to lock the cursor. Both are off until you
  type one in Settings, for example `Ctrl+Alt+S`.
- **Clipboard direction and types.** Choose both ways, send only or receive only, and whether text, images and files are
  shared. Each PC has its own setting.
- **Connect when Yest KVM starts.** Connects to the last PC. Disconnecting by hand turns that off until you connect
  again. If the other PC got a new address, Yest KVM finds it by itself.
- `yestkvm set` lists these options and changes them, for example `yestkvm set clipboard-direction send`.

### Fixed
- The cursor of the PC you are not using goes back to its corner when Windows moves it to the middle of the screen,
  which happens when the virtual monitor turns off.
- When both PCs tried to reconnect at the same moment, they could keep missing each other.
- A message from a newer version is skipped instead of ending the connection.

## [0.1.0-beta.16]

### Fixed
- Window titles with line breaks no longer run into the next row of the streaming list. Titles come from the PC the
  app runs on, so update both PCs.

## [0.1.0-beta.15]

Use beta.15 on both PCs. The fixes are on the PC the app is streamed from.

### Fixed
- Maximizing a streamed app, for example by double-clicking its top edge, no longer turns the stream black for a
  moment. Windows captures nothing while it animates the window, so the last picture now stays until it is done.
- A streamed app on the virtual monitor keeps the size of its window on the other PC when it gets maximized. Before, it
  filled the virtual monitor and showed black bars. Use the maximize button of the stream window to make it bigger.

## [0.1.0-beta.14]

Use beta.14 on both PCs. Opening an app from the new list drops the connection when the other PC runs an older
version.

### Added
- **Open an app of the other PC from the list.** The streaming list on the Link & Desk tab now also shows the apps on
  the connected PC. **Open here** streams one to this PC, so you don't have to go to the other PC and drag it over.
  Streaming must be on in Settings on both PCs. If the app can't be opened, the reason shows at the top of the window.

### Changed
- The list shows up to 20 apps per PC instead of 10.

## [0.1.0-beta.13]

Copying files needs beta.13 on both PCs. Everything else works with beta.12 on the other PC.

### Added
- **Copy files on one PC and paste them on the other.** Copy files or folders in Explorer, move to the other PC and
  paste. Only the list of names is sent when you copy; the contents are read from the first PC while the paste runs,
  so both PCs must stay connected until it finishes. It follows the Shared clipboard setting.
  - Pasting works in Explorer and in apps that accept files that are not on disk yet, such as Outlook. Apps that only
    take a path on this PC, such as many upload dialogs, don't see the files. Paste them into a folder first.
  - A copy holds at most 10,000 files and folders, and the path of each inside the copy at most 259 characters.
    Shortcuts to other folders (symbolic links and junctions) inside a copied folder are skipped.
  - A file that changed size after you copied it is not pasted. Copy it again.
  - Files go at roughly 10 MB per second, because the mouse and keyboard always go first.

## [0.1.0-beta.12]

Only the PC that has admin windows needs beta.12; it works with beta.11 on the other PC.

### Added
- **Run as administrator** (Settings). Windows keeps a normal program from reading or sending input to admin windows
  such as Task Manager, so the mouse and keyboard stopped working while one was in front. With this on, Yest KVM
  restarts itself with admin rights through the usual Windows prompt, which comes up each time it starts. If you
  decline, it keeps running without them.

## [0.1.0-beta.11]

Use beta.11 on both PCs. Streams between beta.11 and an older version do not work.

### Changed
- **Text in a streamed app is sharp once it stops changing.** Video turns ClearType text into soft edges with
  magenta and blue fringes, at any quality. Now, when part of the window stays the same for a moment, its exact
  pixels follow the video and are drawn over it, so still text looks like it does on the app's own PC. Parts that
  keep changing, such as video or scrolling, stay video. This needs the window on the other PC to show the app at its
  own size; a resized or maximized viewer that scales the picture shows the video only, and so does a quality preset
  that makes the picture smaller than the app. Windows 11 24H2 or newer on the app's PC finds the still parts faster;
  older versions send them too but check more of the window each frame. A big app that redraws all of its window all
  the time may stay video.

## [0.1.0-beta.10]

Works with beta.9 on the other PC; both PCs get sharper text with beta.10.

### Fixed
- **Sharper text in streamed apps.** A window with an odd width or height was scaled by one pixel to fit the video,
  which softened every pixel. The odd pixel is now cut off instead. The window on the other PC also drew the video
  scaled by a pixel or two when its size was not an exact match; it now draws it pixel for pixel.

## [0.1.0-beta.9]

Use beta.9 on both PCs. It adds a message that older versions do not know. beta.7 and beta.8 were test builds only.

### Fixed
- **The taskbar button of a sent app works again.** An app sent to the other PC keeps its taskbar button on its own
  PC. Clicking it, or its window preview, now works on the app's window on the other PC the way Windows 11 does it: a
  minimized window, or one behind other windows, comes to the front, and the window that is already active is
  minimized. One click changes one window. Windows Alt+Tab and Win+M do not count, and the mouse stays where it is.
  Before, the click only activated the app on the hidden virtual monitor, so nothing showed up.

## [0.1.0-beta.6]

Only the PC where you set stream quality needs beta.6.

### Changed
- **Stream quality shows what each preset does.** Lite, Balanced and Game now fill in the resolution, frame rate and
  bitrate they use (720p 30 fps 6 Mbps, 1080p 60 fps 12 Mbps, 1440p 60 fps 20 Mbps). Changing any of them switches to
  Custom, starting from those values.

## [0.1.0-beta.5]

Only the PC where you press Alt+Tab needs beta.5.

### Changed
- **Alt+Tab with many windows.** Up to 8 windows keep the big cards. With more, the cards get smaller and fit 5 per
  row. Past 15 the switcher stops shrinking and scrolls, following the selection, with a scrollbar on the right. All
  windows are listed now, not just the first few.

## [0.1.0-beta.4]

Use beta.4 on both PCs. The PC that shows a stream now tells the other PC which quality to send.

### Added
- **Custom stream quality.** Next to Lite, Balanced and Game there is Custom: resolution (720p, 1080p, 1440p or
  native), 30, 60 or 120 fps, and a bitrate from 1 to 100 Mbps. Set it on the PC where you watch the app. A change
  applies to streams that are already open, after a short pause.

## [0.1.0-beta.3]

Use beta.3 on both PCs. An older version on either one still reconnects after you click Disconnect.

### Fixed
- **Disconnect holds when the other PC is busy.** The other PC could see the closed connection before the message that
  you disconnected, and reconnect.
- **Disconnect also stops a reconnect that is already counting down.**
- **An app you send no longer stays open on its own PC.** The virtual monitor now turns on when you send an app. Before,
  you had to turn it on in Settings first. It still needs the driver.
- **Alt+Tab shows where a streamed window comes from**, such as *From BIL-TUF*, instead of *This PC*.

## [0.1.0-beta.2]

Use the same version on both PCs. A PC on beta.1 disconnects when it receives a cursor from beta.2.

### Added
- **Streamed apps show their own cursor.** The pointer changes to text, hand, loading, resize or the app's
  custom cursor, as it does on the PC that runs the app.
- **A taskbar button for each streamed app**, with the app's own icon and a small Yest KVM logo in the corner.

### Fixed
- **The mouse can cross to the other PC again after closing a streamed app.** Moving back quickly while the app was
  closing could leave each PC with its own cursor.
- **Disconnect stays disconnected.** The other PC took it for a lost connection and reconnected a few seconds later.

### Known limits
- These changes have been tested on one PC and in simulation, not yet between two.

## [0.1.0-beta.1]

First public beta for Windows.

### Added
- **Use an app from the other PC.** Turn on *Window & display streaming* on both PCs, then drag a window to the
  linked screen edge. It opens on the other PC as its own window and keeps running where it was. Close that window,
  or drag it back, and the app returns. This is experimental and off by default.
- **Virtual monitor for sent apps**, so an app you send leaves your screen. It needs the
  [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver), which Settings can install.

### Fixed
- **Dragging an app works from both PCs.** It was ignored while the mouse of the other PC was in use.
- **Dragging is more reliable.** The left button could stay pressed after an app moved over, and resizing a window
  by its border counted as a drag.
- **Unified Alt+Tab lists a streamed app once** instead of twice.

### Known limits
- Dragging between two PCs has only been tested with simulated windows.
- At most 4 apps at once. Apps running as administrator cannot be moved.
