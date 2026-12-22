//! The KDE system tray: a StatusNotifierItem of our own over D-Bus (zbus), plus the
//! single-instance guard that lives on the same connection.
//!
//! Why not a tray crate? `tray-icon` (the usual choice) implements the Linux side with
//! libappindicator + GTK, and its Linux backend never reports a click on the icon -
//! only menu clicks - so "clicking the tray icon opens the window" (a hard requirement
//! here) would not work. It also pulls in GTK. Speaking the StatusNotifierItem spec
//! directly with zbus is pure Rust, needs no C libraries, and gives us `Activate`
//! (left click), `SecondaryActivate` (middle click) and a `com.canonical.dbusmenu`
//! context menu.
//!
//! Single instance: this thread asks the session bus to own
//! the well-known name `io.github.elienop.SoftKnob` with `DoNotQueue`
//! (`zbus::Connection::request_name_with_flags`, zbus-5.19.0/src/connection/mod.rs:547).
//! Measured: a taken name comes back as `Err(zbus::Error::NameTaken)`
//! ("name already taken on the bus", zbus-5.19.0/src/error.rs:148), not as
//! `Ok(Exists)`. If a second copy starts, it calls the first copy's `Show` method
//! (interface `io.github.elienop.SoftKnob`, object `/App`) and exits; the first copy brings
//! up its window. `main.rs` waits for that verdict before it starts reading the
//! monitor (a second copy must not run ddcutil at all) and before any window opens.
//!
//! A second copy reads an activation token from its environment
//! (`XDG_ACTIVATION_TOKEN`, where KDE's launcher is expected to leave it for an entry with
//! `StartupNotify=true` - not confirmed for kio) and, if one is there and
//! passes the bounds, sends it first, with `ProvideXdgActivationToken(s)` on `/App` - the same
//! name and shape KDE's tray uses before a click - and then rings `Show`, both no-reply calls
//! (`ring_doorbell`). The first copy keeps the token in a `TokenSlot` of its own and `Show`
//! takes it, so a relaunch goes the tray click's way (`main::tray_open_or_quit`,
//! `activate.rs`). A first copy built without this has no such method: zbus answers the token
//! call with `UnknownMethod` and runs nothing (zbus-5.19.0 src/object_server/mod.rs:341-344,
//! 363-365), and its `Show` works as it always did; a second copy built without it sends
//! `Show` alone, which finds the slot here empty - unless a token call that no `Show` followed
//! came within the last `TOKEN_TTL` (5 s: a failed `Show` send, two second copies interleaving,
//! or a same-user program calling the method), in which case that `Show` uses it (bounded by
//! the 5 s, and a token KDE issued for this app).
//!
//! Order: claim the guard name first, and report the claim's answer
//! as the verdict at once - `Owner` means "this copy owns the name", nothing more. Only then,
//! and only in an owner, request the item's own bus name and register with the tray watcher,
//! again each time a watcher takes the watcher's name on the bus (`keep_in_tray`). Whether the
//! icon is registered right now is a state of its own (`TrayIcon`), which main reads when the
//! window is closed: with no icon up, a close quits instead of stranding an invisible process.
//! Sending `Owner` only after the watcher had answered would make main give up after its 15 s
//! wait: at a real login on 2026-12-21 KDE's watcher took about 30 s to answer. The
//! `--self-test` exercises the same name-claim sequence on a private name
//! (`single_instance_probe`), because the real app may be running and owns
//! `io.github.elienop.SoftKnob`.
//!
//! A click also hands over the activation token the tray host sends with it
//! (`ProvideXdgActivationToken`, `TokenSlot`); main gives it to `activate.rs`, which puts the
//! window in front from this side, without waiting for the window's own thread.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use zbus::connection;
use zbus::export::ordered_stream::OrderedStreamExt as _;
use zbus::fdo;
use zbus::interface;
use zvariant::{Array, Dict, OwnedValue, Signature, Str, StructureBuilder, Value};

use crate::activate::{Token, TOKEN_TTL};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCmd {
    /// Left click, or the "Open" menu item.
    Open,
    /// An Open whose activation token went to the compositor (`activate.rs`), which
    /// puts the window in front by itself. Only `main::tray_open_or_quit` makes this one; the
    /// window does not ask for attention on top of it.
    OpenActivated,
    ScreenOff,
    Quit,
}

/// What the tray hands to main: the command, and for a click the activation token the tray
/// host sent with it, if any. The token is moved on, never copied.
pub type Notify = Arc<dyn Fn(TrayCmd, Option<Token>) + Send + Sync>;

/// The last `ProvideXdgActivationToken`, waiting for the click it came with. KDE
/// sends the token right before the call it belongs to - before `Activate` (seen in
/// dbus-monitor), and before a menu item's `Event "clicked"` (plasma-workspace 6.8.4
/// applets/systemtray/statusnotifieritemsource.cpp:60-71: the menu asks KWin for a token, hands
/// it over, then sends the click). Each click TAKES the slot, so a token is used at most once,
/// and one older than `TOKEN_TTL` is refused at that take (it stays in memory until the next put
/// or take; nothing sweeps it at 5 s). Shared by the item and its menu because the token arrives
/// on the item's interface also for a menu click. The three properties - used once, a refused
/// token clears the slot, an expired one is not used - each have a case in the self-test's
/// `raise` step that goes red without them.
#[derive(Default, Clone)]
struct TokenSlot(Arc<Mutex<Option<(Token, Instant)>>>);

