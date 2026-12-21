//! SoftKnob - one LG monitor, from KDE's system tray.
//!
//! Modes:
//! * no options: the normal app (window + tray).
//! * `--screenshot <file.png>`: run against the app's own stand-in (no real monitor is
//!   touched), open without taking focus, wait for the state the picture is named after
//!   (a first reading; with `--lockdemo` the lock) - `SHOT_AT_FRAME` is only the cap's
//!   floor, not a frame count to draw - save the window as a PNG to that file and exit. The
//!   tray is not started in this mode, so a check never adds an icon to the user's panel.
//!   `--start-page <name>` and `--window <WxH>` choose what the picture shows
//!   (monitor|screen|profiles|settings|advanced).
//! * `--self-test <file.json>`: prove the loop works against the same stand-in and
//!   write the results out. It never talks to `io.github.elienop.SoftKnob` (a running copy
//!   of the app keeps that name); its single-instance check runs on a private bus
//!   name instead (tray::single_instance_probe), and its profiles and autostart files
//!   live in the stand-in's private folder.
//! * `--hidden`: start with no window at all, only the tray.
//!
//! Window lifecycle on KDE Plasma 6 / Wayland:
//! * winit 0.30.13 cannot hide or re-show a window: `set_visible` is empty on Wayland
//!   ("Not possible on Wayland", platform_impl/linux/wayland/window/mod.rs:252-255).
//! * eframe 0.31.1, however, reuses its winit event loop across `run_native` calls in
//!   the same process ("We reuse the event-loop so we can support closing and opening
//!   an eframe window multiple times", eframe-0.31.1/src/native/run.rs:50-51).
//! * So this main() does exactly that: closing the window ends one `run_native` call;
//!   the engine thread and the tray stay alive; the next tray click calls
//!   `run_native` again. Quit - from the tray menu, or from anywhere once the tray is
//!   gone - really exits the process.
//! * Quit while the window is minimised: eframe ends a window session
//!   only from painted frames - a Close takes two (the frame that sends it, then the next
//!   one, which reads it: eframe-0.31.1 src/native/glow_integration.rs:720,732,745;
//!   epi_integration.rs:270,286-295; egui-winit-0.31.1 src/lib.rs:1352-1353) - and a
//!   minimised window's frame stalls. On the NVIDIA driver this was measured with, the main
//!   thread waits INSIDE `eglSwapBuffers` for the compositor's answer, which the self-test's hidden
//!   KWin never gave a minimised window (seen under gdb: glutin `swap_buffers` ->
//!   libEGL_nvidia -> libnvidia-egl-wayland2 -> `wl_display_dispatch_queue` -> `ppoll`).
//!   So a command from the tray can go unseen, or be seen by one frame whose Close then
//!   never runs. A small watchdog ends the process 500 ms after every tray Quit unless it
//!   has ended by then (`QUIT_WATCHDOG_MS`, `start_quit_watchdog`) - with `_exit` (with
//!   `exit` it deadlocked against that waiting swap, and on the desktop it crashed or
//!   printed a display error), and without any stand-down: a watchdog that a frame's sight
//!   of the Quit stood down would, after a stall before the second frame, leave a process
//!   that ignored every later Quit. Measured: 517-519 ms, exit 0 (`quitmin`); 0.52 s on
//!   the desktop.
//! * Single instance: the tray thread owns the D-Bus name `io.github.elienop.SoftKnob`
//!   (see tray.rs); a second copy rings the first one's `Show` (a no-reply call)
//!   and exits, having read nothing from the monitor. It first sends the launcher's
//!   activation token, when it was given one that passes the bounds, so the first copy can
//!   bring its window forward as from a tray click; its one line says whether it SENT a
//!   token - not whether the first copy used it, which a no-reply call cannot tell. A copy
//!   that cannot tell whether another copy runs - a bus error on the claim, or no
//!   session bus at all - exits with the reason instead of running unguarded: no `ddcutil`
//!   job is queued, and no monitor setting is read or written, until this copy owns the
//!   name. (One thing is not held back: `/Menu` is served before the claim, so a tray
//!   "Screen off" event sent straight to a copy in the milliseconds before its verdict
//!   would run `kscreen-doctor --dpms off`.) Owning the name is the whole verdict; the
//!   tray icon is registered afterwards, whenever the tray watcher is ready (tray.rs
//!   `keep_in_tray`). A `--hidden` start with no icon yet stays - exiting would leave the
//!   user with no app at a login where KDE's watcher is slow - and is reachable through a
//!   second start's doorbell; closing a window while no icon is up quits, as with no tray.

mod activate;
mod codes;
mod ddcutil;
mod engine;
mod pages;
mod profiles;
mod selftest;
mod standin;
mod tray;
mod ui;

use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;

/// The frame count that opens a check picture's cap: the picture waits for its STATE
/// (a first reading; the lock under `--lockdemo`; a finished `--poke` script) and is taken
/// a few frames after it, and the run gives up and reports a missing picture only
/// 2,000 frames after this number (ui.rs `drive_check_picture`). It is not "frames to draw".
const SHOT_AT_FRAME: usize = 120;

/// How long after a tray Quit the watchdog ends the process (unless it has ended by then).
/// A MINIMISED window's frame stalls - it waits inside the driver's `eglSwapBuffers`, for a
/// compositor answer a minimised window does not get in time (`start_quit_watchdog` has the
/// stacks) - so its loop may never finish the Close, and this watchdog is the minimised
/// path's only way out. A longer wait (1200 ms) felt slow. Ending the process early loses
/// nothing that was saved (`start_quit_watchdog` says why). An open window is woken at once
/// (`deliver_tray_cmd`) and its session ends two frames later (1-11 ms in the self-test),
/// and the closed-to-tray park loop wakes at once, so in both the process has ended on its
/// own long before this (0.21 s and 0.06 s on the desktop).
const QUIT_WATCHDOG_MS: u64 = 500;

