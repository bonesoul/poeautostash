# poeautostash

Path of Exile stash automation, written in Rust. For now it does the first step: it takes screenshots of the
game's window while switched on with a hotkey.

## Use

```
poeautostash [options]
```

- **F7** starts taking screenshots of the game, one every interval. **F7** again stops. The hotkey works while the
  game has the keyboard; a short rising beep says it started, a falling one that it stopped, a low one that
  something is wrong (the game isn't running).
- The program has an **icon in the taskbar's notification area** (the system tray). Its tooltip says whether
  screenshots are being taken; a click on it opens a menu to start or stop, open the screenshots' folder, and exit.
- **Ctrl+C** in the program's window quits too.

| Option | |
|---|---|
| `--interval <ms>` | Time from one screenshot to the next (default 1000) |
| `--out <folder>` | Where the screenshots go (default `screenshots`) |
| `--window <title>` | Capture the window with this title instead of Path of Exile's |
| `--once` | Take one screenshot now and quit (no hotkey) |
| `--no-sound` | No beeps on start and stop |

Screenshots are PNG files named by the time they were taken: `poe-20261220-153045-123.png`.

The game is found by its window class (`POEWindowClass`: Path of Exile and Path of Exile 2). It must run windowed
or borderless ("windowed fullscreen"); it may be covered by other windows, but not minimised.

## HDR screens

The window is captured with Windows.Graphics.Capture. On a screen with HDR switched on, Windows composes the picture
in linear light with SDR content at the "SDR content brightness" set in Settings, and an ordinary 8-bit capture of
it comes out too bright, with the bright parts clipped to white. So there the window is captured in 16-bit float
(`R16G16B16A16Float`), divided by the screen's SDR white level and put through the sRGB curve: the screenshot holds
the colours the game drew, the same as on an SDR screen. Which screen the window is on, and whether HDR is on for
it, is looked at again every two seconds.

Anything brighter than SDR white (real HDR content, or what Windows' Auto HDR makes of the game's highlights) is
saved as white. The program says so when a run's first frame has a noticeable share of such pixels; turning Auto
HDR off for the game (Settings → System → Display → Graphics) gives the game's own colours back.

## Icon

`assets/icon.svg` is the program's icon, and `assets/icon.ico` the same drawn at 16 to 256 pixels. The build puts
the `.ico` into the executable (`build.rs`), where Explorer and the tray icon take it from. After changing the SVG,
the `.ico` has to be made again from it.

## Build

```
cargo build --release
```

Windows 10 version 1903 or later, and the MSVC toolchain with the x64 C++ libraries and the Windows SDK (Visual
Studio's "Desktop development with C++"); the SDK's resource compiler puts the icon into the executable.