impl TokenSlot {
    /// Keeps `raw` if it passes `Token::from_bus`; a refused one still clears the slot, so an
    /// older token cannot ride along with the next click.
    fn put(&self, raw: &str) {
        let token = Token::from_bus(raw).map(|t| (t, Instant::now()));
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = token;
    }

    fn take(&self) -> Option<Token> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|(_, at)| at.elapsed() <= TOKEN_TTL)
            .map(|(token, _)| token)
    }
}

/// What the tray thread tells main before the window decision - the single-instance verdict:
/// this copy owns the name (Owner), another copy already runs, the name claim failed for some
/// other reason (BusError - a policy refusal, a disconnect mid-claim), or the session bus could
/// not be reached at all (Failed). Every one of them is the bus daemon's own answer
/// (to the connection, or to `RequestName`); none waits for another program. `Owner` is sent as
/// soon as the claim is answered and carries the icon's state, which changes later, when the
/// tray watcher answers: whether the icon is really registered is `TrayIcon::is_up`, read at
/// the moment it matters.
#[derive(Debug, Clone)]
pub enum TrayStart {
    Owner(TrayIcon),
    /// Another copy owns the name; this copy rang its doorbell (and says how).
    SecondInstance(Doorbell),
    BusError(String),
    Failed(String),
}

/// Whether this copy's icon is registered with the tray watcher right now. Set only
/// by the tray thread (`keep_in_tray`): up when `RegisterStatusNotifierItem` has answered, down
/// whenever the watcher's name changes hands or goes away, before a new attempt. main reads it
/// when the window is closed: an icon that is up keeps the copy in the tray, no icon quits.
#[derive(Debug, Clone, Default)]
pub struct TrayIcon(Arc<AtomicBool>);

impl TrayIcon {
    pub fn is_up(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn set(&self, up: bool) {
        self.0.store(up, Ordering::SeqCst);
    }
}

/// What became of the launcher's activation token when a second copy rang the first
/// copy's doorbell. Never holds the token itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handover {
    /// It passed `Token::from_bus` and was sent, before the `Show`. Sent, not honoured: the call
    /// expects no reply, so this copy cannot know whether the running copy used it (one built
    /// without the token call does not know it) or whether KWin accepted it.
    Sent,
    /// This start's environment held no `XDG_ACTIVATION_TOKEN` (started from a terminal, or by
    /// a launcher that gives none).
    NoneGiven,
    /// It held one that `Token::from_bus` refused (empty, longer than `TOKEN_MAX_LEN`, or not
    /// printable ASCII without spaces); nothing was sent for it.
    Refused,
    /// Building or writing the token's message failed (no error text: it could name the body).
    Failed,
}

/// What a second copy's doorbell did - the token's fate, then the `Show` itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doorbell {
    pub handover: Handover,
    pub show: Result<(), String>,
}

/// The second copy's one line on stdout. It says whether this copy SENT the launcher's token
/// (yes / no, and why not), never the token. "Sent", because that is all this copy can know -
/// both calls are no-reply, so "yes" also follows a running copy that does not know the token
/// call, a token KWin refused, or a lost `Show`. `main` prints it, and
/// so does the self-test's relaunch child.
pub fn second_copy_line(bell: &Doorbell) -> String {
    let asked = match &bell.show {
        Ok(()) => "it was asked to show its window".to_string(),
        Err(e) => format!("asking it to show its window FAILED ({e})"),
    };
    let token = match bell.handover {
        Handover::Sent => "yes",
        Handover::NoneGiven => "no (this start was given none)",
        Handover::Refused => "no (the one this start was given was refused by its bounds)",
        Handover::Failed => "no (sending it failed)",
    };
    format!("Another copy is already running; {asked}. Activation token sent: {token}.")
}

#[derive(Debug, Clone)]
pub enum TrayMsg {
    Start(TrayStart),
    /// Plain-words status line for Settings ("In the system tray...").
    Note(String),
}

pub const APP_BUS_NAME: &str = "io.github.elienop.SoftKnob";

/// The bus name of KDE's tray watcher (hosted by kded6; plasmashell, the tray host,
/// reads the watcher's list). A normal start registers with it; the self-test's hidden child
/// passes a private name instead (`selftest::hidden_child_names`), so a check can stage a late
/// or slow watcher on its own bus and never reach the real one.
pub const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";

/// The SYSTEM TRAY note in Settings, one per state of the icon. Each says
/// what closing the window does in that state (main.rs `park_in_tray` reads `TrayIcon::is_up`
/// at the close): the icon up keeps the app in the tray, no icon quits it.
const NOTE_IN_TRAY: &str =
    "In the system tray: click the icon to open this window; the right-click menu has Open, Screen off and Quit.";
const NOTE_NOT_READY: &str = "The system tray is not ready yet; the icon appears in it when it is. Until then, closing the window will quit the app instead of hiding it.";
const NOTE_NO_TRAY: &str = "No system tray found on this session. Closing the window will quit the app instead of hiding it; if a tray starts later, the icon appears in it.";

/// The same, for the one path where nothing is listening for a watcher's arrival (the owner-change
/// subscription could not be opened): no promise that the icon will appear later.
const NOTE_NO_TRAY_FINAL: &str = "No system tray found on this session. Closing the window will quit the app instead of hiding it.";

/// The doorbell's interface on `/App` (the same text as the bus name, a different thing).
const APP_INTERFACE: &str = "io.github.elienop.SoftKnob";