/// Defense in depth, failing CLOSED. The name claim itself carries NO D-Bus method timeout:
/// a per-connection `method_timeout` (zbus's builder option; a 3 s one was tried) would time
/// out the CLAIM too, and a slow answer would turn into "unknown" = "go ahead". But main's
/// WAIT for the tray thread's first verdict gets a deadline, because a bus daemon that accepts the socket and then never answers (wedged
/// kdbus state, a hung broker) would otherwise leave a SILENT frozen process forever - safe
/// for the monitor (no `ddcutil` job is queued before the verdict) but indistinguishable
/// from a working hidden copy. Missing the deadline is treated exactly like every other
/// non-owner verdict: exit with the reason, run no `ddcutil` and read no setting.
/// The verdict is the claim's answer alone, so this deadline bounds only what the bus daemon
/// answers itself - the connection (handshake, `Hello`) and `RequestName`. The tray watcher
/// is not inside it: waiting for the watcher inside this deadline ended a copy at a real
/// login, where KDE's watcher took about 30 s (measured 2026-12-21). The watcher is waited
/// for without any deadline, after the verdict (tray.rs `keep_in_tray`).
/// A start with no session bus at all DOES happen - inside a sandbox whose runtime folder
/// has no `bus` socket. zbus picks exactly ONE address, not a fallback chain
/// (zbus-5.19.0 src/address/mod.rs:67-81): `DBUS_SESSION_BUS_ADDRESS` if it is set (even
/// when nothing answers there), otherwise `$XDG_RUNTIME_DIR/bus`, and `/run/user/<euid>/bus`
/// only when `XDG_RUNTIME_DIR` is unset. If that one address does not answer,
/// `Connection::session()` fails in milliseconds, the verdict is `Failed`, and this copy
/// exits with the reason without touching the monitor - this deadline is not involved. On a
/// systemd desktop the user bus sits at that path. (Live: a second copy with the env vars
/// cleared reached the REAL guard there - `NameTaken`, "Another copy is already running",
/// exit 0, before any monitor work.)
const VERDICT_DEADLINE_MS: u64 = 15_000;

/// The value after a check flag. A word that starts with `--` is the NEXT flag, not a file
/// name (`--screenshot --poke tab:2` would otherwise take `--poke` as the name of the
/// picture, start the stand-in, and fail late); the caller treats `None` as "the
/// flag has no value" and refuses with exit 2.
fn value_of(args: &[String], flag: &str) -> Option<PathBuf> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .filter(|v| !v.starts_with("--"))
        .map(PathBuf::from)
}

/// Flags that stand alone, and flags that carry one value: the whole list of what this app
/// understands, so a misspelled check flag can never fall through to the real app (a check
/// flag the app ignored once started the real app by accident).
const BARE_FLAGS: [&str; 7] =
    ["--help", "-h", "--hidden", "--lockdemo", QUIT_CHILD_FLAG, RELAUNCH_CHILD_FLAG, HIDDEN_CHILD_FLAG];
const VALUE_FLAGS: [&str; 5] = ["--screenshot", "--self-test", "--start-page", "--window", "--poke"];

/// The self-test's `quitmin` and `quitsweep` steps start this program again as
/// `--self-test <folder> --quit-child`, so the tray Quit's watchdog - which ends the
/// process - can be checked in a process of its own. The flag is accepted only on a command
/// line that also holds `--self-test` (before or after it): on any other line `check_args`
/// refuses it like an unknown word, before anything exists.
const QUIT_CHILD_FLAG: &str = "--quit-child";

/// The self-test's `relaunch` step starts this program again as
/// `--self-test <name> --relaunch-child` with a launcher's token in its environment, to play a
/// second start against the step's own first copy, which holds the private bus name `<name>`.
/// The child runs only the tray thread's real second-copy path (`tray::spawn`) - no engine, no
/// window, no stand-in - and refuses any name outside `selftest::RELAUNCH_NAME_PREFIX`, so it
/// can never ring the real app's doorbell. Accepted only beside `--self-test`, as
/// `QUIT_CHILD_FLAG`.
const RELAUNCH_CHILD_FLAG: &str = "--relaunch-child";

/// The self-test's `traylate` and `trayslow` steps start this program again
/// as `--self-test <folder> --hidden-child` to play a start at login. The child runs THIS file's
/// own start, from the verdict to the park loop, as `--hidden` (the child is given the real
/// `--hidden` too, and main decides "hidden" from that flag alone; `--hidden-child` without it
/// is refused) - with two substitutions, as the
/// screenshot mode makes them: the stand-in it creates inside `<folder>` (never
/// `/usr/bin/ddcutil`, never the user's files), and private bus names in place of the app's and
/// the tray watcher's (`selftest::hidden_child_names`), so it can never claim
/// `io.github.elienop.SoftKnob` or register with KDE's watcher, on any bus. Accepted only beside
/// `--self-test`, as `QUIT_CHILD_FLAG`; refused with `--screenshot`, and without `--hidden`.
const HIDDEN_CHILD_FLAG: &str = "--hidden-child";

