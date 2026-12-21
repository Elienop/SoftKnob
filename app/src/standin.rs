//! A private stand-in pair for `ddcutil` and `kscreen-doctor`, used by `--self-test`
//! and by `--screenshot`. The app hands it to the engine directly through
//! `ddcutil::Programs` - there is no environment variable that can swap the real
//! app's programs, and screenshots show realistic values without ever reaching the real
//! monitor.
//!
//! The folder is created fresh under `$XDG_RUNTIME_DIR` (0700, name unique per create
//! by pid + a nanosecond stamp + a sequence number so two runs, or a run after a killed
//! one, never collide, creation fails if it exists - never a fixed name in shared /tmp),
//! and is removed afterwards. Its `state/` subfolder is created HERE, so a self-test
//! toggle write can never silently miss its folder (an earlier version left the creation
//! to the fake's first call: the `pause` writes failed with NotFound behind `let _ =`,
//! and the `order` and `shutdown` steps quietly ran without their pause). The fake
//! reports bus **99**, which did not exist on the machine this was measured on, so a bug
//! that reached the real binary would find no bus there to write to. Teardown note: the
//! engine's Drop only clears a run flag and does not join; the worker sees the flag once
//! its current job ends, at its next wait (waits are capped at 500 ms). The fake's calls
//! are separate processes and finish on their own, which is what `shutdown` measures.
//!
//! What the fake ddcutil models (the panel's measured behaviour, from live runs against
//! the real monitor):
//! * `detect`: the LG section first, then an `Invalid display` section whose fields
//!   must NOT overwrite the LG's;
//! * `capabilities`: real names, e.g. `Feature: C0 (Display usage time)`;
//! * `getvcp`: the live values of this panel, and the mode-list registers `0x15`,
//!   `0x45`, `0x4D`, `0x4E`, `0x4F` and `0xF4` **byte for byte** as answered on the
//!   real panel at 2026-12-17 20:15: mask in the CURRENT field, maximum field the
//!   `0xFFFF` placeholder;
//! * the input source (0x60), as the real panel: the capability string lists it with its
//!   four inputs and `getvcp 60` answers `x0f`, and a WRITE of it is ignored - exit 0, the
//!   value stays `x0f` (measured 2026-12-20: `setvcp 60 18` sent, input unchanged). The
//!   app has no input control, so it must never read or write it; the stand-in keeps
//!   answering so that the `act`, `lgrefresh` and `screenpage` steps check the app ignores
//!   a code the monitor still advertises;
//! * `setvcp`: brightness/colour-preset and Volume keep what they are told;
//!   the input source (0x60), contrast, sharpness and the R/G/B gains answer OK and then
//!   *keep their old value* - exactly what the panel does in LG's Calibration 2 mode.
//!   Volume keeps the value it is sent: the live test on the real panel (2026-12-18)
//!   sent 99 and 97 and read 97, and so does this stand-in;
//! * every call logs a second line when it ENDS (`... done`): counting those proves
//!   a call finished, where a single line printed at the START would prove only that
//!   one began;
//! * check-only toggles, written as files by the self-test into the state folder
//!   it owns (and verified by the step that writes them):
//!   `15.refuse` - `setvcp 15` fails (exit 5, no change) and reads of the mode
//!   answer `VCP 15 ERR`;
//!   `15.readfail` - the write succeeds but every read of the mode answers
//!   `VCP 15 ERR` (the engine's "answered but refused" arm);
//!   `15.readerr` - the write succeeds; a getvcp of EXACTLY the one
//!   code 15 exits non-zero with no `VCP` line while batch reads still answer -
//!   the whole-check-read-failure arm (`Err(e)`) a real ddcutil produces (a
//!   single-code `getvcp 15` on this panel really does exit non-zero);
//!   `pause` - every getvcp AND every setvcp waits one second: the ordering and
//!   shutdown probes. Pausing setvcp is what lets `shutdown` prove a WRITE
//!   is never cut off halfway, not just a read.
//!   `noanswer` - every getvcp exits non-zero with no `VCP` line: the engine's
//!   "did not answer the last read" arm, so `oneread` can show a failed read ends the
//!   window's wait for a raise's focus.
//!
//! The real app never creates any of these.

use std::fs;
use std::path::{Path, PathBuf};

use crate::ddcutil::Programs;

pub struct StandIn {
    dir: PathBuf,
    pub programs: Programs,
}

