<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/softknob-lockup-dark.svg">
    <img src="assets/softknob-lockup.svg" alt="SoftKnob" width="360">
  </picture>
</p>

SoftKnob is a small KDE Plasma tray app that controls the picture settings of one specific LG
monitor, the UltraGear 45GR95QE-B, over DDC/CI, through `ddcutil`.

It is an independent Linux alternative to part of what LG's OnScreen Control does on Windows: the
picture settings, saved profiles and a screen-off button. It does not split the screen into zones,
switch inputs or update the monitor's firmware.

SoftKnob is not affiliated with or endorsed by LG. LG, UltraGear and OnScreen Control are
trademarks of their respective owners.

## What it was tested on

One monitor and one desktop:

- LG UltraGear 45GR95QE-B, connected over HDMI
- KDE Plasma 6 on Wayland
- ddcutil 3.0.2
- an NVIDIA graphics card

Not tested: DisplayPort, an X11 session, other desktops, other graphics drivers.

SoftKnob works with that monitor model only. It picks the display whose EDID gives manufacturer
`GSM` and product code `0x9E8C`; with no such display it says it found no monitor and sends no
setting. Other LG monitors are untested and are not used. The picture-mode values below were
measured on this one monitor.

## What it needs to run

- `ddcutil` at `/usr/bin/ddcutil`, able to reach the monitor as your own user: `ddcutil detect`,
  run without `sudo`, must list it. That needs the `i2c-dev` kernel module and permission to use
  your graphics card's `/dev/i2c-*` buses. ddcutil ships a udev rule that gives the logged-in user
  exactly those; do not open every I2C bus to your user, because the others include the
  motherboard's. How to set this up depends on your distribution, so see ddcutil's own
  documentation.
- `kscreen-doctor` at `/usr/bin/kscreen-doctor` (part of KDE Plasma): "Screen off" in the tray menu
  runs `kscreen-doctor --dpms off`, and `kscreen-doctor -o` reads the screen's current mode.
- A system tray that shows StatusNotifierItem icons, as Plasma's does. Closing the window keeps
  SoftKnob running in the tray; Quit is in the tray icon's right-click menu. Without a tray the
  window still works, but closing it quits the app, and a start with `--hidden` (which is what
  "Start at login" uses) shows nothing until SoftKnob is started again from the application menu.
- A D-Bus session bus, which every Plasma session has: SoftKnob uses it to keep a single copy
  running.
- The Wayland, xkbcommon and OpenGL (EGL) libraries, which a Plasma desktop already has: the
  window loads them when it starts.

Both programs are run by those absolute paths, never looked up on `PATH`.

## What it writes to the monitor

All reads and writes go through `ddcutil`. The rules are in `app/src/codes.rs` and
`app/src/engine.rs`.

- **Ordinary settings.** Sliders, lists and saved profiles can write only these VCP codes:
  `0x10` brightness, `0x12` contrast, `0x14` colour temperature, `0x16`, `0x18` and `0x1A` red,
  green and blue, `0x62` volume, `0x87` sharpness. Any other code is refused before `ddcutil` is
  run; the window shows it read-only, or not at all.
- **Picture mode (`0x15`).** Written only when you pick a mode in the picture-mode list, and only as
  one of the eleven values measured on this monitor: Gamer 1, Gamer 2, FPS, RTS, Vivid, Reader, HDR
  Effect, sRGB, Color Weakness, Calibration 1, Calibration 2. A profile never changes the picture
  mode. `ddcutil` refuses to send `0x15` unless it is given `--permit-unknown-feature`; SoftKnob adds
  that option for this code only. After a mode change every value is read again, because each mode
  keeps its own settings.
- **Never sent.** The factory-reset codes `0x04`, `0x05`, `0x06`, `0x08` and `0x0A`, and `0xE4` to
  `0xEB` (calibration, gamma table, colour matrix, test patterns), are never written. `0xD6` (power
  mode) is neither written nor read: "Screen off" asks KDE instead, and KDE wakes the screen when
  you move the mouse or press a key.
- **One write, one check.** A change is sent once, as
  `ddcutil --noverify --bus <n> setvcp <code> <value>`; a slider sends when you let go of it, not
  while you drag (a key press on a focused slider sends at once). After 100 ms (500 ms for a
  picture mode) SoftKnob reads that code back once and shows what the monitor reports. SoftKnob
  does not retry; `ddcutil`'s own bus retries are left as they are.
- **Locked settings.** If the read-back shows the same value as before the change, the setting is
  shown as locked, with a padlock and the monitor's own number: some picture modes make the monitor
  ignore some settings. Locks clear when the picture mode changes or when you press Try again. A
  picture mode the monitor does not take is reported in the status line instead, and so is a write
  the monitor does not answer, which can then be repeated.
- **When it reads.** At start, when its window opens or gets the focus back, after a picture-mode
  change, and when you press Refresh. It does not poll the monitor in the background.

## Where the monitor facts come from

The codes, values and timings in `app/src/codes.rs` were measured on the monitor itself with
`ddcutil`, and learned from studying how LG's OnScreen Control for Windows uses them; the note
beside each code says which. SoftKnob was written from scratch and contains none of LG's code. Its
Diagnostics page shows LG's own name for a code where one is known.