/// Where KDE's launcher is expected to put the activation token for the program it
/// starts from an entry with `StartupNotify=true` (winit names the same variable and asks for
/// that key, winit-0.30.13 src/platform/startup_notify.rs:17-18, 33-34). Not confirmed for KDE's
/// launcher library: kio's compiled `libKF6KIOGui.so.6` names the variable, and under which
/// condition it sets it is unknown. Nothing in this process reads or
/// clears it before a second copy's doorbell: winit reads it only when app code asks (:58-68)
/// and eframe never does.
const LAUNCH_TOKEN_VAR: &str = "XDG_ACTIVATION_TOKEN";

type Props = HashMap<String, OwnedValue>;

/// The `(sa(iiay)ss)` of the item's `ToolTip` property: icon name, icon pixels, title, description.
type ToolTip = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

fn signature(text: &str) -> Option<Signature> {
    Signature::try_from(text).ok()
}

fn vstr(text: &str) -> Value<'static> {
    Value::Str(Str::from(text.to_string()))
}

fn ovariant(value: Value<'static>) -> OwnedValue {
    OwnedValue::try_from(value).unwrap_or_else(|_| OwnedValue::from(Str::from(String::new())))
}

fn item_props(kind: &str, label: &str) -> Props {
    let mut map = Props::new();
    map.insert("type".into(), OwnedValue::from(Str::from(kind.to_string())));
    map.insert("enabled".into(), OwnedValue::from(true));
    map.insert("visible".into(), OwnedValue::from(true));
    map.insert("label".into(), OwnedValue::from(Str::from(label.to_string())));
    map
}

fn root_props() -> Props {
    let mut map = Props::new();
    map.insert(
        "children-display".into(),
        OwnedValue::from(Str::from("submenu")),
    );
    map.insert("enabled".into(), OwnedValue::from(true));
    map.insert("visible".into(), OwnedValue::from(true));
    map
}

/// One menu row, as the `(ia{sv}av)` the dbusmenu spec asks for, inside a variant.
/// `None` only if a signature constant were wrong, which is not worth crashing a tray
/// icon over.
fn item_variant(id: i32, kind: &str, label: &str) -> Option<OwnedValue> {
    let key_sig = signature("s")?;
    let variant_sig = signature("v")?;

    // A `a{sv}` dictionary: every value has to be a variant, so each one is wrapped.
    let mut dict = Dict::new(&key_sig, &variant_sig);
    for (key, value) in [
        ("type", vstr(kind)),
        ("enabled", Value::Bool(true)),
        ("visible", Value::Bool(true)),
        ("label", vstr(label)),
    ] {
        let _ = dict.append(vstr(key), Value::Value(Box::new(value)));
    }

    let empty = Array::new(&variant_sig);

    let structure = StructureBuilder::new()
        .append_field(Value::I32(id))
        .append_field(Value::Dict(dict))
        .append_field(Value::Array(empty))
        .build()
        .ok()?;

    Some(ovariant(Value::Structure(structure)))
}

/// The icon's name in the icon theme: the app's own id plus `-symbolic`, the freedesktop
/// naming for a one-colour icon that takes the colour of the panel it sits in. The file is
/// `packaging/icons/hicolor/<size>/apps/<name>.svg`, installed under an icon folder. It is
/// looked up by name, so it must not be a name another theme has an icon for: the lookup cuts
/// a name at its last dash and tries the shorter one in each theme before it moves on.
pub(crate) const TRAY_ICON_NAME: &str = "io.github.elienop.SoftKnob-symbolic";

/// The same mark as raw pixels, for a copy whose icon files are not installed in any icon
/// folder: Plasma's tray host builds the icon from `IconName` first and uses these only when
/// that name finds no file. Each is ARGB32 in network byte order (alpha first, not
/// premultiplied), as the specification asks, rendered from the small tray icon files in
/// `packaging/icons` by `tools/tray-pixmaps.py`: 16 and 22 pixels, and each at twice the size
/// for a screen with scaling. A pixmap cannot take the panel's colour, so these are painted
/// in the app's accent colour, a mid-tone that shows on a light panel and, more weakly, on a
/// dark one.
pub(crate) fn icon_pixmaps() -> Vec<(i32, i32, Vec<u8>)> {
    // Each file's length is part of its type here: a file that is not exactly side x side x 4
    // bytes fails the build. A tray host is handed the side and the bytes separately and may
    // draw side x side pixels without checking that the bytes are all there.
    const P16: &[u8; 16 * 16 * 4] = include_bytes!("tray-pixmap-16.argb");
    const P22: &[u8; 22 * 22 * 4] = include_bytes!("tray-pixmap-22.argb");
    const P32: &[u8; 32 * 32 * 4] = include_bytes!("tray-pixmap-32.argb");
    const P44: &[u8; 44 * 44 * 4] = include_bytes!("tray-pixmap-44.argb");
    vec![
        (16, 16, P16.to_vec()),
        (22, 22, P22.to_vec()),
        (32, 32, P32.to_vec()),
        (44, 44, P44.to_vec()),
    ]
}

pub struct Sni {
    id: String,
    title: String,
    icon: Vec<(i32, i32, Vec<u8>)>,
    notify: Notify,
    tokens: TokenSlot,
}