/// `Err(the first argument this app does not know)`, or `Ok`. Arguments are the process's
/// own (`args[0]` is the program name and is skipped). A known value flag takes the word
/// after it as its value unless that word starts with `--` (then it is the next flag and
/// the value is missing: the flag's own check says so). A pure function, so the self-test
/// pins it (`flags` step).
fn check_args(args: &[String]) -> Result<(), String> {
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        if (a == QUIT_CHILD_FLAG || a == RELAUNCH_CHILD_FLAG || a == HIDDEN_CHILD_FLAG)
            && !args.iter().skip(1).any(|x| x == "--self-test")
        {
            return Err(format!(
                "unknown argument {a:?} (it exists only inside a --self-test run)"
            ));
        }
        if BARE_FLAGS.contains(&a) {
            i += 1;
        } else if VALUE_FLAGS.contains(&a) {
            i += if args.get(i + 1).is_some_and(|v| !v.starts_with("--")) { 2 } else { 1 };
        } else {
            return Err(format!("unknown argument {a:?}"));
        }
    }
    Ok(())
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// `--window 3440x1440`: the picture a check takes (default size and maximised).
fn window_size(args: &[String]) -> Option<(f32, f32)> {
    let text = args
        .iter()
        .position(|a| a == "--window")
        .and_then(|i| args.get(i + 1))
        .cloned()?;
    let (w, h) = text.split_once(['x', 'X', ','])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Wraps the persistent `ui::App` for one `run_native` session: the App lives in the
/// holder while no window is open, and this shim moves it in and out. On drop (the
/// event loop ended, by close button, Quit, or screenshot finish) the App goes back
/// to the holder.
struct Window {
    app: Option<ui::App>,
    holder: Arc<Mutex<Option<ui::App>>>,
    /// This session's window was handed to `activate::ACTIVATOR` (first frame).
    published: bool,
}

impl eframe::App for Window {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if let Some(app) = self.app.as_mut() {
            // Register this window's painter so the engine can wake it.
            {
                let mut slot = app.engine.repaint.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(ctx.clone());
                }
            }
            // From the first frame on, a tray click's activation token goes straight
            // from the tray thread to the compositor for THIS window (activate.rs). `published`
            // is set only when the window's handles were really had and published; when they
            // were not, the module is told so (`cannot`), a click takes the plain-Open path
            // (the window re-reads and asks for attention), and the next frame tries
            // again.
            if !self.published {
                use raw_window_handle::{HasDisplayHandle as _, HasWindowHandle as _};
                match (frame.display_handle(), frame.window_handle()) {
                    (Ok(display), Ok(window)) => {
                        self.published = true;
                        // SAFETY: `publish`'s contract. This is the main thread (eframe runs
                        // `update` on the thread that called `run_native`), inside a frame of the
                        // window these handles belong to (`frame` is that window's, eframe
                        // epi.rs:647-672). What makes the withdraw come in time is not this call
                        // but the order eframe drops things in (activate.rs, module doc "What
                        // makes the `unsafe` code sound"): eframe 0.31.1 drops the root window
                        // only at loop exit (run.rs:217-224, glow_integration.rs:383-393), this
                        // shim before it (glow_integration.rs:62-71), so `Drop` below withdraws
                        // first; `run_window` withdraws again right after `run_native` returns.
                        // Both on this thread. Re-read those sites on any eframe, winit or
                        // calloop bump.
                        unsafe { activate::ACTIVATOR.publish(display.as_raw(), window.as_raw()) };
                    }
                    _ => activate::ACTIVATOR.cannot("the window's display or window handle was not available"),
                }
            }
            app.update(ctx, frame);
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// Hands the engine's input hook on to the App (the `--poke` check aid; a no-op
    /// unless a script was given - ui.rs `Poke`).
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(app) = self.app.as_mut() {
            app.raw_input_hook(ctx, raw_input);
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // The window goes with this session; nothing may point at it any more.
        activate::ACTIVATOR.withdraw();
        if let Some(app) = self.app.take() {
            // A half-answered confirm dialog (profile overwrite)
            // must not survive the window: it would otherwise reappear on the next open,
            // including one triggered over D-Bus.
            let mut app = app;
            app.close_dialogs();
            *app.engine.repaint.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *self.holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(app);
        }
    }
}

fn run_window(
    holder: &Arc<Mutex<Option<ui::App>>>,
    shot_mode: bool,
    size: Option<(f32, f32)>,
) -> Result<(), eframe::Error> {
    let (w, h) = size.unwrap_or((ui::WIN_DEFAULT[0], ui::WIN_DEFAULT[1]));
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(ui::APP_TITLE)
        // The window's own identity. egui-winit 0.31.1 hands `app_id` to
        // winit's `with_name` (egui-winit src/lib.rs:1712-1714), which sets the
        // xdg_toplevel app_id (winit-0.30.13 src/platform_impl/linux/wayland/window/
        // mod.rs:127-130). Without it KDE listed the class as `wayland` with a generic
        // icon. The D-Bus name is reused: dash-free, so an icon
        // lookup cannot fall back to a shorter dash-cut name.
        .with_app_id(tray::APP_BUS_NAME)
        .with_inner_size([w, h])
        .with_min_inner_size(ui::WIN_MIN);
    if shot_mode {
        // A check must not interrupt the person: no focus grab. The window is not
        // pushed to the back on Linux, because there an invisible window stops
        // painting.
        viewport = viewport.with_active(false);
    }
    let holder_for_create = Arc::clone(holder);
    let result = eframe::run_native(
        ui::APP_TITLE,
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(move |cc| {
            ui::apply_style(&cc.egui_ctx);
            let inner = holder_for_create
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            match inner {
                Some(app) => Ok(Box::new(Window {
                    app: Some(app),
                    holder: Arc::clone(&holder_for_create),
                    published: false,
                })),
                None => Err(Box::from("the app is already running - this should not happen")),
            }
        }),
    );
    // The activation path is withdrawn again here (if the launch
    // failed before any Window existed, its Drop never ran), on the main thread, before any
    // later event-loop iteration can free the window (idempotent; the shim's Drop normally
    // did it already).
    activate::ACTIVATOR.withdraw();
    result
}

/// A window session that failed to start - a tray Open after
/// the compositor restarted, say - would otherwise vanish into `let _ =`, and the tray icon's
/// Open would then do nothing with no word anywhere. The error goes to stderr (the autostart
/// unit's journal keeps it), where this app already reports start-up problems. No recovery
/// here: winit 0.30.13 has no reconnect, and the app has no tray note to write to (a tray
/// note is only ever read from the tray thread's start-up messages).
fn report_window_error(result: Result<(), eframe::Error>) {
    if let Err(e) = result {
        eprintln!("Could not open the window: {e}");
    }
}

/// A tray Open or Quit, delivered: queued for whoever runs next - the open window's
/// `App::update` or the parked loop below - and both are woken. The window would otherwise
/// see a Quit only at its next idle repaint (up to 250 ms); the engine's
/// own wake (`engine::wake`, the same call that repaints after an answer) asks for
/// a frame at once. The watchdog is `tray_open_or_quit`'s, not this function's: the
/// self-test's in-process `quit` step delivers through here without ending its own process.
fn deliver_tray_cmd(
    cmd: tray::TrayCmd,
    queue: &Mutex<VecDeque<tray::TrayCmd>>,
    wake: &mpsc::Sender<()>,
    repaint: &engine::Repaint,
) {
    if let Ok(mut q) = queue.lock() {
        q.push_back(cmd);
    }
    let _ = wake.send(());
    engine::wake(repaint);
}

/// What main's tray handler does with an Open or a Quit: it
/// delivers it (`deliver_tray_cmd`) and, for a Quit, starts the watchdog. The self-test's
/// quit child (`selftest::quit_child`, run by `quitmin`, `quitsweep` and `quitclick`) calls
/// this same function, so taking the watchdog out of the Quit path turns those checks red.
///
/// An Open that came with the tray host's activation token first hands the token to
/// the compositor, from this (the tray's) thread, before anything is queued: for the open
/// window at once, or for the next window when none is open (`activate::Activator::activate`,
/// which never waits for the main thread: that one sits in the driver while the window is
/// minimised). The Open is then delivered as `OpenActivated`, so the window does not also ask
/// for attention. With no token, or when this session cannot use one (not Wayland, no
/// xdg-activation), it is the plain Open. A token that came with anything else is
/// dropped here unused.
pub(crate) fn tray_open_or_quit(
    cmd: tray::TrayCmd,
    token: Option<activate::Token>,
    queue: &Mutex<VecDeque<tray::TrayCmd>>,
    wake: &mpsc::Sender<()>,
    repaint: &engine::Repaint,
) {
    let cmd = match (cmd, token) {
        (tray::TrayCmd::Open, Some(token)) => match activate::ACTIVATOR.activate(token) {
            activate::Handed::Sent | activate::Handed::Pending => tray::TrayCmd::OpenActivated,
            activate::Handed::Unavailable => tray::TrayCmd::Open,
        },
        (cmd, _) => cmd,
    };
    deliver_tray_cmd(cmd, queue, wake, repaint);
    if cmd == tray::TrayCmd::Quit {
        start_quit_watchdog();
    }
}

/// Main's tray handler: what the tray thread calls for a
/// click or a menu event, with the activation token the tray host sent with it, if any. One
/// function that both `main` and the self-test's `raise` step build their handler from, so the
/// one place that hands the click's token on - `tray_open_or_quit(cmd, token, ...)` below - is
/// the same code in a normal start and in the check. Passing `None` there instead of `token`
/// turns `raise` red. (`raise` never sends a Quit through the tray and never clicks Screen off;
/// its Quit goes through `deliver_tray_cmd`, so the watchdog this handler starts for a Quit is
/// not reached there.)
pub(crate) fn tray_notify(
    engine_tx: mpsc::Sender<engine::Job>,
    queue: Arc<Mutex<VecDeque<tray::TrayCmd>>>,
    wake: mpsc::Sender<()>,
    repaint: engine::Repaint,
) -> tray::Notify {
    Arc::new(move |cmd: tray::TrayCmd, token: Option<activate::Token>| {
        match cmd {
            // Screen off works even with no window: it goes straight to the engine.
            tray::TrayCmd::ScreenOff => {
                let _ = engine_tx.send(engine::Job::DpmsOff);
            }
            // A window whose frame stalls (minimised Wayland window) may never
            // finish the Close, so a Quit also starts the watchdog. One function, the
            // same one the self-test's quit child calls.
            // An Open's activation token goes to the compositor in there.
            tray::TrayCmd::Open | tray::TrayCmd::OpenActivated | tray::TrayCmd::Quit => {
                tray_open_or_quit(cmd, token, &queue, &wake, &repaint);
            }
        }
    })
}

/// The tray Quit's watchdog: `QUIT_WATCHDOG_MS` after a tray Quit it ends
/// the process from its own thread, unless the process has ended by then. Started only by
/// `tray_open_or_quit`.
///
/// It does not stand down when a frame has seen the Quit. eframe needs two painted frames to
/// end a session after a Close: the frame that
/// sends it only queues `ViewportEvent::Close`, after its swap (eframe-0.31.1
/// src/native/glow_integration.rs:720,732; egui-winit-0.31.1 src/lib.rs:1352-1353), and the
/// next frame reads it, sets `close` and returns `Exit` (epi_integration.rs:270,286-295;
/// glow_integration.rs:745-746). A window minimised between the two never paints the second.
/// Measured in the self-test's hidden KWin: with a watchdog that stood down once a frame had
/// seen the Quit, a Quit 100-200 ms after the minimise hung 6 times in 6, and the process
/// stayed alive, kept the single-instance name, and stood down for every later
/// Quit too. eframe tells app code
/// nothing between the two frames; its first sign that a session is over is `App::on_exit`
/// (epi.rs:189, from `save_and_destroy`, glow_integration.rs:383-393, as the loop exits:
/// run.rs:155,217-223), just before `run_native` returns - and after that nothing is left
/// that is worth waiting for (below). So the watchdog simply always fires: the open-window
/// and closed-to-tray Quits end the process on their own long before it (0.21 s and 0.06 s
/// on the desktop), and anything slower - a stalled Close, or a stalled exit - is cut 500 ms
/// after the Quit.
///
/// It ends the process with `_exit`, not `std::process::exit(0)`: measured on the desktop
/// (2026-12-19) with the window minimised, `exit` made Quit take 2.55 s and crash (SIGSEGV),
/// then 1.55 s with `glutin error: [3008] argument does not name a valid display` on stderr.
/// `exit` runs the
/// C library's exit handlers on the calling thread while every other thread keeps running,
/// and NVIDIA's EGL driver has one. glutin terminates its EGL display on drop only when the
/// driver counts display references (glutin-0.32.3 src/api/egl/display.rs:654-680,695-701)
/// and otherwise leaves it to the driver (:703-742); either way the display is alive while the
/// window runs, so at exit that handler is the driver's teardown.
/// Two stacks show what it met. The desktop crash record: this
/// thread inside `exit` -> libEGL_nvidia -> libnvidia-eglcore -> `ioctl`, while the main
/// thread painted the next frame and crashed in the same driver (`egui_glow`
/// `prepare_painting`). The self-test's hidden KWin, under gdb: `exit` never returned at all -
/// the handler waits in libnvidia-egl-wayland2 for a lock (`pthread_rwlock_wrlock`) while
/// the main thread, the only other thread inside the driver, sits inside `eglSwapBuffers`
/// (down in the same library) waiting for the minimised window's frame. A deadlock for as
/// long as that swap waits: past the self-test's 10 s there; on the desktop the wait ended
/// within 1-2 s (what ended it was not measured), and the teardown then ran under a main
/// thread that went on painting. `_exit` ends every thread at once and runs no handler, so
/// no other code runs in the process after this point. Nothing that was saved or promised is
/// lost by skipping them: nothing is saved at exit (profiles and the login entry are written
/// when changed, in a frame, both through tmp + rename),
/// the tray run prints nothing to stdout after start-up (stderr is unbuffered), a ddcutil
/// call already started is its own process and finishes, and the kernel closes the
/// compositor and bus connections.
/// Three things do differ from `exit`, none of them a loss: Rust's stdout flush is skipped
/// (nothing is buffered); NVIDIA's own exit handler is skipped (what it does besides the
/// teardown is not known); and the other threads stop at once instead of running on through
/// the handlers (under `exit` the engine could go on sending an Apply's queued writes for
/// the 1-2 s the handler took).
pub(crate) fn start_quit_watchdog() {
    let _ = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(QUIT_WATCHDOG_MS));
        // SAFETY: POSIX `_exit` ends the process without running anything of it first: it
        // "shall not call functions registered with atexit()", and "Open streams shall not be
        // flushed" (man 3p _exit); since glibc 2.3 it is the `exit_group` system call, which
        // "terminates all threads in the calling process's thread group" (man 2 exit_group).
        // It reads and writes no memory of this program, so no Rust invariant depends on it.
        // (The binding is only declared at libc-0.2.191 src/unix/mod.rs:784.)
        unsafe { libc::_exit(0) };
    });
}