## Install on Arch Linux and CachyOS

`packaging/arch/PKGBUILD` builds SoftKnob 0.1.1 as a pacman package:

```
git clone https://github.com/Elienop/SoftKnob.git
cd SoftKnob/packaging/arch
makepkg -si
```

`makepkg -si` asks pacman for what is missing to build and run it (among them `cargo` and
`ddcutil`), downloads the 0.1.1 source from this repository, builds the program on your machine
and installs it. It leaves its work folders (`src/`, `pkg/`) and the downloaded files in
`packaging/arch/`; they can be deleted afterwards. SoftKnob is not on the AUR.

Remove it with `sudo pacman -R softknob`, or `sudo pacman -Rs softknob` to also remove the
dependencies nothing else uses. Your profiles and the login entry (see below) stay in your home
folder until you delete them.

SoftKnob's package does not itself set up access to the monitor. Arch's `ddcutil` package brings
the udev rule and loads the `i2c-dev` module at boot, so if `ddcutil` was installed just now,
restart once and check that `ddcutil detect` lists the monitor: see "What it needs to run".

Use the package or the per-user install below, not both: a per-user menu entry hides the
package's, and if `~/.local/bin` is on your `PATH` it usually comes before `/usr/bin`.

## Build and install for your user

You need Rust and Cargo (it was built with Rust 1.100; older versions are untested). Get the
source, and work from its `app/` folder:

```
git clone https://github.com/Elienop/SoftKnob.git
cd SoftKnob/app
cargo build --release
install -Dm755 target/release/softknob ~/.local/bin/softknob
install -Dm644 ../packaging/io.github.elienop.SoftKnob.desktop \
  ~/.local/share/applications/io.github.elienop.SoftKnob.desktop
mkdir -p ~/.local/share/icons
cp -r ../packaging/icons/hicolor ~/.local/share/icons/
```

The menu entry starts `softknob` by name, so `~/.local/bin` must be on your session's `PATH`. Build
with `app/` and `packaging/` side by side: the program's own checks read the menu entry from
`packaging/` at build time.

The last two commands install the icons into your user's `hicolor` icon folder, next to any icons
already in it: the menu and window icon `io.github.elienop.SoftKnob` (a full-size drawing and a
heavier one for 16 to 24 pixels) and the tray icon `io.github.elienop.SoftKnob-symbolic`, a
one-colour mark that Plasma draws in the colour of the panel. Programs started after the copy
find them; Plasma's own menu and tray were already running, so if they do not show the new
pictures, log out and in again. Without the icon
files the app still runs, with no icon of its own in the menu and a fixed-colour copy of the tray mark
that the program carries.

The Arch package puts the same `packaging/icons/hicolor` tree under `/usr/share/icons/hicolor`.

SoftKnob keeps its profiles in `~/.config/softknob/profiles.json`. "Start at login" in its Settings
writes `~/.config/autostart/io.github.elienop.SoftKnob.desktop`, which starts it with `--hidden`;
unticking the box removes that file. Both live under `$XDG_CONFIG_HOME` instead when that is set.
The login entry records the full path of the copy that was running when you ticked the box, so
tick it from the installed copy, not from one in `target/`.

To remove SoftKnob, delete `~/.local/bin/softknob`, the menu entry, the six icon files
named `io.github.elienop.SoftKnob.svg` and `io.github.elienop.SoftKnob-symbolic.svg` in the folders
`~/.local/share/icons/hicolor/*/apps/`, and, if they exist, `~/.config/softknob/profiles.json`
(your profiles) and the login entry `~/.config/autostart/io.github.elienop.SoftKnob.desktop`.

## Command-line options

- `--hidden`: start in the tray only, with no window until you click the icon. This is what the
  login entry uses.
- `--start-page <name>`: open the window on that page: `monitor`, `screen`, `profiles`, `settings`
  or `advanced`.
- `--help` or `-h`: list every option. The others are for checks: `--self-test` and `--screenshot`
  run against the app's own stand-in, never the real monitor.

Starting SoftKnob while it already runs brings the running copy's window forward; the second copy
then exits without touching the monitor.

## Self-test

`softknob --self-test <report.json>` runs the program's built-in checks against a stand-in for
`ddcutil` and `kscreen-doctor` that it creates in a private folder and removes when the run ends;
the real monitor is never used. (A run that is killed leaves a small `softknob-standin-...` folder
under `$XDG_RUNTIME_DIR`, which a reboot clears.) The checks open windows, start copies of the app
and load small scripts into the session's KWin, so run them inside the wall in `tools/wall/`, which
gives them a private bus and a hidden display. From `app/`, after building:

```
../tools/wall/run-check.sh target/release/softknob --self-test target/self-test.json
```

It exits with 0 when every step is green; with 1 when a step is red (the red steps are named on
stderr) or the run could not finish; with 2 for a mistyped command line. Through `run-check.sh` it
can also end with 9, when the hidden display did not start. The report has the details.
`tools/README.md` explains what the wall does, what it needs, and what may need adjusting on a
different machine.

## Licence

Copyright (C) 2026 Elienop

GPL-3.0-or-later: you can redistribute and change SoftKnob under the terms of the GNU General
Public License, version 3 or (at your option) any later version. It comes with no warranty. The
full text is in `LICENSE`.
