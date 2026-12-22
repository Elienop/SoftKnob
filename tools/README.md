# tools/wall: run SoftKnob's checks without touching your monitor or your desktop

SoftKnob's self-test (`softknob --self-test`) opens windows, starts copies of the app and loads
small scripts into the session's KWin. On your desktop those windows would appear and take the
focus. The scripts in `wall/` give it a sandbox and a hidden display instead.

## What the wall is

`wall/run-walled.sh <command...>` runs a command in a [bubblewrap](https://github.com/containers/bubblewrap)
sandbox in which:

- **no I2C device can be reached.** `/dev` is private and has no `/dev/i2c-*`, so `ddcutil`, and
  anything else that uses the kernel's I2C devices, cannot talk to the monitor. Only `/dev/dri`,
  `/dev/shm` and, when present, `/dev/nvidia*` are passed in, for drawing; whether a graphics
  driver offers an I2C route of its own through those was not checked.
- **`kscreen-doctor` can only list.** `/usr/bin/kscreen-doctor` is replaced inside by
  `wall/kscreen-doctor-guard`, which runs the real program for `-o`, `--outputs`, `-j`, `--json`,
  `-h` and `--help` only, and refuses anything else (`--dpms off`, `output.X.disable`, ...) with
  exit code 3. It is an allow-list because kscreen-doctor accepts compacted short options (`-doff`
  is `--dpms off`). The real program is still inside, at `wall/real-kscreen-doctor` (the guard
  runs it for a listing), so this stops accidents, not a program that calls that path on purpose.
- **your session bus is out of reach.** The socket at `$XDG_RUNTIME_DIR/bus` is masked (and the
  one at `/run/user/<your uid>/bus`, when that is a different folder), and the command runs on a private session bus from `dbus-run-session` (`wall/private-bus.conf`). That bus
  has no service folders, so nothing inside can start a D-Bus service such as a second KScreen
  daemon. A test copy of the app cannot claim the app's bus name or put an icon in your tray.
- **the system bus is masked** (when its socket is at `/run/dbus/system_bus_socket`), so nothing inside can ask logind to power off, reboot or suspend.
- **nothing outlives it.** The sandbox has its own process list; everything started inside ends
  with it.
- **your next login is protected.** The places whose contents run at login, or later from your
  shell, are read-only inside: `~/.config/autostart`, `autostart-scripts`, `kdedefaults`, `systemd`,
  `environment.d`, `plasma-workspace`, `fish` and `kwinrc`; `~/.local/share/systemd`, `dbus-1`,
  `kwin/scripts` and `flatpak/exports/share/systemd`; `~/.profile`, `~/.bashrc`, `~/.bash_profile`,
  `~/.local/bin`, and cargo's `bin` folder and its two config file names (`~/.cargo/bin`,
  `~/.cargo/config.toml`, `~/.cargo/config`; under `$CARGO_HOME` when that is set). The user
  service manager's sockets (`systemd` in the runtime folder) and the accessibility bus folder
  (`at-spi`) are hidden, under `$XDG_RUNTIME_DIR` and under `/run/user/<your uid>`. A path from this list that does not exist on your machine is **not** covered: bubblewrap
  can only cover what is there, so a test that creates it would write the real file.
- **the project is protected.** This `tools/` folder and the project's git folder are read-only
  inside (in a git worktree too: the wall asks git where the real folders are);
  `app/` stays writable, so a build and the self-test's report can be written there.

What it does **not** do: it guards against accidents, not against a hostile program. Everything
else on the filesystem, your home folder included, stays writable; your keys and logins (an SSH
agent, saved tokens) work inside as they do outside; the network is open; and your desktop's
Wayland socket can still be reached from inside by a program that looks for it. Cargo also reads a
`.cargo/config.toml` in the project and in every folder above it, and the wall does not cover
those.

`wall/run-hidden.sh <command...>`, meant to run inside the wall, starts a private KWin on its
virtual backend (`kwin_wayland --virtual`, 1600x900, its own Wayland socket under
`$XDG_RUNTIME_DIR`) and points the command at it. The test windows open there, never on your
desktop. That KWin registers on the wall's private bus, so the self-test's KWin scripts reach it and
not your desktop's KWin.

`wall/run-check.sh <command...>` does both: the wall, then the hidden display. Use it for the
self-test.

## What it needs

- `bwrap` (bubblewrap) that can start a sandbox as your user. If it cannot, the wall stops with
  bubblewrap's error and the command does not run at all.