/// After the window's X the app parks in the tray,
/// and the closed window must leave the screen at once. Engine behaviour:
/// eframe 0.31.1 runs each window session with
/// winit's `run_app_on_demand` (eframe src/native/run.rs:315-324) and drops its window
/// at the loop's end (run.rs:217-224, glow_integration.rs:383-394). winit 0.30.13's
/// Wayland `Window::drop` only MARKS the window closed (src/platform_impl/linux/
/// wayland/window/mod.rs:718-723); the toplevel is destroyed when a LATER loop
/// iteration removes it (event_loop/mod.rs:474-480), and after the loop has exited
/// `run_on_demand` does one roundtrip and no iteration (event_loop/mod.rs:203-207).
/// So the closed window stayed mapped with its last picture, nobody read the Wayland
/// socket while parked, and KWin reported "not responding" - until the next session's
/// first iteration swept it (the tray click).
///
/// This uses only that engine behaviour:
/// one more `run_native` whose app creator
/// refuses. Its first iteration creates a window that is never painted (no buffer, so
/// never mapped), the refusal exits the loop, and the same iteration removes BOTH closed
/// windows; `run_on_demand`'s roundtrip then sends the destroy requests. The `close`
/// self-test step pins it (the window is gone from the compositor's list within a second).
fn release_closed_window() {
    let _ = eframe::run_native(
        ui::APP_TITLE,
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title(ui::APP_TITLE)
                .with_app_id(tray::APP_BUS_NAME)
                .with_visible(false)
                .with_active(false),
            ..Default::default()
        },
        Box::new(|_cc| Err(Box::from("release pass: this session opens no window"))),
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // An argument this app does not know ends the run before
    // anything exists - no window, tray, engine, stand-in or D-Bus name.
    if let Err(why) = check_args(&args) {
        eprintln!("{why}. Run with --help to see what this app accepts.");
        std::process::exit(2);
    }

    if flag(&args, "--help") || flag(&args, "-h") {
        print_help();
        return;
    }

    // A check flag with no file name is a mistake, not a
    // request to run the real app on the real monitor. `value_of` returns None when
    // the flag is the last argument, which would otherwise fall through to a normal run.
    // If the flag is present at all, it must carry a value.
    // The one check child that goes on into the app's own start below, with its
    // stand-in folder (HIDDEN_CHILD_FLAG).
    let mut hidden_child: Option<PathBuf> = None;
    if flag(&args, "--self-test") {
        let ControlFlow::Continue(folder) = self_test_modes(&args) else { return };
        hidden_child = Some(folder);
    }

    let shot_path = value_of(&args, "--screenshot");
    let shot_mode = shot_path.is_some();
    let poke_script = check_picture_flags(&args, shot_mode);
    let shot_size = window_size(&args);

    // Screenshot mode runs against the stand-in: check pictures must come from the
    // stand-in, not the real monitor - and the
    // real app always runs /usr/bin/ddcutil with no environment override.
    let stand_in = check_stand_in(shot_mode, hidden_child.as_deref());
    // The hidden child claims and registers with private names, and starts hidden.
    let (app_name, watcher_name) = match hidden_child {
        Some(_) => selftest::hidden_child_names(),
        None => (tray::APP_BUS_NAME.to_string(), tray::WATCHER_NAME.to_string()),
    };
    let hidden = flag(&args, "--hidden");
    let programs = match &stand_in {
        Some(s) => s.programs.clone(),
        None => ddcutil::Programs::system(),
    };

    // The App's file paths: a check mode gets the stand-in's
    // private folder for both profiles and the autostart entry, the way the engine
    // gets its Programs. The user's real files are never loaded or written by a
    // check window.
    let paths = match &stand_in {
        Some(s) => ui::AppPaths {
            profiles: s.dir().join("profiles.json"),
            autostart: s.dir().join("io.github.elienop.SoftKnob.desktop"),
        },
        None => ui::AppPaths::system(),
    };
    if shot_mode {
        // Check pictures show every tab, Diagnostics included: seed the stand-in
        // store (never the user's) with the switch on.
        let _ = std::fs::write(
            &paths.profiles,
            "{\"profiles\":[],\"diagnostics\":true}",
        );
    }

    let engine = engine::Engine::start(programs);
    // Not yet: `engine.send(Job::Detect)` waits for the single-instance verdict
    // (a second copy must not run ddcutil at
    // all before it learns it is the second copy).

    // Tray + single-instance wiring (normal and --hidden modes only).
    let mut tray_rx: Option<mpsc::Receiver<tray::TrayMsg>> = None;
    let mut tray_note = String::from("Tray not started (screenshot mode).");
    // The icon's state, from the tray thread (`None` in screenshot mode: no tray).
    // The icon comes and goes after the verdict.
    let mut icon: Option<tray::TrayIcon> = None;
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let tray_queue: Arc<Mutex<VecDeque<tray::TrayCmd>>> = Arc::new(Mutex::new(VecDeque::new()));
    if !shot_mode {
        let (rx, state) =
            claim_single_instance(&engine, &tray_queue, &wake_tx, &app_name, &watcher_name, &mut tray_note);
        icon = Some(state);
        tray_rx = Some(rx);
    }

    // A `--hidden` start with no icon yet does not end here: it parks below like any hidden
    // start. The tray thread registers the icon when a watcher is ready (tray.rs
    // `keep_in_tray`), and a second start's doorbell opens its window meanwhile. (Exiting
    // would leave the user with no app at all at a login where KDE's tray watcher is slow.)
    // In a session that never has a tray it stays parked until a start from the application
    // menu opens its window, whose close then quits.

    // This copy owns the guard name: the monitor work may start now. Check modes never
    // claim the real name and run against the stand-in.
    engine.send(engine::Job::Detect);

    let wake_rx = Arc::new(Mutex::new(wake_rx));
    let mut app = ui::App::new(engine, Arc::clone(&tray_queue), paths);
    app.tray_rx = tray_rx;
    app.tray_note = tray_note;
    shape_check_window(&mut app, &args, shot_mode, poke_script);

    let holder: Arc<Mutex<Option<ui::App>>> = Arc::new(Mutex::new(Some(app)));

    // A window session that ended (X, or the screenshot's own close) still has a
    // closed window that only the next loop iteration removes; `release_closed_window`
    // runs that iteration before the app parks.
    let mut closed_window_pending = false;
    if hidden && !shot_mode {
        // No window yet: only the tray and the engine. Detection still ran at startup,
        // so the window shows fresh values the moment it appears.
    } else {
        report_window_error(run_window(&holder, shot_mode, shot_size));
        closed_window_pending = true;
    }

    // After the first window session: screenshot mode is done; otherwise park in the
    // tray and re-open on the next tray click, until Quit.
    park_in_tray(&holder, &wake_rx, &tray_queue, &icon, shot_mode, closed_window_pending);

    if let Some(path) = &shot_path {
        finish_screenshot(path, &holder, stand_in);
    }
    // Normal exit: the holder drops the App, which drops the Engine. Engine::drop
    // only clears the run flag: the worker checks it after waits capped
    // at 500 ms, and a ddcutil already sent to the monitor is a separate child
    // process that is never cut off halfway. Quit therefore does not wait on an
    // in-flight read.
}

