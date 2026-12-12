# WinGlass

Floating widget dock that replaces the Windows 10/11 taskbar (x64).

[Support the project on Ko-fi](https://ko-fi.com/ayoubyone)

![The WinGlass bar at the bottom of the screen](docs/winglass-dock.png)

Pinned and open apps, built-in search, music, calendar, AI usage, system stats, volume and clock in a single bar.

![Widgets: search, music, calendar, AI usage, CPU, volume, clock](docs/winglass-widgets.png)

## Install

Download `WinGlass_<version>_x64-setup.exe` from the latest [release](https://github.com/X1nDi/WinGlass/releases/latest).
The app is not signed: when SmartScreen warns you, click **More info**, then **Run anyway**.

Supported systems (x64):

- **Windows 11** and **Windows 10**: every feature. Live liquid glass needs Windows 10 version 2004 or later; on older builds the dock keeps a frosted surface.
- **Windows 8.1**: experimental, not yet tested on a real PC. The dock starts with the frosted surface. It needs the WebView2 runtime (version 109, the last one for Windows 8.1) and the Universal C Runtime update (KB2999226).

### Verify the download

Each release's notes give the SHA-256 hash of the installers. To compare:

```powershell
Get-FileHash .\WinGlass_*_x64-setup.exe -Algorithm SHA256
```

## Good to know

- **Ctrl + Alt + Shift + R** restores the Windows taskbar at any time (also: right-click the dock › "Restore and quit").
- In **Settings › General**, choose a specific monitor, follow the pointer or show the dock on all monitors. Each dock samples its own display when live refraction is enabled. Auto-hide follows the selected edge.
- To set a global show/hide shortcut, focus **Set shortcut** and press Ctrl or Alt with a letter or digit. Shift is optional. Clear it with ×. **Launch at sign-in** controls startup for your Windows account.
- **Show dock in screenshots and streams** keeps the Liquid Glass shader running. Windows composites the desktop directly through the animated glass surface, without desktop refraction.
- Right-click the dock for Task Manager or File Explorer. Right-click a desktop app for **Open file location**.
- To update this fork, run the installer from its latest release.
- No telemetry. Your data stays in `%APPDATA%\winglass`.
- The app's interface is in English, French and 10 other languages (Settings › General).

## Build from source

Requirements: Windows 10/11 x64, Node 20+, Rust stable (MSVC), WebView2.

```bash
npm ci
npm run build                       # TypeScript check + bundle
cd src-tauri && cargo test --lib    # backend tests
cd .. && npm run tauri build        # NSIS + MSI installers in <target>/release/bundle/
npm run tauri dev                   # run in development
```

Standard release profile (`opt-level = "z"`, thin LTO, stripped symbols), no packer and no unusual linker options. The executable embeds a Windows manifest: `asInvoker` (never admin rights) and the supported Windows versions.

Stack: Tauri v2 (Rust, `windows` crate), React 19, TypeScript, Tailwind CSS v4, WebGL2.

## Antivirus transparency

An unsigned NSIS installer is sometimes flagged by one or two antivirus heuristics (false positive). These are the sensitive system APIs WinGlass uses, and why:

| API | Why | When |
|---|---|---|
| DXGI desktop duplication + `WDA_EXCLUDEFROMCAPTURE` | The liquid glass shows what is behind the dock. Frames stay in memory, never saved or sent. | Liquid glass theme or Settings open, Windows 10 2004+ |
| `SetWinEventHook` (out of process) | Know which window comes to the foreground, to hide the dock in front of a fullscreen game. | Always |
| `SetWindowsHookEx(WH_MOUSE_LL)`, read-only | Spot a click on a window's Minimize button for the window animation. | Only when window animations are on |
| `SendInput` | Ctrl+V to paste a clipboard item back, media keys, Windows key. | On a user click |
| `AddClipboardFormatListener` | Clipboard history. Copies from password managers are ignored. | Only with the Clipboard widget |
| Registry `NotifyIconSettings` / `TrayNotify\IconStreams` | List the hidden notification-area icons. | When the ^ chevron opens |
| SetupAPI, `DeviceIoControl` (disk number), `CM_Request_Device_EjectW` | List USB sticks and drives, "Safely remove hardware". Nothing is forced: a drive in use is refused. | Only with the Eject USB widget |

WinGlass never reads or writes another process's memory, injects no code and creates no remote threads. It uses the network for configured services, including Open-Meteo weather by default. No telemetry.

## Code signing policy

Installers are normally built by GitHub Actions from this public repository (`.github/workflows/release.yml`). When an installer is rebuilt outside that workflow, the release notes give the source commit and the SHA-256 hash of each file.
WinGlass collects no personal data.