- `/usr/bin/dbus-run-session` (from dbus).
- `/usr/bin/kscreen-doctor` (KDE Plasma's libkscreen). The wall binds it and stops if it is missing.
- `/usr/bin/kwin_wayland` (KDE Plasma's KWin), for the hidden display.
- `/dev/dri`. The wall stops without it.
- `XDG_RUNTIME_DIR` set, as a desktop login does.
- `/bin/sh`, `readlink -f`, `mktemp`, and a `date` that knows `+%N` (GNU coreutils has all three).
- `git`, only when the project is a git checkout: the wall asks it where the git folders are.
- A project folder, a home folder and a runtime folder whose paths have no spaces or tabs. The
  wall refuses to start otherwise.

`wall/masked-socket` and `wall/real-kscreen-doctor` are empty files on purpose: bubblewrap mounts
over them. Do not delete them.

## Run the self-test

From `app/`, after `cargo build --release`:

```
../tools/wall/run-check.sh target/release/softknob --self-test target/self-test.json
```

It writes the report to `target/self-test.json` and exits with 0 when every step is green; with 1
when a step is red (the red steps are named on stderr) or the run could not finish; with 2 for a
mistyped command line; and with 9 when the hidden display did not start. A run takes a few
minutes. The self-test talks only to a stand-in for `ddcutil` and `kscreen-doctor` that the app
creates in a private folder under `$XDG_RUNTIME_DIR` and removes when the run ends; its profiles
and its "start at login" entry live in that folder too. A run that is killed leaves that folder
(`softknob-standin-...`) behind; a reboot clears it.

The build itself can run inside the wall as well, so that the build scripts of the dependencies
run with the same limits:

```
../tools/wall/run-walled.sh cargo build --release
```

## On a different machine

The wall was written and tested on one machine: KDE Plasma 6.8 on Wayland, KWin 6.8.4, libkscreen
6.8.4, bubblewrap 0.13.1, dbus 1.16, an NVIDIA graphics card. On yours, check these:

- **Your session bus.** The wall masks the bus socket in `$XDG_RUNTIME_DIR` and in
  `/run/user/<your uid>`, where systemd puts the user's bus. If `echo $DBUS_SESSION_BUS_ADDRESS`
  names anything else (an abstract socket, or a path in another folder), your bus is **not**
  masked: the command still runs on its own private bus, but a program that looks for yours on
  purpose can reach it.
- **The shell.** The scripts were run with bash as `/bin/sh`. They use only POSIX shell features,
  but no other shell was tested.
- **The graphics card.** Only an NVIDIA card was tested. `/dev/dri` is passed in for every card and
  `/dev/nvidia*` only when it exists; whether the hidden KWin and the app draw inside the wall with
  another driver has not been tested.
- **Program paths.** The scripts call `/usr/bin/kscreen-doctor`, `/usr/bin/kwin_wayland` and
  `/usr/bin/dbus-run-session` by full path. If your distribution installs them elsewhere, change
  the paths in `wall/run-walled.sh` and `wall/run-hidden.sh`.
- **Other places that run things at login.** The read-only list covers the places above. If your
  system starts programs at login from somewhere else (another shell's start-up files, for example),
  add that path to the list in `wall/run-walled.sh`.
- **More read-only folders.** An optional file `wall/extra-read-only` names more paths to keep
  read-only inside, one per line, relative to the project folder; a line starting with `#` is a
  comment.

## coverage.sh

Not part of the wall. `tools/coverage.sh` measures which lines of the program the self-test
runs, and writes `app/target/coverage/lcov.info`: the report that `sonar-project.properties`
hands to a SonarQube scan. Nothing else reads it, and the program does not need it.

It builds a second, counting copy of the program (rustc's own `-C instrument-coverage`, for this
crate only) and runs the self-test with that copy; both of those run through the wall. Then
`llvm-profdata`, `llvm-cov` and `awk` turn the counts into the report; those run outside the
wall, as you, on the files the walled run wrote. So it needs everything the wall needs, plus
`awk` and those two LLVM tools on `PATH`, by those names, in the LLVM version your `rustc` was
built with (`rustc -vV` prints it). It was run only with a distribution's `rust` and `llvm`
packages of the same version. A rustup toolchain brings matching tools as its `llvm-tools`
component, which does not put them on `PATH`, and some distributions install them only under
versioned names; neither was tried, and the script then stops saying the tool was not found.

```
tools/coverage.sh
```

A run takes a few minutes; the first one also builds the dependencies again, because the
counting copy has its own build folder (`app/target/coverage/`, or `$CARGO_TARGET_DIR/coverage`
when that is set), apart from the program in `target/release`. Do not install the counting
copy, and do not start it outside the wall. Run one copy of the script at a time. It ends by
printing llvm-cov's totals. It deletes the previous report as its first step and writes the new
one only after the build and every self-test step have passed.

The figure is not exact in either direction. A copy of the app that the self-test kills, or
that leaves through the tray's Quit, ends without writing its counts, so the lines only those
copies ran show as not run. And the self-test is compiled into the program, so its own code
(`selftest.rs`, `standin.rs`) is counted with the rest and is a large part of the total: read
the per-file figures, not only the total. The file names in the report are relative to the
project folder.

## tray-pixmaps.py

Not part of the wall. `python3 tools/tray-pixmaps.py` (run from the project folder; needs
`rsvg-convert`) rebuilds the four small raw-pixel files `app/src/tray-pixmap-*.argb` from the tray
icon files in `packaging/icons/`. Run it after changing those icon files; the program embeds the
pixel files at build time. With the librsvg it was made with (2.63), running it on the files as
they are changes nothing; another version may render slightly different edge pixels.