/// `--help`: the one screen of what this app accepts.
fn print_help() {
    println!(
        "SoftKnob - control one LG monitor (DDC/CI through ddcutil)\n\n\
         \x20 --screenshot <file.png>  wait for the first reading, save a PNG, exit\n\
         \x20 --self-test <file.json>  run the checks and write the result\n\
         \x20 --hidden                 start in the tray only\n\
         \x20 --start-page <name>      monitor|screen|profiles|settings|advanced\n\
         \x20 --window <WxH>           window size (for check pictures)\n\
         \x20 --lockdemo               with --screenshot: show a locked row\n\
         \x20 --poke <script>          with --screenshot: scripted input (tab:N, tabopen:N, scroll:N, drag:Label, hold:Label)\n\
         \x20 --quit-child             with --self-test <folder>: the self-test starts itself with this; not for hand use\n\
         \x20 --relaunch-child         with --self-test <name>: the self-test starts itself with this; not for hand use\n\
         \x20 --hidden-child           with --self-test <folder>: the self-test starts itself with this; not for hand use\n"
    );
}

/// A `--self-test` command line: one of the children the self-test starts, or the self-test
/// itself. `Break` when this run is over and main returns; `Continue(folder)` only for the
/// hidden child, which goes on into main's own start with its stand-in folder.
fn self_test_modes(args: &[String]) -> ControlFlow<(), PathBuf> {
    // The child of the `quitmin` and `quitsweep` steps (`check_args` let
    // `--quit-child` through only because `--self-test` is here). It works in the folder
    // `--self-test` names and returns only if its window session ended by itself
    // (`quitmin` reads that as red; `quitsweep` accepts either way of ending).
    if flag(args, QUIT_CHILD_FLAG) {
        match value_of(args, "--self-test") {
            Some(folder) => {
                selftest::quit_child(&folder);
                return ControlFlow::Break(());
            }
            None => {
                eprintln!("--quit-child needs --self-test <folder>");
                std::process::exit(2);
            }
        }
    }
    // The child of the `relaunch` step - a second start, and nothing else.
    if flag(args, RELAUNCH_CHILD_FLAG) {
        match value_of(args, "--self-test") {
            Some(name) => std::process::exit(selftest::relaunch_child(&name.to_string_lossy())),
            None => {
                eprintln!("--relaunch-child needs --self-test <name>");
                std::process::exit(2);
            }
        }
    }
    // The child of `traylate` and `trayslow` - a start at login, in main after this.
    if flag(args, HIDDEN_CHILD_FLAG) {
        match value_of(args, "--self-test") {
            Some(folder) if !flag(args, "--screenshot") && flag(args, "--hidden") => {
                return ControlFlow::Continue(folder);
            }
            _ => {
                eprintln!("--hidden-child needs --self-test <folder> and --hidden, and no --screenshot");
                std::process::exit(2);
            }
        }
    }
    run_self_test(args);
    ControlFlow::Break(())
}

