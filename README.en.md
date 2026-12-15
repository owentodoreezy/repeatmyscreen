<p align="center">
  <img src="docs/images/logo.svg" width="112" alt="">
</p>

<h1 align="center">RepeatMyScreen</h1>

<p align="center">
  Your iPhone and iPad screen on a Windows PC.<br>
  Wireless, no sign-up, with sound.
</p>

<p align="center">
  <a href="../../releases/latest"><b>⬇ Download for Windows</b></a>
</p>

<p align="center">
  <a href="README.md">Русский</a> · <b>English</b>
</p>

<p align="center">
  <img src="docs/images/v1.1.0/en-home.png" width="700" alt="RepeatMyScreen main window: a white butterfly and the computer name">
</p>

## What it is

RepeatMyScreen turns a Windows PC into a Screen Mirroring (AirPlay) receiver. Open
Control Center on your iPhone, pick your PC, and the phone screen appears in a window
together with its sound. Use it to show photos and videos on a big monitor, give a
presentation, record the screen or play games.

- **Works like Apple TV.** Uses the built-in iOS Screen Mirroring, nothing to install on the phone.
- **Picture and sound together.** Sound plays through the PC speakers or headphones and
  is kept in sync with the picture, so lips match speech.
- **Hardware video decoding.** The graphics card decodes the video: low CPU load, low latency.
- **Rotation.** The window follows portrait and landscape automatically.
- **Connection code.** When enabled, only someone who can see the code on the PC screen can connect.
- **Quiet in the background.** Can start with Windows and wait in the tray, using almost no memory there.
- **Survives Wi-Fi drops.** If the network drops or the address changes, the PC shows up in the list again by itself.

## Getting started

1. [Download](../../releases/latest) the `RepeatMyScreen-…msi` file from the latest release and install it.
   The installer adds a Start menu shortcut and allows the app through Windows Firewall.
2. Start RepeatMyScreen. The window shows a white butterfly and the computer name: this
   is the name your iPhone will see. Click the name to rename the PC.
3. On an iPhone on the same Wi-Fi network, open **Control Center → Screen Mirroring** and
   pick the computer.

To stop, close the window or tap "Stop Mirroring" on the iPhone.

## Connection code

<img src="docs/images/v1.1.0/en-pin.png" width="420" align="right" alt="Code for the iPhone in the app window">

Turn on "Ask for a code when connecting" in the
settings, and four digits will always be shown in the window. A new phone asks for them
on its first connection and connects without a code after that.

After three wrong tries the code changes and new attempts are paused for a while
(30 seconds at first, up to 15 minutes). The code also changes after each new phone.
"Forget paired phones" makes every phone ask for the code again.

<br clear="right">

## Settings

<img src="docs/images/v1.1.0/en-settings.png" width="420" align="right" alt="Settings window">

Open the gear icon in the top right corner. Under **Language**, choose **System**,
**Русский** or **English**. System uses Russian if the Windows display language is
Russian, Ukrainian or Belarusian, and English otherwise. The change takes effect
immediately and keeps your computer name.

You can also change:

- the computer name shown in Screen Mirroring;
- keep the window on top;
- open mirroring in full screen;
- start with Windows (straight to the tray);
- the close button hides the app to the tray instead of quitting;
- connection code;
- audio offset, if sound and picture look out of sync.

Changes are saved immediately.

<br clear="right">

**Keys while mirroring:** F11 or F – full screen, Esc – leave full screen,
T – always on top, [ and ] – sound 10 ms earlier or later.

## Requirements

- Windows 10 or 11, 64-bit.
- iPhone or iPad with Screen Mirroring (tested on iPhone 13 Pro).
- The PC and the phone on the same network: same router, Wi-Fi or cable.

## The PC is not in the list

In order, from most to least common:

1. **Same network.** Same router, same Wi-Fi. A router's guest network and
   "client isolation" (AP isolation) hide devices from each other – connect both to
   the main network. A PC connected by cable to the same router also works.
2. **Private network.** Settings → Network & Internet → your network → "Private network".
3. **Firewall.** The installer adds a rule by itself. If a third-party antivirus has its
   own firewall (Kaspersky, ESET, etc.), allow the app there too: it needs inbound
   TCP 7000 and UDP 5353.
4. **VPN.** A VPN on the PC or on the iPhone often routes traffic away from the home
   network – turn it off for a while.
5. **Restart.** Turn Wi-Fi off and on on the iPhone. In the tray choose "Exit", then start the app again.

Still not working? Open the log (gear icon → "Open log") and
[open an issue](../../issues/new) with it attached.

## FAQ

**Sound is behind or ahead of the picture.** Shift it in the settings, or with
[ and ] while mirroring, 10 ms at a time.

**Where are the settings and the log?** In `%APPDATA%\RepeatMyScreen`: `config.toml`,
`paired-phones.txt` (phones paired with a code) and the `logs` folder.

**How do I uninstall it?** Settings → Apps → Installed apps → RepeatMyScreen.
Settings stay in `%APPDATA%\RepeatMyScreen` – delete the folder if you don't need them.

**Does anything go to the internet?** No. Everything goes directly between the phone
and the computer on your network.

## For developers

Architecture, building, testing and releases are described in
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) (in Russian). Written in Rust; the protocol
is ported from [UxPlay](https://github.com/FDH2/UxPlay).

## License

[GPL-3.0-or-later](LICENSE).

RepeatMyScreen is not affiliated with Apple. AirPlay, iPhone and iPad are trademarks of Apple Inc.