// `spawn = false` - the token and the click it belongs to arrive as two calls back to
// back, and zbus otherwise runs each call in a task of its own, which "may not be run in the
// order in which they were called" (zbus-5.19.0 src/object_server/interface/mod.rs:42-48,
// object_server/mod.rs:417-445). Without spawning, the connection's one dispatch task runs each
// call to the end before it reads the next (connection/mod.rs:924-955), so the token is stored
// before the click looks for it. Nothing here waits: every method returns at once. The
// attribute is read back through zbus (`method_spawning`), so taking it off any of the three
// objects turns `raise` (item, menu) or `relaunch` (doorbell) red.
#[interface(name = "org.kde.StatusNotifierItem", spawn = false)]
impl Sni {
    /// Left click on the icon: this is what "clicking the tray icon opens the window"
    /// means for a StatusNotifierItem.
    fn activate(&mut self, _x: i32, _y: i32) {
        (self.notify)(TrayCmd::Open, self.tokens.take());
    }

    /// Middle click.
    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        (self.notify)(TrayCmd::Open, self.tokens.take());
    }

    /// Right click, for hosts that do not show the menu themselves.
    fn context_menu(&mut self, _x: i32, _y: i32) {
        (self.notify)(TrayCmd::Open, self.tokens.take());
    }

    /// KDE's tray sends an xdg-activation token right before a click (see
    /// `TokenSlot`). It is untrusted input from the session bus: checked and bounded by
    /// `Token::from_bus`; this code never prints it (libwayland does under `WAYLAND_DEBUG`), and it is
    /// kept only until the next click takes it, or `TOKEN_TTL`.
    #[zbus(name = "ProvideXdgActivationToken")]
    fn provide_xdg_activation_token(&mut self, token: &str) {
        self.tokens.put(token);
    }

    fn scroll(&mut self, _delta: i32, _orientation: &str) {}

    #[zbus(property)]
    fn category(&self) -> String {
        "ApplicationStatus".into()
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.id.clone()
    }

    #[zbus(property)]
    fn title(&self) -> String {
        self.title.clone()
    }

    #[zbus(property)]
    fn status(&self) -> String {
        "Active".into()
    }

    #[zbus(property, name = "ItemIsMenu")]
    fn item_is_menu(&self) -> bool {
        false
    }

    /// The one-colour mark by theme name, as KDE tray icons expect: the host draws it in
    /// the panel's own text colour. When no icon folder holds it, the pixmaps below are shown.
    #[zbus(property, name = "IconName")]
    fn icon_name(&self) -> String {
        TRAY_ICON_NAME.into()
    }

    /// Empty: the icon files are found in the standard icon folders, not in a folder of the
    /// app's own. The interface declares this property as one string.
    #[zbus(property, name = "IconThemePath")]
    fn icon_theme_path(&self) -> String {
        String::new()
    }

    #[zbus(property, name = "IconPixmap")]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        self.icon.clone()
    }

    /// The hover text. On a Plasma panel the tray shows this property's title as the hover's
    /// first line and its description as the second; an item with no tooltip title shows no
    /// hover there, whatever its `Title`. The title is the item's own `Title` (one source), with
    /// no icon and no description. The value never changes, so no `NewToolTip` signal is sent.
    #[zbus(property, name = "ToolTip")]
    fn tool_tip(&self) -> ToolTip {
        (String::new(), Vec::new(), self.title.clone(), String::new())
    }

    #[zbus(property)]
    fn menu(&self) -> zvariant::ObjectPath<'static> {
        zvariant::ObjectPath::from_static_str_unchecked("/Menu")
    }
}

/// The second-copy doorbell: `Show` is all a would-be second instance needs to call
/// on the name `io.github.elienop.SoftKnob` to bring the first copy's window back.
/// A second copy may hand over its launcher's activation token first
/// (`ProvideXdgActivationToken`); it waits in a slot of this object's own - not the tray item's -
/// for the `Show` that follows it.
pub struct AppIface {
    notify: Notify,
    tokens: TokenSlot,
}

// `spawn = false` for the same reason as `Sni`: the token and the `Show` arrive as two
// calls back to back (D-Bus keeps one sender's messages in order), and only the connection's
// one dispatch task keeps them in that order (object_server/mod.rs:417-449 runs a method
// inline unless the interface spawns). Both methods return at once.
#[interface(name = "io.github.elienop.SoftKnob", spawn = false)]
impl AppIface {
    /// The launcher's activation token, from a second copy (`ring_doorbell`). The
    /// same untrusted-input rules as the tray's token: `Token::from_bus`'s bounds (a refused
    /// one empties the slot), used by the next `Show` at most once, refused when that `Show`
    /// comes later than `TOKEN_TTL`, never printed by this code, never in any environment.
    #[zbus(name = "ProvideXdgActivationToken")]
    fn provide_xdg_activation_token(&mut self, token: &str) {
        self.tokens.put(token);
    }

    /// With a token just handed over, the window comes forward the tray click's way
    /// (`main::tray_open_or_quit`: activated, no request for attention); without one - a start
    /// from a terminal, a launcher that gives none, a second copy that sends no token - it is
    /// the plain Open (re-read, ask for attention). The slot holds whatever the last
    /// token call left, for up to `TOKEN_TTL`, so a `Show` with no token call of its own can
    /// still find one (module doc).
    fn show(&mut self) {
        (self.notify)(TrayCmd::Open, self.tokens.take());
    }
}

