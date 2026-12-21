//! A click on the tray icon brings the window to the front. Checked on a live KDE Plasma
//! Wayland desktop (2026-12-19): from minimised, from behind another window, and from closed to
//! the tray; and in the self-test's hidden KWin: minimised and closed to the tray.
//!
//! **What the desktop hands over.** KDE's tray sends `ProvideXdgActivationToken(token)` to the
//! app's StatusNotifierItem right before each `Activate`, and before each click on a menu item
//! (seen with dbus-monitor on 2026-12-19; handled in `tray.rs`). The token is an
//! `xdg_activation_v1` token that plasmashell asked KWin for with the click's input serial.
//! Handing it back to the
//! compositor with `xdg_activation_v1.activate(token, surface)` is the standard way a Wayland app
//! is allowed to put its window in front: KWin 6.8.4 then raises the window, un-minimises it and
//! gives it focus (`Workspace::activateWindow`, kwin v6.8.4 src/activation.cpp:294-342, the
//! un-minimise at :332-334) when the token is the one it handed out last and no input happened
//! since (`Workspace::mayActivate`, :574-633); otherwise it only marks the window as demanding
//! attention (src/xdgactivationv1.cpp:127-131). For a window that has not painted yet KWin keeps
//! the token and decides when the window maps (:122-125; src/workspace.cpp:978-994).
//!
//! **Why not through winit.** winit 0.30.13 cannot activate
//! an existing window: `focus_window` is empty on Wayland (wayland/window/mod.rs:629) and
//! `set_minimized(false)` is ignored (:436-444). Its only uses of the token are a NEW window's
//! `with_activation_token` (platform/startup_notify.rs:55, sent once in `Window::new`,
//! wayland/window/mod.rs:176-180), which eframe 0.31.1 gives app code no way to set (egui's
//! `ViewportBuilder` has no such field; eframe never mentions a token, and egui-winit only names
//! winit's `ActivationTokenDone` event to ignore it, lib.rs:491), and
//! `request_user_attention`, which asks KWin for a token of its own and so can only make the
//! taskbar entry pulse (mod.rs:520-544, types/xdg_activation.rs:72-78). And everything winit does
//! runs on the main thread, which sits inside the NVIDIA driver's `eglSwapBuffers` while the
//! window is minimised, so nothing that needs a frame can answer a
//! click then.
//!
//! **What this module does.** While a window session runs, it holds a second, private handle on
//! the SAME Wayland connection (wayland-backend's "guest" mode over eframe's `wl_display`), an
//! `xdg_activation_v1` bound on its own event queue, and the window's `wl_surface`. A token from
//! the tray is sent from the tray's own thread, at once, with no frame and no main-thread work: a
//! request plus a flush, both thread-safe in libwayland. With no window open (closed to the tray),
//! the token waits (at most `TOKEN_TTL`) for the next window, which takes it on its first frame.
//!
//! **Lifetimes.** Everything here that points into the window's Wayland objects is created on the
//! main thread when a session's window draws its first frame (`publish`) and destroyed on the main
//! thread before that session's `run_native` returns (`withdraw`), under the same lock every
//! `activate` call takes.
//!
//! **What makes the `unsafe` code sound (re-read against the installed sources).**
//! The contract of `publish` and `Session::bind` is: withdraw before the first event-loop
//! iteration that runs after the window's root window has been dropped. It is NOT "before the loop
//! runs another iteration": the loop runs many iterations while a session is published, one per
//! frame. The contract holds in this build because of facts about three crates, none of which is
//! an API promise, so every one of them is re-read when winit, eframe, wayland-backend or calloop
//! changes version (`Cargo.lock` pins the versions now; `=` pins in `Cargo.toml` are not what
//! protects this):
//!
//! 1. winit 0.30.13 frees a Wayland window's `wl_surface` only when it SWEEPS a closed window in
//!    an event-loop iteration, after that iteration's other callbacks: `Window::drop` only sets a
//!    flag (wayland/window/mod.rs:718-722), the sweep is wayland/event_loop/mod.rs:474-480, and
//!    `run_on_demand` ends with a roundtrip and no sweep (:203-207). A window dropped inside a
//!    callback would therefore be freed in the SAME iteration.
//! 2. eframe 0.31.1 drops the root window only in `save_and_destroy`, which runs from `exiting`
//!    (winit's `LoopExiting`, called after the last iteration: winit event_loop/mod.rs:228-231;
//!    eframe src/native/run.rs:217-224; glow_integration.rs:383-393). It drops the app, which is
//!    `main.rs`'s window shim, before the window: `GlowWinitRunning` declares `app` before
//!    `glutin` (glow_integration.rs:62-71), so the shim's `Drop` - which calls `withdraw` - runs
//!    first. eframe's two other places that drop a window do not fire here: `on_suspend`
//!    (glow_integration.rs:1210-1216) is called only for winit's `Suspended`, which winit's Wayland
//!    backend never sends (no hit under wayland/), and the viewport recreation
//!    (glow_integration.rs:1380-1388) happens only when a field of a viewport's builder changes
//!    (egui-0.31.1 src/viewport.rs:756-777); this app creates no second viewport and sets no
//!    builder field after start.
//! 3. The alive flag that `wayland-backend` shares with winit's proxy is NOT a guard against a
//!    concurrent free. `send_request` checks it (wayland-backend-0.3.17 src/sys/client_impl/
//!    mod.rs:691, for an object argument) and libwayland reads the pointer later, inside
//!    `wl_proxy_marshal_array` (:717), with nothing ordering the two against winit's destroy on
//!    the main thread. It refuses a surface that was freed BEFORE the request; the ordering in (1)
//!    and (2) is the only guarantee for one freed during it.
//!
//! A liveness edge, not a memory one: winit's Wayland source drops its prepared read before app
//! code runs (calloop-wayland-source-0.3.0 src/lib.rs:200-205), except when calloop's `poll`
//! returns early on EINTR with its timeout used up (calloop-0.13.0 src/loop_logic.rs:384-392:
//! `before_handle_events` is skipped). Then a `publish` in that iteration would wait in `bind`'s
//! roundtrip for the main thread's own reader and the window would never paint (a Quit still ends
//! the process, through the watchdog). `epoll_wait` returns EINTR after SIGSTOP/SIGCONT even with
//! no handler (signal(7)); this process installs none. Never seen. The `debug_assert!`s in that
//! source (:140, :184) are not checks in a release build, and nothing here relies on them.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::{self, XdgActivationV1};

