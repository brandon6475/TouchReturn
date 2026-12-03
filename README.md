
# https://github.com/brandon6475
# Touch Return

A tiny Windows tray app for a touchscreen used as a second monitor. After each touch, it puts your mouse cursor back where you left it. It can also send your typing back to the window you were using before you touched.

## Install

1. Put `TouchReturn.exe` somewhere permanent, for example `%LOCALAPPDATA%\Programs\TouchReturn\`.
2. Double-click it. A blue target icon appears in the system tray. There's no window.
3. On first run it adds itself to **Start with Windows**. You can turn that off in the tray menu.

Windows SmartScreen may warn you because the exe isn't code-signed. Click **More info → Run anyway**, or build it yourself (see below).

If you move the exe later, run it once from the new location and the startup entry updates itself.

## Tray menu (right- or left-click the icon)

- **Touches handled: N** – how many touches it has put the cursor back after. If a **missed** count appears, a touch happened but it couldn't work out where your mouse was.
- **Enabled** – pause or resume. The icon turns gray while paused.
- **Send typing back to my previous window** – off by default. When it's on, the first key you press on your physical keyboard after a touch goes to the window you were using before the touch, not the one you tapped. Clicking with your real mouse cancels this, so you can still type into something on the touch monitor by clicking it first. The on-screen touch keyboard, media and volume keys, and the Start or Search menu opened from the touch monitor are never redirected.
- **Start with Windows**
- **Exit**

## How it stays light

- It never sits in your mouse's input path. There's no mouse hook during normal use, so it adds no input latency and does no work while you're only using the mouse and keyboard.
- Touches are read with Raw Input straight from the touchscreen, so the app only wakes while you're actually touching.
- Where the mouse was before a touch comes from Windows' own mouse-move history (`GetMouseMovePointsEx`), checked once when a touch starts.
- A keyboard hook exists only between a touch and your next keypress, and only if "Send typing back" is on.
- If the mouse-history lookup ever fails on a given PC, it automatically switches to lightweight Raw Input mouse tracking. This is still asynchronous, so it doesn't add input latency.

Typical usage is about 1–2 MB of RAM and effectively 0% CPU.

## Build from source

Install Rust from https://rustup.rs. The default MSVC toolchain also needs the Visual Studio C++ Build Tools. Then run:

```
cargo build --release
```

The exe is at `target\release\TouchReturn.exe`.

To change how long it waits after your finger lifts before moving the cursor back, edit `RELEASE_MS` at the top of `src/main.rs`. The default is 250 ms, so double-taps count as one gesture.

## Uninstall

In the tray menu, uncheck **Start with Windows**, then click **Exit**. Delete the exe. To remove its settings too, delete `HKEY_CURRENT_USER\Software\TouchReturn` in Registry Editor.