/// The doorbell object `run` serves at `/App`; the self-test's `relaunch` step serves the same
/// one (`serve_app`).
fn app_iface(notify: &Notify) -> AppIface {
    AppIface {
        notify: Arc::clone(notify),
        tokens: TokenSlot::default(),
    }
}

/// For the self-test only: the doorbell `run` serves, at the same path on `conn`, with
/// no name claimed (the step claims a private one itself).
pub(crate) async fn serve_app(conn: &zbus::Connection, notify: Notify) -> zbus::Result<()> {
    conn.object_server().at("/App", app_iface(&notify)).await?;
    Ok(())
}

/// The activation token this start was given, if it passes `Token::from_bus`. Read
/// once, by a copy that has just learned it is the second one - before any window or event
/// loop exists in it (main.rs `wait_for_verdict`), so nothing has read or cleared the variable.
fn launcher_token() -> Result<Token, Handover> {
    match std::env::var_os(LAUNCH_TOKEN_VAR) {
        None => Err(Handover::NoneGiven),
        Some(raw) => raw.to_str().and_then(Token::from_bus).ok_or(Handover::Refused),
    }
}

/// A second copy rings the first copy's doorbell on `bus_name`: with a token, first
/// `ProvideXdgActivationToken(token)`, then `Show`. Both are NO-REPLY calls: a
/// wedged first copy cannot stall this one, because `Connection::send` returns once the message
/// is written (zbus-5.19.0 src/connection/mod.rs:220-230) and nothing waits for an answer. The
/// token goes first so that a first copy that knows the token call already holds it in its slot
/// when the `Show` behind it runs and takes it (the first copy runs both inline, in the order
/// they arrive: `spawn = false` on `AppIface`); sent the other way round, the `Show` finds the
/// slot empty and the window only asks for attention (the self-test's `relaunch` step catches
/// that).
/// `Show` is still sent after a token for a first copy that does not know the token method (it
/// answers that one with an error and runs nothing) - the reason `Show` is sent at all, not the
/// reason for the order.
async fn ring_doorbell(conn: &zbus::Connection, bus_name: &str, token: Result<Token, Handover>) -> Doorbell {
    let no_reply = || zbus::message::Flags::NoReplyExpected;
    let handover = match token {
        Ok(token) => {
            let msg = zbus::Message::method_call("/App", "ProvideXdgActivationToken")
                .and_then(|b| b.with_flags(no_reply()))
                .and_then(|b| b.destination(bus_name))
                .and_then(|b| b.interface(APP_INTERFACE))
                .and_then(|b| b.build(&(token.into_text(),)));
            match msg {
                Ok(msg) if conn.send(&msg).await.is_ok() => Handover::Sent,
                _ => Handover::Failed,
            }
        }
        Err(why) => why,
    };
    // The doorbell itself: the same message a second copy that sends no token sends
    // (Flags::NoReplyExpected, message/builder.rs:54-63).
    let bell = zbus::Message::method_call("/App", "Show")
        .and_then(|b| b.with_flags(no_reply()))
        .and_then(|b| b.destination(bus_name))
        .and_then(|b| b.interface(APP_INTERFACE))
        .and_then(|b| b.build(&()));
    let show = match bell {
        Ok(msg) => conn.send(&msg).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    Doorbell { handover, show }
}

pub struct Menu {
    items: Vec<(i32, &'static str, Option<TrayCmd>)>,
    notify: Notify,
    tokens: TokenSlot,
}

// `spawn = false` for the same reason as `Sni`: the token arrives on the item, the
// click on the menu, back to back, and one dispatch task keeps them in that order.
#[interface(name = "com.canonical.dbusmenu", spawn = false)]
impl Menu {
    fn get_layout(
        &mut self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, (i32, Props, Vec<OwnedValue>)) {
        let children: Vec<OwnedValue> = if parent_id == 0 {
            self.items
                .iter()
                .filter_map(|(id, label, cmd)| {
                    let kind = if cmd.is_none() { "separator" } else { "standard" };
                    item_variant(*id, kind, label)
                })
                .collect()
        } else {
            Vec::new()
        };
        (0, (parent_id.max(0), root_props(), children))
    }

    fn event(
        &mut self,
        id: i32,
        event_id: &str,
        _data: OwnedValue,
        _timestamp: u32,
    ) -> fdo::Result<()> {
        // Every event takes the slot (KDE also sends a token before the menu's
        // "opened"), and only a click on Open passes it on; with any other item it is dropped.
        let token = self.tokens.take();
        if event_id == "clicked" {
            if let Some((_, _, Some(cmd))) = self.items.iter().find(|(item_id, _, _)| *item_id == id) {
                let token = if *cmd == TrayCmd::Open { token } else { None };
                (self.notify)(*cmd, token);
            }
        }
        Ok(())
    }

    #[zbus(name = "AboutToShow")]
    fn about_show(&mut self, _id: i32) -> bool {
        true
    }

    fn get_group_properties(&mut self, ids: Vec<i32>, _property_names: Vec<String>) -> Vec<(i32, Props)> {
        ids.into_iter()
            .map(|id| {
                let (kind, label) = self
                    .items
                    .iter()
                    .find(|(item_id, _, _)| *item_id == id)
                    .map(|(_, label, cmd)| {
                        (if cmd.is_none() { "separator" } else { "standard" }, *label)
                    })
                    .unwrap_or(("standard", ""));
                (id, item_props(kind, label))
            })
            .collect()
    }

    // The spec name of this method is GetProperty; zbus would otherwise export the
    // Rust name `property_get` as "PropertyGet" (zbus_macros
    // converts snake_case method names to PascalCase).
    #[zbus(name = "GetProperty")]
    fn property_get(&mut self, id: i32, name: String) -> fdo::Result<(OwnedValue, Vec<String>)> {
        match name.as_str() {
            "visible" | "enabled" => Ok((OwnedValue::from(true), Vec::new())),
            "type" => {
                let kind = self
                    .items
                    .iter()
                    .find(|(item_id, _, _)| *item_id == id)
                    .map(|(_, _, cmd)| if cmd.is_none() { "separator" } else { "standard" })
                    .unwrap_or("standard");
                Ok((OwnedValue::from(Str::from(kind.to_string())), Vec::new()))
            }
            "label" => Ok((
                OwnedValue::from(Str::from(
                    self.items
                        .iter()
                        .find(|(item_id, _, _)| *item_id == id)
                        .map(|(_, label, _)| *label)
                        .unwrap_or("")
                        .to_string(),
                )),
                Vec::new(),
            )),
            "children-display" => Ok((OwnedValue::from(Str::from("submenu")), Vec::new())),
            other => Err(fdo::Error::Failed(format!("unknown property {other}"))),
        }
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn status(&self) -> String {
        "Show".into()
    }

    #[zbus(property, name = "TextDirection")]
    fn text_direction(&self) -> String {
        "ltr".into()
    }

    #[zbus(property, name = "ItemIsMenu")]
    fn item_is_menu(&self) -> bool {
        true
    }
}

/// Starts the tray thread. The returned receiver carries one `TrayStart` verdict
/// (Owner, with the icon's state; SecondInstance; BusError; Failed) and plain-words notes
/// for Settings, the first of them before an `Owner` verdict. A
/// verdict other than Owner ends the copy in main WITHOUT touching the monitor - an
/// unavailable guard does not "never stop the app", it stops this copy, loudly.
/// `bus_name` is the single-instance name; a normal run passes `APP_BUS_NAME`, and
/// the self-test's `single_instance_probe` uses the same request sequence on a
/// private name so it cannot disturb a running copy of the app.
/// `watcher` is the tray watcher's bus name: `WATCHER_NAME` in a normal run, a
/// private name in the self-test's children.
pub fn spawn(
    title: &str,
    notify: Notify,
    bus_name: &str,
    watcher: &str,
) -> Result<std::sync::mpsc::Receiver<TrayMsg>, Box<dyn std::error::Error + Send + Sync>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let title = title.to_string();
    let bus_name = bus_name.to_string();
    let watcher = watcher.to_string();
    std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            // `run` keeps the connection alive for the life of the app. Whatever
            // goes wrong, main first gets a verdict so it can decide about the window.
            // `run` returns an error only from building the connection, BEFORE the
            // claim. After a `Taken` or `BusError` verdict it returns `Ok` (main ends that copy);
            // after an `Owner` verdict it never returns, so an owner's connection, and with it
            // the single-instance name, lives as long as the process.
            if let Err(e) = async_io::block_on(run(title, notify, bus_name, watcher, tx.clone())) {
                // This verdict makes MAIN exit (we cannot tell
                // whether another copy holds the name), so it must not say "the
                // window still works". State
                // what it is: the connection/guard failed and this copy cannot run.
                let _ = tx.send(TrayMsg::Start(TrayStart::Failed(format!(
                    "could not start the tray / single-instance guard ({e})"
                ))));
            }
        })?;
    Ok(rx)
}