/// The longest token accepted from the session bus. KWin's own tokens are `kwin-<n>`
/// (kwin v6.8.4 src/xdgactivationv1.cpp:80-81); other compositors use short ids too. A token is
/// untrusted input from any program on the session bus, so anything longer is refused rather
/// than passed on to the compositor.
pub const TOKEN_MAX_LEN: usize = 256;

/// How long a token stays usable, counted twice and not added up anywhere: in the tray's slot,
/// from `ProvideXdgActivationToken` to the click it belongs to (KDE sends them back to back), and
/// again while it waits for a window, from a click that found none (closed to the tray) to that
/// window's first frame. So a token can be used up to about twice this after KDE issued it. An
/// expired token is refused when it is taken or published, not dropped when it expires: it stays
/// in memory until the next put, take or publish. KWin refuses an old token by itself as soon as
/// any other input has happened (`mayActivate`, the serial test); this bound only keeps a stale
/// one from being used.
pub const TOKEN_TTL: Duration = Duration::from_secs(5);

/// An activation token from the session bus, checked: 1 to `TOKEN_MAX_LEN` bytes of printable
/// ASCII without spaces. This code never prints it (`Debug` shows its length only), never clones
/// it, and consumes it in the one request that uses it. The exception is not ours: under
/// `WAYLAND_DEBUG=1` or `client`, libwayland prints every request's arguments to stderr, the
/// token's text included (a switch the user sets; the token is single-use and not a secret
/// on KWin, which hands out `kwin-<n>`).
pub struct Token(String);

impl Token {
    /// The token as the bus delivered it, if it passes the bounds above.
    pub fn from_bus(raw: &str) -> Option<Token> {
        let ok = !raw.is_empty()
            && raw.len() <= TOKEN_MAX_LEN
            && raw.bytes().all(|b| b.is_ascii_graphic());
        ok.then(|| Token(raw.to_owned()))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The text, consumed, for the one other request that carries a token: a second
    /// copy's doorbell, which hands the launcher's token to the first copy over the session bus
    /// (`tray.rs` `ring_doorbell`), where `from_bus` checks it again. Not for printing.
    pub fn into_text(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Token({} bytes)", self.0.len())
    }
}

/// What `Activator::activate` did with a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handed {
    /// Sent to the compositor for the open window, from the calling thread.
    Sent,
    /// No window is open: kept for the next window's first frame (at most `TOKEN_TTL`, counted
    /// from this call).
    Pending,
    /// This session cannot use it (not a Wayland window, no `xdg_activation_v1`, or the request
    /// failed); the token is dropped and the caller falls back to a plain open.
    Unavailable,
}