/// The self-test itself: it writes its report and returns when every step is green; a red
/// step, a run that could not finish, or no file name ends the process with 1 or 2.
fn run_self_test(args: &[String]) {
    match value_of(args, "--self-test") {
        Some(path) => match selftest::run(&path) {
            Ok(red) if red.is_empty() => {}
            Ok(red) => {
                // A red run must not look like a green one to a script.
                eprintln!("self-test: {} step(s) red: {}", red.len(), red.join(", "));
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("self-test could not finish: {e}");
                std::process::exit(1);
            }
        },
        None => {
            eprintln!("--self-test needs a file name, e.g. --self-test check.json");
            std::process::exit(2);
        }
    }
}

/// The check-picture flags: `--screenshot` with no file, and `--lockdemo` or `--poke` with no
/// picture to shape, end the run with 2 before anything starts; the `--poke` script, checked
/// in full, is returned for the window.
fn check_picture_flags(args: &[String], shot_mode: bool) -> Option<ui::Poke> {
    if !shot_mode && flag(args, "--screenshot") {
        // Same rule as --self-test: the flag was asked for but no file follows it.
        eprintln!("--screenshot needs a file name, e.g. --screenshot shot.png");
        std::process::exit(2);
    }
    // `--lockdemo` is a check aid too. Without `--screenshot <file>`
    // it would be ignored and the real app would start; it is refused like `--poke`.
    if !shot_mode && flag(args, "--lockdemo") {
        eprintln!("--lockdemo needs --screenshot <file>: it only shapes a check picture");
        std::process::exit(2);
    }
    // `--poke` is a check aid and lives inside the check flags only. Without
    // `--screenshot <file>` or without a script after it, it is a mistake: say so and leave
    // with 2 before any window, tray or engine starts.
    // The script is checked IN FULL here too - an unknown word, a bad number, or a
    // `drag:`/`hold:` label that names no slider - so nothing (no stand-in folder, no
    // engine) exists yet when a mistyped script is refused.
    let mut poke_script: Option<ui::Poke> = None;
    if flag(args, "--poke") {
        let script = args
            .iter()
            .position(|a| a == "--poke")
            .and_then(|i| args.get(i + 1))
            .filter(|t| !t.starts_with("--"));
        if !shot_mode || script.is_none() {
            eprintln!(
                "--poke <script> needs --screenshot <file> and a script (tab:N, tabopen:N, scroll:N, \
                 drag:Label, hold:Label)"
            );
            std::process::exit(2);
        }
        let text = script.expect("checked just above");
        match ui::Poke::parse(text) {
            Some(poke) => poke_script = Some(poke),
            None => {
                eprintln!(
                    "--poke: unknown script {text:?} (tab:N, tabopen:N, scroll:N, drag:Label, \
                     hold:Label; a drag or hold label must name a slider this window can move)"
                );
                std::process::exit(2);
            }
        }
    }
    poke_script
}