/// The tray item and its menu, sharing one token slot. `run` serves these, and so does the
/// self-test's `raise` step (`serve_items`), so the check drives the very objects KDE talks to.
fn items(title: String, notify: &Notify) -> (Sni, Menu) {
    let tokens = TokenSlot::default();
    (
        Sni {
            id: "softknob".into(),
            title,
            icon: icon_pixmaps(),
            notify: Arc::clone(notify),
            tokens: tokens.clone(),
        },
        Menu {
            // Open, Screen off, a separator, then Quit - Quit is deliberately
            // separated from the everyday items.
            items: vec![
                (1, "Open SoftKnob", Some(TrayCmd::Open)),
                (2, "Screen off", Some(TrayCmd::ScreenOff)),
                (3, "", None),
                (4, "Quit", Some(TrayCmd::Quit)),
            ],
            notify: Arc::clone(notify),
            tokens,
        },
    )
}

/// For the self-test only: the item and menu `run` serves, served at the same paths
/// on `conn`, with no bus name claimed and no watcher registration - the check's private bus
/// has no tray, and a running copy of the app owns the real names.
pub(crate) async fn serve_items(conn: &zbus::Connection, notify: Notify) -> zbus::Result<()> {
    let (sni, menu) = items(crate::ui::APP_TITLE.into(), &notify);
    conn.object_server().at("/StatusNotifierItem", sni).await?;
    conn.object_server().at("/Menu", menu).await?;
    Ok(())
}