/// The last request this module sent, for the self-test (no token text: its length only).
#[derive(Debug, Clone)]
pub struct Sent {
    pub at: Instant,
    pub token_len: usize,
    /// The surface's protocol id - the window the request was for.
    pub surface_id: u32,
    /// The name of the thread that sent it (`None` = unnamed).
    pub thread: Option<String>,
    /// True if the token had waited for this window (sent by `publish`).
    pub from_pending: bool,
}

/// What the self-test can read about the module's state.
#[derive(Debug, Clone)]
pub struct Status {
    /// The surface id of the window that is published now, if any.
    pub published: Option<u32>,
    pub pending: bool,
    pub unavailable: Option<String>,
    pub last: Option<Sent>,
    /// How many requests this module has sent in all (`last` only keeps the latest one).
    pub sent_total: u64,
}

/// No events are handled on the private queue: `xdg_activation_v1` has none, and the registry's
/// are kept up to date by wayland-client itself (`GlobalListContents`).
struct Sink;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Sink {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationV1, ()> for Sink {
    fn event(
        _: &mut Self,
        _: &XdgActivationV1,
        _: xdg_activation_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// One window session's handle on the compositor. Created by `publish`, destroyed by `withdraw`,
/// both on the main thread.
struct Session {
    conn: Connection,
    queue: EventQueue<Sink>,
    activation: XdgActivationV1,
    surface: WlSurface,
}

impl Session {
    /// Binds `xdg_activation_v1` on a private queue of the window's own connection and wraps the
    /// window's surface. Main thread, inside the window's first frame.
    ///
    /// # Safety
    /// `display` and `surface` must be the `wl_display` and `wl_surface` of the window whose frame
    /// is running now, on the main thread, and the returned `Session` must be dropped (by
    /// `withdraw`) before the first event-loop iteration that runs after that window has been
    /// dropped - NOT merely before "the next iteration": the loop runs one per frame while the
    /// session is published. That this holds is not this function's doing but a fact about
    /// eframe 0.31.1 and winit 0.30.13 (the module doc, "What makes the `unsafe` code sound"):
    /// the root window is dropped only at loop exit, after the shim that calls `withdraw`, and
    /// winit frees its surface in a later iteration still. Re-read those drop sites on any
    /// version bump of winit, eframe, wayland-backend or calloop.
    unsafe fn bind(display: NonNull<c_void>, surface: NonNull<c_void>) -> Result<Session, String> {
        // SAFETY: `display` is the `wl_display` eframe's event loop connected with (eframe hands it
        // out as the window's raw display handle, eframe-0.31.1 src/native/epi_integration.rs:194,
        // from winit's connection). That event loop lives in a thread-local that eframe reuses for
        // every `run_native` and never drops before the main thread ends (eframe src/native/
        // run.rs:47-65), so the display outlives every session. This `Backend` is a GUEST: it never
        // closes the display (wayland-backend-0.3.17 src/sys/client_impl/mod.rs:271-273,
        // `owns_display: false`, and Drop at :1128-1150 disconnects only an owned display); it
        // creates its own event queue (:276-277) and destroys only that queue and the proxies it
        // made itself when dropped.
        let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        // A registry on the private queue and one roundtrip (wayland-client-0.31.15
        // src/globals.rs:78-99, conn.rs:147-176). Main thread, inside a frame: winit's Wayland
        // source drops its prepared read before app code runs (calloop-wayland-source-0.3.0
        // src/lib.rs:200-205), so this read cannot wait on one of our own thread's - with one
        // exception that is a liveness edge, not a memory one: after an EINTR on calloop's poll
        // with its timeout used up, calloop skips `before_handle_events` (calloop-0.13.0
        // src/loop_logic.rs:384-392), winit's read stays prepared while the callbacks run, and
        // this roundtrip would wait for the main thread's own reader (the window would never
        // paint; the watchdog still ends a Quit). The `debug_assert!`s at :140 and :184 of that
        // source are not checks in a release build. Events for winit's objects that this read
        // takes off the socket stay on winit's queue, and its source dispatches them before it
        // next sleeps (:188-196).
        let (globals, queue) =
            registry_queue_init::<Sink>(&conn).map_err(|e| format!("registry: {e}"))?;
        let activation: XdgActivationV1 = globals
            .bind(&queue.handle(), 1..=1, ())
            .map_err(|e| format!("xdg_activation_v1: {e}"))?;
        // Done with the registry: where the compositor offers `wl_fixes` (KWin 6.8.4 does) this
        // destroys it, so no output hotplug event ever reaches the private queue and no registry
        // is left behind on the compositor per session; without `wl_fixes` it does nothing and
        // the registry lives until the app disconnects (wayland-client src/globals.rs:207-223).
        globals.destroy();
        // SAFETY: `surface` is the `wl_surface` proxy winit made for this session's window
        // (winit-0.30.13 src/platform_impl/linux/wayland/window/mod.rs:90, handed out as the raw
        // window handle, eframe epi_integration.rs:195). `from_ptr` reads the proxy's class, id,
        // listener and user data now (wayland-backend sys/client_impl/mod.rs:99-140), while the
        // window is running its frame, so the proxy is alive now. The `ObjectId` keeps the raw
        // pointer, so what keeps it valid afterwards is only the ORDER in this function's
        // contract: winit frees the proxy when it sweeps the closed window in an iteration after
        // the window was dropped (wayland/window/mod.rs:718-722 only marks it closed;
        // event_loop/mod.rs:474-480 removes it, after that iteration's callbacks; the loop's last
        // act, a roundtrip, sweeps nothing: :203-207), eframe drops the root window only at loop
        // exit and the app shim - whose `Drop` calls `withdraw` - before it
        // (eframe run.rs:217-224, glow_integration.rs:62-71,383-393), and `withdraw` drops this
        // `WlSurface` under the module's lock on the main thread. Every use of it in `send` holds
        // that lock, so no use can overlap the drop. That is the whole guarantee. The `alive`
        // flag the id shares with winit's proxy (the proxy is Rust-managed, :125-137) is checked
        // in `send_request` at :691 and the pointer is read later, in `wl_proxy_marshal_array`
        // at :717, with nothing ordering the two against winit's destroy: it catches a surface
        // freed BEFORE a request, not one freed during it, so it is no second line against a
        // concurrent free.
        let surface_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) }
            .map_err(|_| "the window's surface is not a wl_surface".to_string())?;
        let surface = WlSurface::from_id(&conn, surface_id)
            .map_err(|_| "the window's surface is gone".to_string())?;
        conn.flush().map_err(|e| format!("flush: {e}"))?;
        Ok(Session { conn, queue, activation, surface })
    }

