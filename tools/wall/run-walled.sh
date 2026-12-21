#!/bin/sh
# The wall: runs a command in a bubblewrap sandbox that cannot reach the monitor through the
# kernel's I2C devices and cannot reach your desktop session's buses, so SoftKnob can be built
# and self-tested without touching either.
# Usage: run-walled.sh <command...>        (what it needs: ../README.md)
#
# What the command inside CANNOT reach:
#   - the monitor's DDC/CI line: /dev is private and has no /dev/i2c-*, so ddcutil and anything
#     else that uses the kernel's I2C devices cannot talk to the monitor. /dev/dri, /dev/shm and
#     /dev/nvidia* are passed in for drawing; whether a graphics driver offers an I2C route of
#     its own through those was not checked.
#   - display changes through /usr/bin/kscreen-doctor: replaced in place by kscreen-doctor-guard,
#     which lets only the listing options through. The real program is bound at
#     real-kscreen-doctor beside this script (the guard runs it for a listing), so a program that
#     calls that path on purpose is not stopped.
#   - your session bus: its socket is masked, and the command runs on a private bus from
#     dbus-run-session that has no services on it and can start none (private-bus.conf). A test
#     copy of the app cannot claim the app's name or put an icon in your tray, and nothing inside
#     can wake a second KScreen daemon.
#   - the user service manager and the accessibility bus: their folders are hidden.
#     These three are masked where they are found: under $XDG_RUNTIME_DIR and under
#     /run/user/<your uid>, which are the same folder in a normal desktop login. A session bus
#     that lives anywhere else is NOT masked.
#   - other programs: a private process list, so everything started inside ends with the wall
#     and no test copy is left running afterwards
#   - the next login: the files and folders whose contents run at login are read-only inside
#     (autostart and autostart-scripts, KDE's default autostart, the whole user systemd
#     configuration, environment.d, all of Plasma's workspace configuration (env and shutdown
#     scripts), KWin's configuration and scripts, fish's configuration, ~/.profile, ~/.bashrc,
#     ~/.bash_profile, and the per-user systemd unit, D-Bus service and Flatpak-exported unit
#     folders). A test that wrote a real "start at login" entry, or started a service, would
#     otherwise run OUTSIDE the wall with the real monitor. A listed path that does not exist is
#     NOT covered: bubblewrap can only cover what is there.
#   - your shell's own programs: ~/.local/bin and cargo's bin folder (both usually early on PATH)
#     are read-only, so a program dropped there cannot run outside the wall later; so are cargo's
#     own config files in its home folder (config.toml and the older name, config), when they
#     exist. NOT covered: a .cargo/config.toml in the project or in any folder above it, which
#     cargo also reads.
#   - power: the system bus socket is masked (when it is at /run/dbus/system_bus_socket), so
#     nothing inside can ask logind to power off, reboot or suspend
#   - the project's record: this tools/ folder and the project's git folder are read-only inside
#     (in a git worktree too: git is asked where the real folders are), and so is every path
#     listed in an optional file `extra-read-only` beside this script (one path per line,
#     relative to the project folder; a line starting with # is a comment)
# What stays open: everything else on the filesystem (your home folder included, with whatever
# keys and logins are in it), the GPU, the Wayland display and the network.
# This guards against accidents, not against a hostile program: the Wayland socket is open.
set -e
NV=""
for n in /dev/nvidia*; do [ -c "$n" ] && NV="$NV --dev-bind $n $n"; done
# From here on nothing is expanded as a file-name pattern: several lists below are put on the
# command line unquoted, and a path holding * ? or [ must stay the path it is.
set -f
# A path with a space, a tab or a line break would split in the command line below, so it stops
# the wall instead.
plain() {
  case "$1" in *[[:space:]]*) echo "run-walled: path with a space not supported: $1" >&2; exit 1 ;; esac
}
W=$(dirname "$(readlink -f "$0")")
TOOLS=$(dirname "$W")
PRJ=$(dirname "$TOOLS")
CFG=${XDG_CONFIG_HOME:-$HOME/.config}
DAT=${XDG_DATA_HOME:-$HOME/.local/share}
CARGO=${CARGO_HOME:-$HOME/.cargo}
UIDRT=/run/user/$(id -u)
RT=${XDG_RUNTIME_DIR:-$UIDRT}
plain "$W"
plain "$RT"
# The runtime folder's sockets, masked in both places they can be.
RTS=$RT
[ "$UIDRT" = "$RT" ] || RTS="$RT $UIDRT"
MASK=""
for r in $RTS; do
  if [ -e "$r/bus" ]; then MASK="$MASK --ro-bind $W/masked-socket $r/bus"; fi
  if [ -d "$r/at-spi" ]; then MASK="$MASK --tmpfs $r/at-spi"; fi
  if [ -d "$r/systemd" ]; then MASK="$MASK --tmpfs $r/systemd"; fi
done
# Adds one path to the read-only list when it exists.
RO=""
ro() {
  plain "$1"
  if [ -e "$1" ]; then RO="$RO --ro-bind $1 $1"; fi
}
for d in "$CFG/autostart" "$CFG/autostart-scripts" "$CFG/kdedefaults" "$CFG/systemd" \
         "$CFG/environment.d" "$CFG/plasma-workspace" "$CFG/fish" "$CFG/kwinrc" \
         "$HOME/.profile" "$HOME/.bashrc" "$HOME/.bash_profile" "$HOME/.local/bin" \
         "$CARGO/bin" "$CARGO/config.toml" "$CARGO/config" "$DAT/systemd" "$DAT/dbus-1" \
         "$DAT/kwin/scripts" "$DAT/flatpak/exports/share/systemd" "$PRJ/.git"; do
  ro "$d"
done
# In a git worktree `.git` is only a pointer file and the real folders are elsewhere; git says
# where. Outside a git checkout (an unpacked archive) it says nothing and nothing is added.
GITDIRS=$(git -C "$PRJ" rev-parse --path-format=absolute --git-dir --git-common-dir 2>/dev/null || true)
while IFS= read -r g; do
  if [ -n "$g" ]; then ro "$g"; fi
done <<EOF
$GITDIRS
EOF
if [ -f "$W/extra-read-only" ]; then
  CR=$(printf '\r')
  while IFS= read -r p || [ -n "$p" ]; do
    p=${p%"$CR"}
    case "$p" in ""|"#"*) continue ;; esac
    ro "$PRJ/$p"
  done < "$W/extra-read-only"
fi
SYSBUS=""
[ -e /run/dbus/system_bus_socket ] && SYSBUS="--ro-bind $W/masked-socket /run/dbus/system_bus_socket"
# Inside, kscreen-doctor-guard IS /usr/bin/kscreen-doctor and cannot find this folder from its
# own name, so WALL_REAL_KSCREEN_DOCTOR tells it where the real program is bound.
exec bwrap --dev-bind / / --dev /dev --unshare-pid --proc /proc \
  --dev-bind /dev/dri /dev/dri --dev-bind /dev/shm /dev/shm $NV \
  --ro-bind "$TOOLS" "$TOOLS" $RO \
  --ro-bind /usr/bin/kscreen-doctor "$W/real-kscreen-doctor" \
  --ro-bind "$W/kscreen-doctor-guard" /usr/bin/kscreen-doctor \
  --setenv WALL_REAL_KSCREEN_DOCTOR "$W/real-kscreen-doctor" \
  $MASK $SYSBUS \
  --unsetenv DBUS_SESSION_BUS_ADDRESS \
  --die-with-parent -- /usr/bin/dbus-run-session --config-file="$W/private-bus.conf" -- "$@"