/// For the self-test only: whether zbus will run each method call
/// of the three objects `run` serves in a task of its own, read back through zbus's public
/// `Interface::spawn_tasks_for_methods` (zbus-5.19.0 src/object_server/interface/mod.rs:42-48;
/// the `#[interface]` macro answers it with the `spawn` attribute, zbus_macros-5.19.0
/// src/iface.rs:336, 894-897). That is the value zbus stores when an object is served
/// (`ArcInterface::new`, interface/mod.rs:152-160) and dispatches by (object_server/mod.rs:
/// 414-449). Each object is built by the same constructor `run` uses (`app_iface`, `items`),
/// with a handler that does nothing. All three must answer `false`: a token and the call it
/// belongs to arrive back to back and must run in that order.
pub(crate) fn method_spawning() -> [(&'static str, bool); 3] {
    use zbus::object_server::Interface as _;
    let notify: Notify = Arc::new(|_, _| {});
    let (sni, menu) = items(String::new(), &notify);
    [
        ("/App", app_iface(&notify).spawn_tasks_for_methods()),
        ("/StatusNotifierItem", sni.spawn_tasks_for_methods()),
        ("/Menu", menu.spawn_tasks_for_methods()),
    ]
}

async fn run(
    title: String,
    notify: Notify,
    bus_name: String,
    watcher: String,
    report: std::sync::mpsc::Sender<TrayMsg>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let sni_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let (sni, menu) = items(title, &notify);

    // Serve all objects up front; the well-known names are requested after, so the
    // single-instance verdict is known before anything is advertised.
    // NO `.method_timeout(...)` here. That
    // per-connection cap (zbus-5.19.0 connection/builder.rs:479-488, applied at
    // connection/mod.rs:269-273) also times out the NAME CLAIM itself
    // (`request_name_with_flags` goes through the same call_method, :593-601): a
    // bus that took longer than 3 s to answer would turn the guard's answer into
    // "unknown", and answering "unknown" with "go ahead" lets a second copy register its
    // own icon and run `ddcutil detect` beside the first (measured). The claim
    // simply waits for the bus
    // daemon, which answers RequestName itself - never by asking another app -
    // and the only call before the verdict that talks to another process (the `Show`
    // doorbell) is a no-reply message. The watcher's registration, which waits on the
    // watcher as long as it takes, runs after the verdict (`keep_in_tray`).
    let conn = connection::Builder::session()?
        .serve_at("/App", app_iface(&notify))?
        .serve_at("/StatusNotifierItem", sni)?
        .serve_at("/Menu", menu)?
        .build()
        .await?;

    // Single instance first: own the app-wide name, or find that another copy does.
    // zbus turns a "name exists" answer into `Error::NameTaken` when `DoNotQueue` is
    // set (zbus-5.19.0/src/error.rs:148: "name already taken on the bus"), so that
    // error - not a reply variant - is the second-copy signal.
    match claim_name(&conn, &bus_name).await {
        Claim::Owned => {}
        Claim::Taken => {
            // Another copy owns the name. Ring its doorbell so the running copy shows a
            // window instead of a silent exit, then this copy quits - no icon is
            // ever registered, so nothing briefly appears in the panel.
            // The doorbell is a NO-REPLY call: an awaited `call_method` would be the very
            // thing a 3 s timeout would have to bound, and a wedged first copy cannot
            // stall this one (`ring_doorbell`).
            // With the launcher's activation token sent first, when this start was
            // given one that passes the bounds.
            let bell = ring_doorbell(&conn, &bus_name, launcher_token()).await;
            let _ = report.send(TrayMsg::Start(TrayStart::SecondInstance(bell)));
            return Ok(());
        }
        Claim::BusError(e) => {
            // "The claim errored" is NOT "no other copy".
            // A policy refusal, a mid-claim disconnect - any of them leaves this
            // copy unable to tell whether it is the only one, and an unknown
            // verdict never touches the monitor (a "keep going, the window matters more
            // than the guard" arm would break that).
            // main ends this copy with the reason on stderr.
            let _ = report.send(TrayMsg::Start(TrayStart::BusError(e)));
            return Ok(());
        }
    }

    // This copy owns the name, and that answer came from the bus daemon
    // itself - it IS the single-instance verdict, so it goes to main now. It does not wait
    // for the tray watcher, another program that may take its time at a login (about 30 s on
    // 2026-12-21, longer than main's 15 s wait). A close must not strand a process
    // with no window and no icon: that is kept
    // by the icon's own state, which main reads at the close. The note goes first so that main
    // hands the window a true one from its first frame.
    let icon = TrayIcon::default();
    let _ = report.send(TrayMsg::Note(NOTE_NOT_READY.into()));
    let _ = report.send(TrayMsg::Start(TrayStart::Owner(icon.clone())));
    keep_in_tray(&conn, &sni_name, &watcher, &icon, &report).await;

    // Keep the connection, and the tasks that answer its calls, alive (`keep_in_tray` returns
    // only if it can no longer watch the bus; the name must stay held either way).
    std::future::pending::<()>().await;
    Ok(())
}

/// The icon's registration, for the life of an owner. The way an
/// established StatusNotifierItem library does it (ksni 0.3.7 `src/service.rs`): ask the watcher
/// once (:84); if that fails, the watcher "may appear later" (:89); then follow
/// `NameOwnerChanged` for the watcher's name (:130-133) and register again whenever it gets an
/// owner (:141-148), the icon being gone while it has none (:163-164). Two differences, on
/// purpose: the subscription comes BEFORE the first attempt here, so a watcher that takes its
/// name between a failed attempt and the subscription is not missed (ksni subscribes after);
/// and ksni goes on waiting only when the watcher is unknown (`ServiceUnknown`, :88) and ends
/// its service on any other error (:99-105), where this loop goes on waiting for an owner
/// change after every error.
/// Nothing here runs on a clock: the registration call carries no timeout (a slow watcher is
/// waited for, however long - nothing else waits on it any more), and between attempts the
/// thread sleeps until the bus daemon reports a change of owner. Nothing here touches the
/// monitor. The same path brings the icon back after kded6 restarts: the old owner goes
/// (icon down), a new one comes (registered again). A plasmashell restart needs nothing from
/// here: the watcher keeps its list and the new tray host reads it.
async fn keep_in_tray(
    conn: &zbus::Connection,
    sni_name: &str,
    watcher: &str,
    icon: &TrayIcon,
    report: &std::sync::mpsc::Sender<TrayMsg>,
) {
    let note = |text: &str| {
        let _ = report.send(TrayMsg::Note(text.into()));
    };
    // The bus daemon answers the stream's three calls itself (two `AddMatch`, and
    // `GetNameOwner` of the bus; zbus-5.19.0 src/proxy/mod.rs:1163-1189); `dbus` stays alive with the stream.
    let dbus = fdo::DBusProxy::new(conn).await;
    let mut owners = match &dbus {
        Ok(dbus) => dbus.receive_name_owner_changed_with_args(&[(0, watcher)]).await.ok(),
        Err(_) => None,
    };
    let mut attempt = true;
    loop {
        if attempt {
            note(NOTE_NOT_READY);
            match register(conn, sni_name, watcher).await {
                Ok(()) => {
                    icon.set(true);
                    note(NOTE_IN_TRAY);
                }
                // Without a stream nothing will tell this loop of a watcher that starts later,
                // so the note must not promise the icon will follow.
                Err(_) if owners.is_none() => note(NOTE_NO_TRAY_FINAL),
                Err(_) => note(NOTE_NO_TRAY),
            }
        }
        // Without a stream (the subscription failed) there is nothing left to wait for; the
        // caller keeps the connection, and so the name, alive.
        let Some(stream) = owners.as_mut() else { return };
        match stream.next().await {
            Some(change) => {
                // Any change takes the icon down: the registration belonged to the old owner.
                icon.set(false);
                attempt = change.args().is_ok_and(|a| a.new_owner().is_some());
                if !attempt {
                    note(NOTE_NO_TRAY);
                }
            }
            None => return,
        }
    }
}

enum Claim {
    Owned,
    Taken,
    BusError(String),
}

async fn claim_name(conn: &zbus::Connection, name: &str) -> Claim {
    match conn
        .request_name_with_flags(name, fdo::RequestNameFlags::DoNotQueue.into())
        .await
    {
        Ok(fdo::RequestNameReply::PrimaryOwner) | Ok(fdo::RequestNameReply::AlreadyOwner) => {
            Claim::Owned
        }
        Ok(other) => {
            // InQueue should be impossible with DoNotQueue; treat any other answer
            // the same way as NameTaken: not ours.
            let _ = other;
            Claim::Taken
        }
        Err(zbus::Error::NameTaken) => Claim::Taken,
        Err(e) => Claim::BusError(e.to_string()),
    }
}

/// The item's own bus name, then the watcher's registration. Both must answer before
/// the icon counts as up. The name is asked for at every attempt; from the second on zbus
/// answers `AlreadyOwner` without a call (zbus-5.19.0 src/connection/mod.rs:571-572).
/// Re-registration when the watcher (kded6) restarts is `keep_in_tray`'s, through zbus's
/// `receive_name_owner_changed_with_args` (generated from the signal at src/fdo/dbus.rs:381-387).
async fn register(conn: &zbus::Connection, sni_name: &str, watcher: &str) -> Result<(), String> {
    conn.request_name(sni_name)
        .await
        .map_err(|e| e.to_string())?;
    conn.call_method(
        Some(watcher),
        "/StatusNotifierWatcher",
        Some("org.kde.StatusNotifierWatcher"),
        "RegisterStatusNotifierItem",
        &sni_name,
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// The single-instance guard's exact name-claim sequence, on a caller-chosen name,
/// run twice: the first copy must own it, the second must be turned away with
/// `NameTaken` - the very signal `run` above reads. `--self-test` calls this with a
/// private name so a running copy of the app (which owns `io.github.elienop.SoftKnob`)
/// is not touched. What no in-test probe can cover is KDE's own watcher
/// and the icon's appearance in Plasma's panel; those need a person's eyes.
/// The registration itself is checked against a
/// watcher the check stages on its private bus (`traylate`, `trayslow`).
pub fn single_instance_probe(name: &str) -> Result<String, String> {
    async_io::block_on(async move {
        let first = zbus::Connection::session()
            .await
            .map_err(|e| format!("session bus: {e}"))?;
        match claim_name(&first, name).await {
            Claim::Owned => {}
            Claim::Taken => return Err(format!("{name} was already owned before the probe")),
            Claim::BusError(e) => return Err(format!("first claim failed: {e}")),
        }
        let second = zbus::Connection::session()
            .await
            .map_err(|e| format!("session bus: {e}"))?;
        let verdict = claim_name(&second, name).await;
        drop(second);
        drop(first);
        match verdict {
            Claim::Taken => Ok(format!(
                "{name}: first copy owns it, second copy is turned away with NameTaken, \
                 exactly as the guard reads it (zbus-5.19.0 connection/mod.rs:704, error.rs:148)"
            )),
            Claim::Owned => Err(format!("second claim was allowed: {name} is not guarded")),
            Claim::BusError(e) => Err(format!("second claim failed in an unexpected way: {e}")),
        }
    })
}