    /// `xdg_activation_v1.activate(token, surface)` and a flush. Neither waits for the
    /// compositor or for another thread: libwayland's marshal and flush take only its display
    /// lock, which the main thread does not hold while it waits in the driver's swap (it waits in
    /// `poll`). A full socket buffer (`WouldBlock`) leaves the request queued for the next flush.
    fn send(&mut self, token: Token) -> Result<(), String> {
        // Anything that reached the private queue (registry events, where the compositor has no
        // `wl_fixes` and `bind` could not destroy the registry); drop it.
        let _ = self.queue.dispatch_pending(&mut Sink);
        self.conn
            .send_request(
                &self.activation,
                xdg_activation_v1::Request::Activate { token: token.0, surface: self.surface.clone() },
                None,
            )
            .map_err(|_| "the window's surface is gone".to_string())?;
        match self.conn.flush() {
            Ok(()) => Ok(()),
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                Ok(())
            }
            Err(e) => Err(format!("flush: {e}")),
        }
    }

    /// Destroys what this session made on the compositor: the activation object (the registry
    /// went in `bind`). Dropping the session then destroys the private queue and the client-side
    /// proxies (wayland-backend sys/client_impl/mod.rs:1128-1150). Main thread.
    fn close(self) {
        self.activation.destroy();
        let _ = self.conn.flush();
    }
}

struct State {
    session: Option<Session>,
    pending: Option<(Token, Instant)>,
    unavailable: Option<String>,
    last: Option<Sent>,
    sent_total: u64,
}

/// The process's one activation path. One per process because the resource it hands out - the
/// window's place on eframe's single, thread-local Wayland connection - is one per process too.
pub struct Activator {
    state: Mutex<Option<State>>,
}

pub static ACTIVATOR: Activator = Activator { state: Mutex::new(None) };

fn thread_name() -> Option<String> {
    std::thread::current().name().map(str::to_string)
}