/// The stand-in a check run works against: a fresh one for `--screenshot`, one inside its
/// parent's folder for the hidden child, none for the real app. A stand-in that cannot be
/// made ends the run with 1.
fn check_stand_in(shot_mode: bool, hidden_child: Option<&Path>) -> Option<standin::StandIn> {
    if shot_mode {
        match standin::StandIn::create() {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("screenshot needs the stand-in: {e}");
                std::process::exit(1);
            }
        }
    } else if let Some(folder) = hidden_child {
        // The hidden child's stand-in, inside its parent's folder (as the quit child's).
        match standin::StandIn::create_in(folder) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("hidden child: no stand-in in {}: {e}", folder.display());
                std::process::exit(1);
            }
        }
    } else {
        None
    }
}

/// Starts the tray thread and waits for its single-instance verdict: the tray's channel and
/// the icon's state when this copy owns the name; any other verdict ends the process here,
/// before any monitor work.
fn claim_single_instance(
    engine: &engine::Engine,
    tray_queue: &Arc<Mutex<VecDeque<tray::TrayCmd>>>,
    wake_tx: &mpsc::Sender<()>,
    app_name: &str,
    watcher_name: &str,
    tray_note: &mut String,
) -> (mpsc::Receiver<tray::TrayMsg>, tray::TrayIcon) {
    let engine_tx = engine.sender();
    let queue = Arc::clone(tray_queue);
    let wake = wake_tx.clone();
    let repaint = Arc::clone(&engine.repaint);
    let notify = tray_notify(engine_tx, queue, wake, repaint);
    match tray::spawn(ui::APP_TITLE, notify, app_name, watcher_name) {
        Ok(rx) => {
            // The monitor is touched ONLY after this copy owns the single-instance name.
            // Letting an "unknown" verdict fall through to `Detect` would register a tray
            // icon and run `ddcutil detect` in a second copy; a claim the bus errored on
            // (BusError: a policy refusal, or a disconnect mid-claim) and a session bus that
            // could not be reached at all (Failed) are such verdicts. So any verdict that is not "this copy owns the name" ends the
            // copy with the reason on stderr - the autostart unit's journal
            // keeps it. A slow bus means a longer wait, never an unguarded
            // run: the claim carries no timeout (tray.rs), the daemon answers
            // it itself, and the only peer-dependent call is no-reply.
            // The verdict does not include the tray watcher's answer; see tray.rs `run`.
            match wait_for_verdict(&rx, tray_note) {
                // Owner means "this copy owns the name"; whether the icon
                // is up is read from the tray's icon state when it matters (`park_in_tray`).
                tray::TrayStart::Owner(state) => (rx, state),
                tray::TrayStart::SecondInstance(bell) => {
                    // The line says whether this copy sent the launcher's
                    // activation token (yes / no, and why not), never the token; it lands in
                    // the journal. "Sent" is all it can know: both calls are no-reply.
                    println!("{}", tray::second_copy_line(&bell));
                    // The engine never got a job: this copy exits without
                    // having read or written anything on the bus.
                    std::process::exit(0);
                }
                tray::TrayStart::BusError(text) | tray::TrayStart::Failed(text) => {
                    eprintln!(
                        "Cannot tell whether another copy of SoftKnob is running ({text}); \
                         this copy exits without touching the monitor."
                    );
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            // The thread itself could not start: no verdict, same rule.
            eprintln!(
                "Cannot start the tray / single-instance guard ({e}); this copy exits \
                 without touching the monitor."
            );
            std::process::exit(1);
        }
    }
}

/// Main's wait for the tray thread's first verdict, with `VERDICT_DEADLINE_MS`; a tray note
/// that arrives meanwhile is kept for Settings. No verdict in time, or a tray thread that
/// ended without one, ends the process here.
fn wait_for_verdict(rx: &mpsc::Receiver<tray::TrayMsg>, tray_note: &mut String) -> tray::TrayStart {
    let mut verdict: Option<tray::TrayStart> = None;
    // Fails CLOSED with a deadline, never open: the claim itself
    // has no D-Bus timeout (the daemon answers it, no peer app involved),
    // but if NO verdict ever arrives this copy gives up and exits with the
    // reason instead of waiting forever, and without touching the monitor.
    // Only the bus daemon's own answers are inside it (`VERDICT_DEADLINE_MS`); a TRAY
    // WATCHER that takes the registration and never answers is waited for after the
    // verdict instead. `autolaunch:` is Windows-only (zbus-5.19.0
    // address/transport/mod.rs:29-32,243-244), so it cannot hang a start here;
    // on Linux a missing bus fails `Connection::session()` in 3-4 ms
    // and the copy exits with `Failed` well before this deadline. A slow
    // bus past the deadline means a retry later, never an unguarded run.
    let verdict_deadline =
        Instant::now() + Duration::from_millis(VERDICT_DEADLINE_MS);
    while verdict.is_none() {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(tray::TrayMsg::Start(v)) => verdict = Some(v),
            Ok(tray::TrayMsg::Note(note)) => *tray_note = note,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= verdict_deadline {
                    // Say what was not answered. The verdict waits for the bus daemon
                    // alone - the connection and the name claim - not for the tray; on
                    // Linux there is no `autolaunch:` hang (that is Windows-only, zbus
                    // address/transport/mod.rs:29-32), and a missing bus fails the
                    // connection in milliseconds, not here.
                    eprintln!(
                        "The session bus did not answer this copy's single-instance \
                         claim within {} ms (a bus that accepted the connection and \
                         stopped replying); this copy exits without touching the \
                         monitor.",
                        VERDICT_DEADLINE_MS
                    );
                    std::process::exit(1);
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The tray thread died before answering: the verdict
                // is unknowable, so this copy does not touch the
                // monitor. Say so and end.
                eprintln!(
                    "The tray thread ended without a verdict; this copy exits \
                     without touching the monitor."
                );
                std::process::exit(1);
            }
        }
    }
    verdict.expect("set in the loop")
}

/// What the flags ask of the first window: a check picture's frame cap, `--lockdemo` and
/// `--poke` (screenshot mode only), and the page it opens on (`--start-page`).
fn shape_check_window(app: &mut ui::App, args: &[String], shot_mode: bool, poke_script: Option<ui::Poke>) {
    if shot_mode {
        app.shot_after = Some(SHOT_AT_FRAME);
        // `--lockdemo` (screenshot mode only): mid-run, write a Contrast value the
        // stand-in will refuse exactly like Calibration 2 on the real panel, so the
        // check picture shows the locked row, the drawn lock mark, and the lock sentence
        // in the status line. Nothing reaches a real monitor in this mode.
        if flag(args, "--lockdemo") {
            app.lock_demo = true;
        }
        // `--poke <script>` (screenshot mode only): scripted input for a
        // check picture - see `ui::Poke`. Parsed and checked above, before the stand-in.
        app.poke = poke_script;
    }
    if let Some(page) = args
        .iter()
        .position(|a| a == "--start-page")
        .and_then(|i| args.get(i + 1))
        .and_then(|name| ui::Page::parse(name))
    {
        app.goto(page);
    }
}

/// The app parked in the tray between window sessions: each tray Open brings the window back,
/// and it returns on Quit, on a close with no icon up, or at once in screenshot mode.
fn park_in_tray(
    holder: &Arc<Mutex<Option<ui::App>>>,
    wake_rx: &Mutex<mpsc::Receiver<()>>,
    tray_queue: &Mutex<VecDeque<tray::TrayCmd>>,
    icon: &Option<tray::TrayIcon>,
    shot_mode: bool,
    mut closed_window_pending: bool,
) {
    loop {
        let quitting = holder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|app| app.quitting)
            .unwrap_or(true);
        // A window that was just closed quits the app unless the tray
        // icon is up at this moment - read now, not at start, since the icon may come late or
        // go with a restarting watcher. With no icon there is nothing to park into that the
        // user can see or quit from (the tray menu holds Quit). A parked copy that never had
        // a window (a hidden start) is not a close: it stays and waits for the tray or a
        // second start.
        let closed_without_icon = closed_window_pending && !icon.as_ref().is_some_and(tray::TrayIcon::is_up);
        if quitting || shot_mode || closed_without_icon {
            break;
        }
        // Parking from here on: take the closed window off the screen first. Not
        // on the way out - the process ends and the compositor drops its windows.
        if closed_window_pending {
            release_closed_window();
            closed_window_pending = false;
        }
        // Park: drop wake-ups that were queued while the window was still open,
        // then act on anything the tray already asked for before waiting again
        // (a stale Quit left in the queue would otherwise turn the next Open
        // into Quit, and a queued command could sit until the 1 h timeout).
        let cmds = take_queued_tray_cmds(wake_rx, tray_queue);
        if cmds.is_empty() {
            let rx = wake_rx.lock().unwrap_or_else(|e| e.into_inner());
            match rx.recv_timeout(Duration::from_secs(3600)) {
                Ok(()) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            continue;
        }
        if cmds.contains(&tray::TrayCmd::Quit) {
            break;
        }
        // Open (or any other command): bring the window back.
        report_window_error(run_window(holder, false, None));
        closed_window_pending = true;
    }
}

/// The park loop's catch-up before it waits: the wake-ups left from an open window dropped,
/// and the tray commands already queued taken, in order.
fn take_queued_tray_cmds(
    wake_rx: &Mutex<mpsc::Receiver<()>>,
    tray_queue: &Mutex<VecDeque<tray::TrayCmd>>,
) -> Vec<tray::TrayCmd> {
    {
        let rx = wake_rx.lock().unwrap_or_else(|e| e.into_inner());
        while rx.try_recv().is_ok() {}
    }
    let mut queue = tray_queue.lock().unwrap_or_else(|e| e.into_inner());
    queue.drain(..).collect()
}

/// The end of a `--screenshot` run: the window's picture written to `path`, the stand-in's
/// folder removed, and exit 1 when no picture was written.
fn finish_screenshot(path: &Path, holder: &Mutex<Option<ui::App>>, stand_in: Option<standin::StandIn>) {
    let image = holder
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .and_then(|mut app| app.shot.take());
    // Every way this mode can end - picture written, picture not writable, no picture came
    // back - leaves the stand-in's folder removed. `std::process::exit` runs no destructors
    // (the stand-in's `Drop` is what removes the folder), so the folder is dropped
    // FIRST and the exit code is taken afterwards. A fake call still on its way finds
    // `state/` gone and stops, so removal under it is safe.
    let code = match image {
        Some(image) => match save_png(path, &image) {
            Ok(()) => {
                println!("screenshot written to {}", path.display());
                0
            }
            Err(e) => {
                eprintln!("could not write {}: {e}", path.display());
                1
            }
        },
        None => {
            eprintln!("no picture came back from the window");
            1
        }
    };
    drop(stand_in);
    if code != 0 {
        std::process::exit(code);
    }
}

fn save_png(path: &Path, image: &egui::ColorImage) -> Result<(), String> {
    let [width, height] = image.size;
    if width == 0 || height == 0 || image.pixels.len() != width * height {
        return Err("empty or incomplete picture".into());
    }
    let mut out = image::RgbaImage::new(width as u32, height as u32);
    for (i, colour) in image.pixels.iter().enumerate() {
        out.put_pixel(
            (i % width) as u32,
            (i / width) as u32,
            image::Rgba([colour.r(), colour.g(), colour.b(), colour.a()]),
        );
    }
    out.save(path).map_err(|e| e.to_string())
}