/// Monotonic per-create counter, so each stand-in folder is unique even when the
/// process id repeats.
static STANDIN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl StandIn {
    /// Create the private folder and write both stand-ins into it.
    pub fn create() -> Result<StandIn, String> {
        let run = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|s| !s.is_empty())
            .ok_or("XDG_RUNTIME_DIR is unset - no private folder for the stand-in")?;
        Self::create_in(Path::new(&run))
    }

    /// The same fresh folder, made inside `base` instead of `$XDG_RUNTIME_DIR`. The
    /// self-test's quit child (`quitmin`, `quitsweep`) makes its stand-in inside its parent's
    /// own stand-in folder, because the child is usually ended by the Quit watchdog (`_exit`,
    /// so this `Drop` never runs), and the parent's `Drop` then removes both - when the parent
    /// ends normally; a killed parent leaves both (measured: 18 KB, 0700). The
    /// folder is still created fresh (0700, fails if the name exists) and the fakes are written
    /// by this process, so what runs is always them. Whether `base` itself is private is the
    /// caller's choice: the self-test passes its own fresh 0700 folder.
    pub fn create_in(base: &Path) -> Result<StandIn, String> {
        // Name the folder by something that is unique to THIS stand-in, not just to this
        // process. Inside a sandbox that unshares the PID namespace (`--unshare-pid`) the
        // process id is always the same small number, and the runtime directory
        // is shared, so two runs at once collided on `softknob-standin-<pid>`
        // ("File exists"), and a killed run (whose `Drop` never removed the folder) blocked
        // every later one. A per-create sequence number plus a nanosecond stamp makes each
        // stand-in folder distinct even within one process and across a restart.
        let seq = STANDIN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = base.join(format!(
            "softknob-standin-{}-{}-{}",
            std::process::id(),
            nanos,
            seq
        ));
        // A fresh, private directory: `create` (not create_dir_all) fails if anything
        // already owns the name, and 0700 means only this user can read or swap files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        #[cfg(not(unix))]
        return Err("the stand-in is only built for Linux".into());

        // The toggle folder exists from the start. If it were left to the fake's first
        // call to create it, every toggle write before that would fail with NotFound
        // behind a `let _ =`, and `order` and `shutdown` would run their probes with the
        // pause silently off.
        fs::create_dir(dir.join("state")).map_err(|e| format!("state: {e}"))?;

        let fake = dir.join("ddcutil");
        fs::write(&fake, FAKE_DDCUTIL).map_err(|e| format!("{}: {e}", fake.display()))?;
        let kscreen = dir.join("kscreen-doctor");
        fs::write(&kscreen, FAKE_KSCREEN).map_err(|e| format!("{}: {e}", kscreen.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
            fs::set_permissions(&kscreen, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        Ok(StandIn {
            dir: dir.clone(),
            programs: Programs {
                ddcutil: fake,
                kscreen,
            },
        })
    }

    pub fn call_log(&self) -> String {
        fs::read_to_string(self.dir.join("calls.log")).unwrap_or_default()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const FAKE_DDCUTIL: &str = r#"#!/bin/sh
# Stand-in for ddcutil, written by SoftKnob's own --self-test/--screenshot into a
# private 0700 folder. It finds its state next to itself ($0), not from any variable.
D=$(dirname "$0")
S="$D/state"
# The state folder is made by StandIn::create. A call
# that finds it gone (the stand-in was removed while a call was still on its way)
# stops here instead of `mkdir -p` bringing the removed folder back to life.
[ -d "$S" ] || exit 70
ORIG="$*"
printf '%s\n' "$ORIG" >> "$D/calls.log"
# A second line WHEN THE CALL ENDS, with its duration. The first line is printed
# at the START, so counting it proves a call began, never that it finished -
# "none cut off halfway" would be unprovable. Done lines start with hash-done
# so every count of CALL lines filters them out.
T0=$(date +%s%3N)
finish() { printf '#done %s ms: %s\n' "$(( $(date +%s%3N) - T0 ))" "$ORIG" >> "$D/calls.log"; exit "$1"; }

# Skip the flags the app passes; remember which, so the test can grep the log line.
while [ "$1" = "--bus" ] || [ "$1" = "--terse" ] || [ "$1" = "--noverify" ] || [ "$1" = "--permit-unknown-feature" ]; do
  if [ "$1" = "--bus" ]; then shift 2; else shift; fi
done
cmd="$1"; shift

answer() {  # $1 = code as printed, rest = the default reply line (without "VCP <code>")
  c="$1"; shift
  if [ "$c" = "15" ] && { [ -f "$S/15.refuse" ] || [ -f "$S/15.readfail" ]; }; then
    # check-only toggles: the picture mode answers an error
    printf 'VCP 15 ERR\n'
    return
  fi
  if [ -f "$S/$c.v" ]; then
    # setvcp stores decimal values; render them back in the field form this code uses.
    v=$(cat "$S/$c.v")
    case "$c" in
      # Volume (62) keeps exactly what it is sent, like the real panel (live test
      # 2026-12-18: sent 99 and 97, read 97, no lock).
      10|12|16|18|1A|62|87) printf 'VCP %s C %s 100\n' "$c" "$v" ;;
      15) printf 'VCP %s CNC x00 xff x%02X x%02X\n' "$c" $((v / 256)) $((v % 256)) ;;
      *) printf 'VCP %s SNC x%02X\n' "$c" "$v" ;;
    esac
  else
    printf 'VCP %s %s\n' "$c" "$*"
  fi
}

case "$cmd" in
  detect)
    printf 'Display 1\n   I2C bus:  /dev/i2c-99\n   DRM_connector:           card1-HDMI-A-1\n   EDID synopsis:\n      Mfg id:               GSM - LG Electronics\n      Model:                SELFTEST MONITOR\n      Product code:         40588  (0x9e8c)\n      Manufacture year:     2023,  Week: 1\n   VCP version:         2.1\n\nInvalid display - not a valid display\n/dev/i2c-3 (/sys/class/drm/card0-HDMI-A-2/ddc):\n   I2C bus:  /dev/i2c-3\n   DRM connector:           None\n   EDID synopsis:\n      Mfg id:               SAM\n      Model:\n      Product code:         34708  (0x8774)\n'
    finish 0 ;;
  capabilities)
    printf 'Model: SELFTEST\nMCCS version: 2.2\nVCP version: 2.1\nProtocols:\n       MCCS - 2.2\nCapabilities (16)\n   Feature: 02 (New Control Value)\n   Feature: 10 (Brightness)\n   Feature: 12 (Contrast)\n   Feature: 14 (Select color preset)\n      Values:\n         05: 6500 K\n         08: 9300 K\n         0b: User 1\n   Feature: 16 (Video gain: Red)\n   Feature: 18 (Video gain: Green)\n   Feature: 1A (Video gain: Blue)\n   Feature: 60 (Input Source)\n      Values:\n         11: HDMI-1\n         12: HDMI-2\n         0f: DisplayPort-1\n         10: DisplayPort-2\n   Feature: 62 (Audio speaker volume)\n   Feature: C0 (Display usage time)\n   Feature: C9 (Firmware revision level)\n   Feature: F7 (Manufacturer specific feature)\n      Values: 00 01 02 03 (interpretation unavailable)\n'
    finish 0 ;;
  setvcp)
    # `pause` slows WRITES too, so `shutdown` can be dropped in the
    # middle of a real setvcp and prove the write is never cut off halfway.
    [ -f "$S/pause" ] && sleep 1
    code="$1"; value="$2"
    case "$code" in
      15)
        # check-only toggle (mode-refuse self-test): the picture mode write fails
        # outright, like a panel that will not take the mode.
        if [ -f "$S/15.refuse" ]; then
          printf 'Error writing VCP feature: access failure\n' >&2
          finish 5
        fi
        # A mode write the panel ACCEPTS but does not switch -
        # it answers its OLD mode (the default 0x13) when read back. Succeed (exit 0,
        # no --noverify verify here) but store nothing, so `getvcp 15` disagrees.
        # This is the only way to reach the engine's "monitor kept its current
        # picture mode" arm (`0x15` check-back Ok(r) => readback Some(got) != value).
        if [ -f "$S/15.keepmode" ]; then
          finish 0
        fi
        printf '%s\n' "$value" > "$S/$code.v" ;;
      # These stay what they are, whatever is written: exactly how the real panel
      # behaves in LG's Calibration 2 mode. Exit 0 - like the real
      # ddcutil with --noverify - so the app's single read-back is what notices.
      12|16|18|1A|60|87|F9) finish 0 ;;
      *) printf '%s\n' "$value" > "$S/$code.v" ;;
    esac
    finish 0 ;;
  getvcp)
    # check-only toggle (ordering probe): every read waits a second, so the
    # self-test can queue jobs while this engine call is still in flight.
    [ -f "$S/pause" ] && sleep 1
    # check-only toggle (`oneread`): the whole read fails, as a monitor that
    # does not answer at all - non-zero, no VCP line, so ddcutil::getvcp answers Err.
    if [ -f "$S/noanswer" ]; then
      printf 'Error reading VCP feature: access failure\n' >&2
      finish 1
    fi
    # A getvcp of EXACTLY the one code 15 fails as a
    # whole - non-zero, no VCP line, like real ddcutil refusing this code on the
    # bus (a single-code read of it was measured exiting non-zero).
    # Batch reads keep answering, so this isolates the engine's check-back
    # `Err(e)` arm from the "VCP 15 ERR" arm.
    if [ "$#" = "1" ] && [ "$1" = "15" ] && [ -f "$S/15.readerr" ]; then
      printf 'Error reading VCP feature: access failure\n' >&2
      finish 1
    fi
    for c in "$@"; do
      C=$(printf '%s' "$c" | tr 'abcdef' 'ABCDEF')
      case "$C" in
        10) answer "$C" "C 100 100" ;;
        12) answer "$C" "C 70 100" ;;
        14) answer "$C" "SNC x0b" ;;
        15) answer "$C" "CNC x00 xff x00 x13" ;;
        16) answer "$C" "C 50 100" ;;
        18) answer "$C" "C 50 100" ;;
        1A) answer "$C" "C 50 100" ;;
        60) answer "$C" "SNC x0f" ;;
        62) answer "$C" "C 100 100" ;;
        87) answer "$C" "C 50 100" ;;
        # 2E (the alternative Black-Stabilizer code LG's OnScreen Control for Windows
        # reads on flagged panels) has NO case on purpose: the real panel refuses it (a
        # read-only probe answered ERR), so it falls through to ERR like any unknown
        # code. The app never reads it (NOT_POLLED) and has no row for it.
        02) answer "$C" "C 0 100" ;;
        52) answer "$C" "C 0 100" ;;
        8D) answer "$C" "SNC x02" ;;
        AC) answer "$C" "C 156 255" ;;
        AE) answer "$C" "C 240 255" ;;
        C0) answer "$C" "C 1587 65535" ;;
        C9) answer "$C" "C 10 255" ;;
        # Byte for byte the 2026-12-17 20:15 replies of the real panel:
        # mask in CURRENT, the
        # maximum field is LG's 0xFFFF placeholder.
        4D) answer "$C" "CNC xff xff x80 x02" ;;
        4E) answer "$C" "CNC xff xff x40 x0c" ;;
        4F) answer "$C" "CNC xff xff x1b x82" ;;
        45) answer "$C" "CNC xff xff x00 x00" ;;
        69) answer "$C" "CNC xff xff x19 x64" ;;
        72) answer "$C" "CNC xff xff x78 x00" ;;
        7A) answer "$C" "C 240 65535" ;;
        F4) answer "$C" "CNC xff xff x00 x06" ;;
        F5) answer "$C" "CNC x00 xff x00 x02" ;;
        F6) answer "$C" "CNC x00 xff x00 xff" ;;
        F7) answer "$C" "CNC x00 xff x00 xff" ;;
        F8) answer "$C" "CNC x00 xff x00 x01" ;;
        F9) answer "$C" "CNC x00 xff x00 x32" ;;
        FA) answer "$C" "CNC x00 xff x00 xff" ;;
        FE) answer "$C" "CNC x00 xff x00 x0d" ;;
        EF) answer "$C" "CNC x00 xff x02 x14" ;;
        FD) printf 'VCP FD ERR\n' ;;
        *) printf 'VCP %s ERR\n' "$C" ;;
      esac
    done
    finish 0 ;;
esac
finish 0
"#;

const FAKE_KSCREEN: &str = r#"#!/bin/sh
# Stand-in for kscreen-doctor (see FAKE_DDCUTIL for the rules). The colour codes and the
# inline "Modes:" line mirror real `kscreen-doctor -o` output (KDE Plasma 6), including
# a second output listed AFTER the LG - the app must still show the LG's own mode.
D=$(dirname "$0")
printf 'kscreen-doctor %s\n' "$*" >> "$D/calls.log"
case "$1" in
  -o)
    printf '\033[01;32mOutput: \033[0;0m1 HDMI-A-1 softknob-standin\n'
    printf '\t\033[01;32menabled\033[0;0m\n'
    printf '\t\033[01;32mconnected\033[0;0m\n'
    printf '\t\033[01;34mModes: \033[0;0m 1:1920x1080@59.96  7:\033[01;32m3440x1440@239.99*\033[0;0m  8:3440x1440@143.98\n'
    printf '\033[01;32mOutput: \033[0;0m2 HDMI-A-2 other-screen\n'
    printf '\t\033[01;34mModes: \033[0;0m 12:1920x1080@60.00*\n'
    exit 0 ;;
  --dpms)
    exit 0 ;;
esac
exit 0
"#;