/// `publish`'s part for a token that waited for this window: taken from the slot, and sent if it is not older than `TOKEN_TTL`.
fn send_waiting_token(s: &mut State, session: &mut Session) {
    if let Some((token, at)) = s.pending.take() {
        if at.elapsed() <= TOKEN_TTL {
            let token_len = token.len();
            if session.send(token).is_ok() {
                s.sent_total += 1;
                s.last = Some(Sent {
                    at: Instant::now(),
                    token_len,
                    surface_id: session.surface.id().protocol_id(),
                    thread: thread_name(),
                    from_pending: true,
                });
            }
        }
    }
}

impl Activator {
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.get_or_insert_with(|| State {
            session: None,
            pending: None,
            unavailable: None,
            last: None,
            sent_total: 0,
        });
        f(state)
    }

    /// Main thread, from the window's first frame (`main.rs`, the window shim): the window this
    /// session shows becomes the one a token activates. A token that waited for it (clicked while
    /// closed to the tray, at most `TOKEN_TTL` ago, counted from the click) is sent now.
    ///
    /// # Safety
    /// Called on the main thread from inside a frame of the window whose raw handles these are,
    /// and `withdraw` must be called on the main thread before the first event-loop iteration
    /// that runs after that window has been dropped (module doc, "What makes the `unsafe` code
    /// sound": eframe drops the root window only at loop exit, so in practice it is enough that
    /// the window shim's `Drop` and `run_window` withdraw). Wayland handles are raw pointers
    /// into the window's connection; this module keeps them until `withdraw` (`Session::bind`).
    pub unsafe fn publish(&self, display: RawDisplayHandle, window: RawWindowHandle) {
        let (display, surface) = match (display, window) {
            (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => (d.display, w.surface),
            _ => {
                self.with(|s| {
                    s.unavailable = Some("the window is not a Wayland window".into());
                    s.pending = None;
                });
                return;
            }
        };
        // Bound outside the lock: it is a roundtrip, and a tray click must never wait for it.
        // SAFETY: `Session::bind`'s contract is this function's own (above): the handles are the
        // running frame's window's, on the main thread, and `withdraw` comes before the first
        // iteration after that window is dropped.
        let bound = unsafe { Session::bind(display, surface) };
        self.with(|s| {
            if let Some(old) = s.session.take() {
                old.close();
            }
            match bound {
                Ok(mut session) => {
                    s.unavailable = None;
                    send_waiting_token(s, &mut session);
                    s.session = Some(session);
                }
                Err(why) => {
                    s.unavailable = Some(why);
                    s.pending = None;
                }
            }
        });
    }

    /// Main thread: this window's handles could not be had, so `publish` could not run. Clicks
    /// then get `Handed::Unavailable` and take the plain-open path instead of waiting for a
    /// window that was never published. A later successful `publish` clears the note.
    pub fn cannot(&self, why: &str) {
        self.with(|s| {
            s.unavailable = Some(why.to_string());
            s.pending = None;
        });
    }

    /// Main thread, when the window session ends: nothing may point at the window's Wayland
    /// objects after this. Idempotent.
    pub fn withdraw(&self) {
        self.with(|s| {
            if let Some(session) = s.session.take() {
                session.close();
            }
        });
    }

    /// Any thread (the tray's): activate the open window with `token`, or keep the token for the
    /// next window if none is open. Never waits for the main thread or the compositor.
    pub fn activate(&self, token: Token) -> Handed {
        self.with(|s| {
            if let Some(session) = s.session.as_mut() {
                let token_len = token.len();
                match session.send(token) {
                    Ok(()) => {
                        s.sent_total += 1;
                        s.last = Some(Sent {
                            at: Instant::now(),
                            token_len,
                            surface_id: session.surface.id().protocol_id(),
                            thread: thread_name(),
                            from_pending: false,
                        });
                        Handed::Sent
                    }
                    Err(why) => {
                        s.unavailable = Some(why);
                        Handed::Unavailable
                    }
                }
            } else if s.unavailable.is_some() {
                Handed::Unavailable
            } else {
                s.pending = Some((token, Instant::now()));
                Handed::Pending
            }
        })
    }

    /// For the self-test.
    pub fn status(&self) -> Status {
        self.with(|s| Status {
            published: s.session.as_ref().map(|x| x.surface.id().protocol_id()),
            pending: s.pending.is_some(),
            unavailable: s.unavailable.clone(),
            last: s.last.clone(),
            sent_total: s.sent_total,
        })
    }
}
