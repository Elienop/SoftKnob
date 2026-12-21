//! The window: one main screen. The left column is always visible and carries the monitor card
//! and the picture modes as a grouped vertical list (GAME / GENERAL / ADVANCED),
//! the way LG's own software groups them (grouping only, the look is this
//! app's own). The right side has a small tab row (Monitor · Sound & power · Profiles ·
//! Settings, plus Diagnostics when switched on) and the Monitor tab's three labelled
//! columns, BASIC / COLOUR / GAME, mirroring that grouping.
//!
//! Rules this file encodes:
//! * everything in the left column shares one centre line (glyph, name, resolution,
//!   separator, group headings, mode items);
//! * an 8 px grid; ONE row pitch (80 px) for every row kind, drawn exactly: after
//!   every fixed block the parent cursor is advanced by an explicit rect
//!   (`advance_cursor_after_rect`), because `allocate_new_ui` alone SETS the cursor
//!   to the child's bottom and silently ignores the reserved height;
//!   a lock appearing moves no pixel outside its slot;
//! * the type scale: 22 px title, 16 px body/labels/values/tabs, 14 px helper, 13 px
//!   capitals for group headings - nothing below 13 px; slider values use the SAME
//!   body face as their labels (Ubuntu-Light's digits are already tabular): no second
//!   typeface anywhere in the app; the value's right edge sits on the column's right
//!   edge (a slider's rail ends 2 px short of it), and a locked slider's padlock stands
//!   in one fixed column 8 px left of where a three-digit number begins; a locked
//!   dropdown's padlock ends on the value's edge (the padlock's rect is computed from
//!   the value zone - reading
//!   `cursor().min` in a reversed layout and painting at it put the padlock at
//!   x = -infinity, egui-0.31.1/src/layout.rs:409-411);
//! * the content block keeps a FIXED gutter from the sidebar at every window width
//!   and extra width collects on the right. (Centring the content, with extra width
//!   becoming margin around it, put the controls 1026 px from the mode list at a
//!   3440 px window.)
//! * the intro line and the lock sentence share ONE fixed 24 px slot on every tab,
//!   with "Try again", a boxed button like Save's but 24 px tall, 8 px after the sentence;
//! * row states: Adjustable, Applying (grey number from the release until the monitor
//!   answers; bright while the handle is held), Locked (dimmed control + drawn
//!   lock mark; the rule sentence shows ONCE in the shared status slot, and "Try again"
//!   clears the locks - not a per-row reserved line), read-only rows naming the monitor's
//!   own menu, "not reported";
//! * no in-app top bar: Quit lives in the tray menu, Refresh is a small glyph in
//!   the bottom bar next to "Updated 4 s ago"; normal pages carry no developer
//!   text - raw numbers and codes are behind Diagnostics.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::codes::{self, Panel, Spec};
use crate::ddcutil::{CapEntry, Monitor, Reading};
use crate::engine::{Engine, Event, Job};
use crate::profiles::{self, Store};
use crate::tray::TrayMsg;

pub const APP_TITLE: &str = "SoftKnob";

/// The lock line's button: what it does - clears the lock so the next change is tried
/// again. (Not "Check again", which would promise a read that never happens.)
const TRY_AGAIN: &str = "Try again";
/// What "Try again" does, in the user's words: it clears the lock; nothing is sent until
/// the next change, and the monitor then decides again.
const TRY_AGAIN_HELP: &str = "Clears the lock. The monitor decides again on your next change.";
/// The bottom bar's line, and the disabled mode list's hover, while a monitor is known but
/// its picture mode is not. True whether the first read is still on its way or has failed or
/// left the mode out: nothing reads again by itself. It names no action on purpose: this line
/// is up for the half second of every start while the first read is in flight, and a failed
/// read puts its own notice in the slot ahead of it; the Refresh button sits beside the age
/// either way.
const MODE_NOT_READ: &str = "The picture mode has not been read yet.";

// ---------------------------------------------------------------- geometry
//
// The fixed grid, sized for a 45" 3440x1440 monitor at about 83 PPI.

/// The always-visible left column: monitor card + grouped mode list. 312 px fits
/// the 280 px mode buttons and their 16 px names ("Color Weakness" at 16 px ≈
/// 135 px) with the 16 px inner margin the card uses on each side.
pub const SIDEBAR_W: f32 = 312.0;
/// One content column on the Monitor/Screen tabs. Fixed; it never stretches.
pub const COL_W: f32 = 336.0;
/// Gap between content columns (generous, for breathing room).
pub const COL_GAP: f32 = 40.0;
/// Three columns and two gaps: the content block's fixed width.
pub const CONTENT_W: f32 = 3.0 * COL_W + 2.0 * COL_GAP;
/// The FIXED gutter between the sidebar's right edge and the content block at
/// every window width: nav and content read as one composition, and extra width
/// collects on the right.
pub const CONTENT_GUTTER: f32 = 56.0;
/// Default window: the content block with clear margin around it.
pub const WIN_DEFAULT: [f32; 2] = [1600.0, 900.0];
/// Minimum window, MEASURED at this size, not assumed:
/// 312 sidebar + 24 central margin + 56 gutter + 1088 content + 24 right margin =
/// 1504, plus the 10 px the Diagnostics solid scrollbar reserves so the fixed gutter
/// never has to collapse at the minimum: 1520 wide. Tall: 840 = the sidebar's measured
/// content bottom (780 px, re-measured every run by the self-test's `fit` step, which
/// fails if it grows) plus the 16 px top margin and the 40 px the bottom bar reserves
/// inside the sidebar's frame, rounded up to the 8 px grid. Every mode row
/// (Calibration 2 included) fits at this size.
pub const WIN_MIN: [f32; 2] = [1520.0, 840.0];

pub mod palette {
    use egui::Color32;
    // Measured: control fill 1.35:1, borders 3.07:1 against the base. Slider-handle
    // fills live in apply_style, not here.
    pub const BASE: Color32 = Color32::from_rgb(10, 10, 12);
    pub const CARD: Color32 = Color32::from_rgb(26, 26, 30);
    pub const CONTROL: Color32 = Color32::from_rgb(40, 40, 46);
    pub const HOVER: Color32 = Color32::from_rgb(52, 52, 60);
    pub const PRESSED: Color32 = Color32::from_rgb(64, 64, 72);
    pub const RAIL: Color32 = Color32::from_rgb(64, 64, 72);
    pub const HANDLE: Color32 = Color32::from_rgb(110, 110, 118);
    pub const BORDER: Color32 = Color32::from_rgb(94, 94, 100);
    pub const TEXT: Color32 = Color32::from_rgb(226, 226, 232); // never full white
    pub const MUTED: Color32 = Color32::from_rgb(150, 150, 160);
    // The accent colours only the selected tab/mode and slider fills - never a
    // focused or pressed button.
    pub const ACCENT: Color32 = Color32::from_rgb(184, 44, 88);
    // Brighter per-channel tints, readable against the rail.
    pub const RED: Color32 = Color32::from_rgb(200, 64, 64);
    pub const GREEN: Color32 = Color32::from_rgb(64, 170, 90);
    pub const BLUE: Color32 = Color32::from_rgb(80, 120, 230);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Monitor,
    Screen,
    Profiles,
    Settings,
    /// The diagnostics table; shown as a tab only when "Show diagnostics" is on.
    Advanced,
}

impl Page {
    /// The tabs that are always there (Diagnostics is a fifth, and only when switched
    /// on in Settings).
    const ALL: [(Page, &str); 4] = [
        (Page::Monitor, "Monitor"),
        (Page::Screen, "Sound & power"),
        (Page::Profiles, "Profiles"),
        (Page::Settings, "Settings"),
    ];

    /// `--start-page` accepts these spellings (the older Picture/Colour/Game page names
    /// still map to Monitor, which absorbed those pages).
    pub fn parse(name: &str) -> Option<Page> {
        match name.to_ascii_lowercase().as_str() {
            "monitor" | "picture" | "basic" | "colour" | "color" | "game" => Some(Page::Monitor),
            "screen" => Some(Page::Screen),
            "profiles" | "profile" | "presets" => Some(Page::Profiles),
            "settings" => Some(Page::Settings),
            "advanced" | "diagnostics" => Some(Page::Advanced),
            _ => None,
        }
    }

    fn intro(self) -> &'static str {
        match self {
            Page::Monitor => "The picture mode on the left decides what the monitor lets you change here.",
            Page::Screen => "The monitor\u{2019}s speaker volume, and switching the screen off.",
            Page::Profiles => "Save the settings you use for a game or for work, and put them back later.",
            Page::Settings => "How this app behaves on this PC.",
            Page::Advanced => "Every code this app knows, read-only.",
        }
    }
}

/// The file paths a run works on. A normal run gets the real ones; `--self-test`
/// and `--screenshot` get paths inside the stand-in's private folder, so a check
/// window can never load, rename or overwrite the user's real profiles file or
/// login entry (the App is *handed* its store, the way the engine is handed its
/// Programs).
pub struct AppPaths {
    pub profiles: PathBuf,
    pub autostart: PathBuf,
}

impl AppPaths {
    pub fn system() -> AppPaths {
        AppPaths {
            profiles: profiles::store_path(),
            autostart: profiles::autostart_path(),
        }
    }
}

/// A profile Apply in flight. It tracks the codes whose writes really went out,
/// not a count: a code skipped because its row had no value must
/// never leave the profile pending forever, and a Written event for a code the
/// profile did not send (a slider moved during the Apply) must not be counted
/// against it.
///
/// `refused` collects only codes the LOCK RULE judged Locked (or that got no answer
/// at all) - the same verdict the row itself shows. Collecting every
/// `result.is_err()` would be wrong: a write the panel moved to a nearby number is an
/// `Err` ("monitor kept 81, not 80") but the row stays live, and the tally would say
/// "Volume kept by Calibration 2" against the row's own "Volume is now 81."
pub(crate) struct PendingProfile {
    pub(crate) name: String,
    codes: BTreeSet<u8>,
    refused: Vec<String>,
    /// Dropdown settings whose value the window would never offer, skipped at Apply
    /// so the monitor never sees an off-list value. Named in the finish notice.
    skipped: Vec<String>,
}

/// One user gesture on one code, from its start until its last write is answered
/// (built on the pattern of LG's own app: starting a drag sends nothing, the value
/// goes out when the drag completes).
///
/// * `before` is the monitor's own last reported number, captured when the gesture
///   BEGAN - from `values`, which only real reads (and answered writes) ever
///   update. It is held against every answer of this gesture, so a paused drag, a
///   slow drag, a click and a key press can never be judged against an earlier
///   answer of their own. (Taking "before" afresh at every answer would judge a gesture's
///   later write against its own earlier one, which showed as a false Volume lock.)
/// * `preview`/`dirty`: during a drag the number follows the finger on screen, and
///   nothing goes to the monitor; `drag_end` sends the settled value ONCE. `dirty`
///   is false when the gesture never actually changed the value (a click onto the
///   current number) - that sends nothing and must not lock anything.
/// * `outstanding` counts this gesture's writes still unanswered by the engine.
#[derive(Debug, Default)]
pub(crate) struct Gesture {
    pub(crate) before: Option<u16>,
    pub(crate) preview: Option<u16>,
    pub(crate) dirty: bool,
    pub(crate) outstanding: usize,
}

/// How a write joins the per-code gesture bookkeeping (see `Gesture`).
enum GestureStart {
    /// A fresh gesture: anchor "before" to the monitor's number right now.
    New,
    /// The release of a tracked drag: the `drag_begin` anchor stands.
    DragRelease,
}

pub struct App {
    pub engine: Engine,
    status: Arc<Mutex<String>>,
    log: VecDeque<String>,

    pub(crate) monitor: Option<Monitor>,
    /// KDE's mode for this monitor's connector, read once on detect - never per frame.
    pub(crate) mode: Option<String>,
    pub(crate) detecting: bool,
    pub(crate) caps: BTreeMap<u8, CapEntry>,
    pub(crate) values: BTreeMap<u8, Reading>,
    /// What the user asked for, shown until the monitor's own answer arrives.
    pub(crate) desired: BTreeMap<u8, u16>,
    /// Codes the monitor kept its own value against, since the current picture mode
    /// was read. Cleared whenever the picture-mode reading changes, and by the
    /// "Try again" button.
    pub(crate) locked: BTreeMap<u8, u16>,
    /// The one live gesture per code: the lock rule judges
    /// every answer against THIS gesture's `before` - the monitor's own last
    /// reported number from before the gesture began - and never against a number
    /// that an earlier answer of the same gesture wrote. See `Gesture`.
    pub(crate) gestures: BTreeMap<u8, Gesture>,
    /// Set when the engine CONFIRMED one of our mode switches; the re-read that
    /// follows must not repeat it as an outside change (this does not park a number in
    /// `last_mode_read`, so the value we sent can never masquerade as a reading).
    mode_switch_ack: bool,
    last_mode_read: Option<u16>,
    pub(crate) last_update: Option<Instant>,

    pub(crate) page: Page,
    pub(crate) profiles: Store,
    pub(crate) profile_name: String,
    pub(crate) confirm_overwrite: Option<String>,
    pub(crate) pending_profile: Option<PendingProfile>,
    pub(crate) store_path: PathBuf,
    pub(crate) autostart_path: PathBuf,

    /// Stays visible (status bar slot) until the next action, never one frame.
    pub(crate) notice: Option<String>,

    /// The tray thread posts commands here (left click, menu items); main parks on
    /// the wake channel when no window is open to receive them.
    pub tray_queue: Arc<Mutex<VecDeque<crate::tray::TrayCmd>>>,
    /// The tray thread posts messages here: the start verdict, then plain-words notes.
    pub tray_rx: Option<std::sync::mpsc::Receiver<TrayMsg>>,
    pub(crate) tray_note: String,

    was_focused: bool,
    /// One read per raise: an Open that came with an activation token, drained in a
    /// frame where the window did not have focus, has asked the compositor to raise AND focus the
    /// window, and has started that raise's one re-read. The focus it asked for arrives in a LATER
    /// frame (from behind another window; and, as the two reads after a tray click on a shown
    /// window imply, after the click on the panel took the focus away - inferred, not seen),
    /// and is the same raise, so it starts no second
    /// read. This says that focus is still on its way. It ends at the first focus regain, or at
    /// the engine's next `Values`, `Info` or `Detected` (`drain_events`; also the `Info` of Screen
    /// off or of a failed capabilities read, which only ends it sooner), whichever comes first, so
    /// a focus that never comes (the compositor refused the token) cannot swallow a later Alt+Tab.
    /// `last_update` cannot stand in for it: a failed read does not move it.
    raise_awaits_focus: bool,
    frame: usize,
    /// Bottom y of the sidebar's drawn content: the self-test's `fit`
    /// step turns this into the measured minimum window height.
    pub(crate) sidebar_bottom: f32,
    /// y where the current page's content starts, right after the fixed status
    /// line: the self-test's `lockshift` step proves with this that a
    /// lock appearing moves nothing, and that every tab starts at the same height.
    pub(crate) page_top_y: f32,
    /// What the last frame really drew (labels with their numbers). The self-test reads
    /// this to prove the information is on screen, not just in a data structure.
    pub hud: Vec<String>,
    /// Set by the tray's Quit: the close handler then lets the loop end for good.
    pub quitting: bool,

    pub shot_after: Option<usize>,
    pub shot: Option<egui::ColorImage>,
    /// See `--lockdemo` in main.rs: screenshot mode only.
    pub lock_demo: bool,
    /// A check picture waits for the STATE it is
    /// named after, not a frame count. At 240 Hz a frame-counted shot lands about
    /// one frame before the lock arrives, so it shows the lock or misses it by
    /// luck. `shot_sent` stops the request repeating; `shot_ready_frames` counts
    /// the settle after the state first appears. If the state never comes within the
    /// cap the window just closes with no picture, and main errors.
    shot_sent: bool,
    shot_ready_frames: usize,
    /// Check pictures only (`--screenshot` with `--poke`): a few scripted
    /// input events fed through `eframe::App::raw_input_hook`, so a picture can show a
    /// keyboard-focused control or the state after a real pointer release. `None` in
    /// every normal run.
    pub poke: Option<Poke>,
}

impl App {
    pub fn new(
        engine: Engine,
        tray_queue: Arc<Mutex<VecDeque<crate::tray::TrayCmd>>>,
        paths: AppPaths,
    ) -> App {
        let status = Arc::clone(&engine.status);
        let (profiles, err) = profiles::load_from(&paths.profiles);
        let mut app = App {
            engine,
            status,
            log: VecDeque::new(),
            monitor: None,
            mode: None,
            detecting: true,
            caps: BTreeMap::new(),
            values: BTreeMap::new(),
            desired: BTreeMap::new(),
            locked: BTreeMap::new(),
            gestures: BTreeMap::new(),
            mode_switch_ack: false,
            last_mode_read: None,
            last_update: None,
            page: Page::Monitor,
            profiles,
            profile_name: String::new(),
            confirm_overwrite: None,
            pending_profile: None,
            store_path: paths.profiles,
            autostart_path: paths.autostart,
            notice: None,
            tray_queue,
            tray_rx: None,
            tray_note: String::from("Starting the tray\u{2026}"),
            was_focused: false,
            raise_awaits_focus: false,
            frame: 0,
            sidebar_bottom: 0.0,
            page_top_y: 0.0,
            hud: Vec::new(),
            quitting: false,
            shot_after: None,
            shot: None,
            lock_demo: false,
            shot_sent: false,
            shot_ready_frames: 0,
            poke: None,
        };
        if let Some(text) = err {
            app.notice = Some(format!(
                "Your saved profiles could not be read ({text}); they were moved aside, not overwritten."
            ));
        }
        app
    }

    /// Which page is showing. Used by `--self-test` to drive the window.
    pub fn goto(&mut self, page: Page) {
        self.page = page;
    }

    pub fn frame(&self) -> usize {
        self.frame
    }

    pub fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(text.into());
    }

    /// Main calls this when the window closes, so an open confirm dialog does not
    /// survive into the next window (it would reappear, including after a
    /// D-Bus-triggered reopen).
    ///
    /// Closing the window also ends open drags. A drag whose release is never
    /// delivered (pointer left the window, or the window closed mid-drag) would leave
    /// its on-screen preview sitting in `desired`, which a later, unrelated mouse
    /// release then wrote. A number nobody sent must never
    /// outlive the drag, so an un-sent drag preview is dropped here without sending
    /// it, exactly as a cancelled drag would end.
    pub fn close_dialogs(&mut self) {
        self.confirm_overwrite = None;
        self.cancel_open_drags();
    }

    /// End every held (dirty) drag without writing it: drop its on-screen preview
    /// and its gesture. Writes already in flight (outstanding > 0) are left alone -
    /// they were sent, and their answers still resolve normally.
    pub(crate) fn cancel_open_drags(&mut self) {
        let open: Vec<u8> = self
            .gestures
            .iter()
            .filter(|(_, g)| g.dirty)
            .map(|(code, _)| *code)
            .collect();
        for code in open {
            self.desired.remove(&code);
            self.gestures.remove(&code);
        }
    }

    fn push_log(&mut self, text: &str) {
        self.log.push_back(text.to_string());
        while self.log.len() > 12 {
            self.log.pop_front();
        }
    }

    /// Drains engine events into App state. `pub(crate)` so the windowless
    /// `gestures` self-test step can pump answers the way `update` does, without a
    /// window. The real window calls it from `update`.
    pub(crate) fn drain_events(&mut self) {
        while let Ok(event) = self.engine.events.try_recv() {
            // Every `Job::Refresh` ends in one of these three (engine.rs `read_all`:
            // `Values` or the "did not answer" `Info`; `detect`: `Detected`), so the wait for a
            // raise's focus ends no later than the raise's own read. An earlier job's answer can
            // end it sooner; that only costs a second read, never a missed one.
            if matches!(event, Event::Values(_) | Event::Info(_) | Event::Detected(_)) {
                self.raise_awaits_focus = false;
            }
            match event {
                Event::Detected(Ok((m, mode))) => {
                    self.detecting = false;
                    self.monitor = Some(m);
                    self.mode = mode;
                }
                Event::Detected(Err(text)) => {
                    self.detecting = false;
                    self.push_log(&text);
                }
                Event::Caps(c) => self.caps = c,
                Event::Values(v) => self.handle_values_event(v),
                Event::Written { code, value, readback, reread, result } => {
                    self.handle_written_event(code, value, readback, reread, result);
                }
                Event::Info(text) => self.set_notice(text),
            }
        }
    }

    /// A full read (`Event::Values`): mode-change locks, agreeing pending values, the new numbers.
    fn handle_values_event(&mut self, v: BTreeMap<u8, Reading>) {
        let new_mode = v.get(&0x15).and_then(|r| r.current);
        self.note_mode_reading_change(new_mode);
        // The notice for OUR confirmed switch was already given at the answer; this re-read must
        // not repeat it. The flag is consumed here, once, and `last_mode_read` only ever remembers
        // what was really READ - never what was sent.
        self.mode_switch_ack = false;
        self.last_mode_read = new_mode.or(self.last_mode_read);
        for (code, reading) in &v {
            if reading.current.is_some() {
                // A reading only releases a pending value when it agrees
                // with it. If it disagrees, an answer to
                // our own write is still on its way through the engine
                // (its Written event decides the lock rule) - so the new
                // batch does NOT clear `desired`: the number on screen and
                // the row's "Applying" state stay put until that answer,
                // and this gesture's "before" keeps being the monitor's
                // last reported number.
                if self.desired.get(code) == reading.current.as_ref() {
                    self.desired.remove(code);
                }
            }
        }
        self.values = v;
        self.last_update = Some(Instant::now());
    }

    /// A mode reading unlike the last one clears every lock, and says so unless it was our change.
    fn note_mode_reading_change(&mut self, new_mode: Option<u16>) {
        // Locks belong to a picture mode: if the mode reading changed -
        // however it changed, monitor menu or app - every lock clears.
        if let (Some(prev), Some(now)) = (self.last_mode_read, new_mode) {
            if prev != now {
                if !self.locked.is_empty() {
                    self.locked.clear();
                }
                if self.pending_profile.is_none() && !self.mode_switch_ack {
                    self.set_notice("The picture mode changed; all settings were read again.");
                }
            }
        }
    }

    /// One write's answer (`Event::Written`): verdict, the gesture's count, the profile's tally.
    fn handle_written_event(
        &mut self,
        code: u8,
        value: u16,
        readback: Option<u16>,
        reread: bool,
        result: Result<(), String>,
    ) {
        // ONE verdict per answer, decided right here and reused by the
        // profile tally below. `is_err` is not the lock rule: an answer
        // whose read-back sits NEAR the sent value ("monitor kept 81, not
        // 80") is an Err for the engine and an ACCEPTED move for the row.
        // Judging it twice, two ways, would give the row "Volume is now
        // 81." and the profile "Volume kept by Calibration 2." in the
        // same drain.
        let (locked_now, no_answer) = match result {
            Ok(()) => {
                self.take_confirmed_answer(code, value, readback);
                (false, false)
            }
            Err(_text) => self.take_unconfirmed_answer(code, value, readback, reread),
        };
        // The gesture has one fewer answer outstanding; it ends when the
        // last one arrives (and no drag is still sitting on it).
        if let Some(g) = self.gestures.get_mut(&code) {
            g.outstanding = g.outstanding.saturating_sub(1);
            if g.outstanding == 0 && !g.dirty {
                self.gestures.remove(&code);
            }
        }
        self.count_answer_for_profile(code, locked_now, no_answer);
    }

    /// A write the engine confirmed (`Ok`): store the read-back; a mode switch clears the locks.
    fn take_confirmed_answer(&mut self, code: u8, value: u16, readback: Option<u16>) {
        if self.desired.get(&code) == Some(&value) {
            self.desired.remove(&code);
        }
        // Defence in depth: only the read-back number an `Ok` carries
        // is stored; the number we sent can NEVER become "the panel's
        // reading".
        if let Some(got) = readback {
            self.values
                .entry(code)
                .and_modify(|r| r.current = Some(got));
        }
        if code == 0x15 {
            // A confirmed mode switch reloads everything: old locks are gone.
            self.locked.clear();
            // The re-read that follows must not repeat this as an
            // outside change. Nothing is parked in `last_mode_read`
            // (only reads feed that).
            self.mode_switch_ack = true;
            if let Some(name) = codes::picture_mode_name(value) {
                self.set_notice(format!("Picture mode switched to {name}."));
            }
        }
    }

    /// A write the engine did not confirm (`Err`); returns `(locked_now, no_answer)` for the tally.
    fn take_unconfirmed_answer(
        &mut self,
        code: u8,
        value: u16,
        readback: Option<u16>,
        reread: bool,
    ) -> (bool, bool) {
        // A mid-drag check failure must not wipe a newer pending
        // value; only the answer's own value clears.
        if self.desired.get(&code) == Some(&value) {
            self.desired.remove(&code);
        }
        if code == 0x15 {
            // The engine answers Ok ONLY when its check-read confirmed the
            // new value. A check that DISAGREES now carries the
            // panel's number, so this branch can honestly say
            // the monitor kept its mode; a check that FAILED
            // carries none; and "every value was read again" is
            // only said when the engine really re-read (the two
            // early returns did not). The number we sent is
            // never stored as a reading: `values[0x15]` waits
            // for the engine's full re-read.
            if readback.is_some() {
                self.set_notice("The monitor kept its current picture mode.");
            } else if reread {
                self.set_notice(
                    "The monitor didn\u{2019}t confirm the switch; every value was read again.",
                );
            } else {
                self.set_notice(
                    "The picture mode change never started: the monitor is not reachable.",
                );
            }
            (false, false)
        } else if let Some(got) = readback {
            (self.judge_by_lock_rule(code, got), false)
        } else {
            // Plain words, no raw engine text.
            if !self
                .pending_profile
                .as_ref()
                .is_some_and(|p| p.codes.contains(&code))
            {
                self.set_notice(format!(
                    "{}: the monitor didn\u{2019}t answer. Try again.",
                    spec_label(code)
                ));
            }
            (false, true)
        }
    }

    /// The lock rule for an answer carrying the panel's number `got`; true when the row locked.
    fn judge_by_lock_rule(&mut self, code: u8, got: u16) -> bool {
        // "before" is the GESTURE's own number - the monitor's
        // last reported value captured when this gesture began,
        // held until its last write was answered. Not `values`
        // at the answer: when one gesture produced two writes (a
        // paused drag, Apply pressed twice at clicking pace),
        // the second answer would be judged against the FIRST
        // answer and the row would lock on a number the monitor
        // had actually moved to.
        let before = self
            .gestures
            .get(&code)
            .and_then(|g| g.before)
            .or_else(|| self.reading(code)); // defensive: no gesture tracked
        self.values.entry(code).and_modify(|r| r.current = Some(got));
        let accepted = match before {
            Some(prev) => got != prev,
            None => true,
        };
        // While a profile Apply is running, an answer for a code
        // THAT PROFILE sent posts no row notice of its own. The
        // profile's finish notice is the single last word on
        // screen (a late "kept Sharpness" would overwrite
        // "Profile applied").
        let in_profile = self
            .pending_profile
            .as_ref()
            .is_some_and(|p| p.codes.contains(&code));
        if accepted {
            if !in_profile {
                let label = spec_label(code);
                let word = self.value_word(code, got);
                self.set_notice(format!("{label} is now {word}."));
            }
            false
        } else {
            self.locked.insert(code, got);
            // A locked row never keeps a number nobody sent. Drop the unsent drag
            // preview and the drag's gesture the instant the row
            // locks, so it reads the monitor's kept value (not the
            // 43 still under a held drag), "Try again" does not
            // revive the stale number, and Save profile stores the
            // real value.
            self.desired.remove(&code);
            self.gestures.remove(&code);
            // The bar reports the EVENT only; the rule sentence
            // lives once in the status line.
            if !in_profile {
                self.set_notice(format!(
                    "The monitor kept {} at {}.",
                    spec_label(code),
                    got
                ));
            }
            true
        }
    }

    /// A running profile Apply counts the answer to a code it sent, and finishes on its last one.
    fn count_answer_for_profile(&mut self, code: u8, locked_now: bool, no_answer: bool) {
        if let Some(p) = self.pending_profile.as_mut() {
            // Only answers for codes this Apply really sent count.
            if p.codes.remove(&code) {
                // The profile's verdict IS the lock rule's verdict.
                // Kept = the row locked, or the monitor never answered.
                // A value that moved to a nearby number is applied, not
                // kept - even though the engine's text says "monitor
                // kept 81, not 80".
                if locked_now || no_answer {
                    p.refused.push(spec_label(code).to_string());
                }
                if p.codes.is_empty() {
                    let done = self.pending_profile.take().expect("just checked");
                    self.post_profile_finish_notice(done);
                }
            }
        }
    }

    /// The finished profile's last word on screen: applied, or what the picture mode kept.
    fn post_profile_finish_notice(&mut self, done: PendingProfile) {
        // A dropdown value the window would never offer is
        // skipped, not sent. Name it here.
        let skipped = if done.skipped.is_empty() {
            String::new()
        } else {
            format!(
                " Not offered by this window, so left alone: {}.",
                join_and(&done.skipped)
            )
        };
        if done.refused.is_empty() {
            self.set_notice(format!(
                "Profile \u{2018}{}\u{2019} applied.{skipped}",
                done.name
            ));
        } else {
            // A profile the monitor refused is reported as refused - the notice never opens
            // with "applied" while codes were kept.
            self.set_notice(format!(
                "Profile \u{2018}{}\u{2019}: {} kept by {}.{skipped}",
                done.name,
                join_and(&done.refused),
                self.mode_word()
            ));
        }
    }

    /// The value to show for a code: what was just asked for, else the monitor's answer.
    pub(crate) fn shown(&self, code: u8) -> Option<u16> {
        if let Some(v) = self.desired.get(&code) {
            return Some(*v);
        }
        self.values.get(&code).and_then(|r| r.current)
    }

    /// The monitor's own last reported number for a code - the map only real reads
    /// and answered writes ever update. A gesture's "before" comes from here and
    /// from nowhere else.
    pub(crate) fn reading(&self, code: u8) -> Option<u16> {
        self.values.get(&code).and_then(|r| r.current)
    }

    /// ONE predicate for "the current picture mode is known". It gates the sidebar's
    /// mode list, feeds the dimmed rows' hover reason and the bottom bar's waiting
    /// line - two different tests (`chosen_mode().is_none()` for the notes,
    /// `current.is_some()` for the gate) would disagree while a pick was pending and
    /// a re-read had come back without 0x15 (list disabled, no reason shown).
    pub(crate) fn mode_known(&self) -> bool {
        self.values.get(&0x15).and_then(|r| r.current).is_some()
    }

    /// The top of a slider's range. The panel publishes only the top: LG's OnScreen
    /// Control for Windows reads the current value and the maximum
    /// from the reply and has no minimum anywhere, nor any clamp code, so the
    /// low end is 0 here too. 100 is the fallback while no answer exists.
    pub(crate) fn max_of(&self, code: u8) -> u16 {
        self.values.get(&code).and_then(|r| r.max).unwrap_or(100).max(1)
    }

    /// Options for a dropdown: the names the monitor publishes itself, then the values
    /// proven in the code table. Picture mode never uses this (it has its own list).
    pub(crate) fn options(&self, spec: &Spec) -> Vec<(u16, String)> {
        let mut out: Vec<(u16, String)> = Vec::new();
        for v in spec.values {
            out.push((v.value, v.name.to_string()));
        }
        if let Some(cap) = self.caps.get(&spec.code) {
            for (value, name) in &cap.values {
                if !out.iter().any(|(existing, _)| *existing == *value) && !name.is_empty() {
                    out.push((*value, name.clone()));
                }
            }
        }
        out
    }

    pub(crate) fn option_name(&self, code: u8, value: u16) -> Option<String> {
        let spec = codes::spec(code)?;
        self.options(spec)
            .into_iter()
            .find(|(v, _)| *v == value)
            .map(|(_, n)| n)
    }

    /// A value in the user's words: the option's name when this app knows one,
    /// the plain number otherwise (notices name things).
    pub(crate) fn value_word(&self, code: u8, value: u16) -> String {
        self.option_name(code, value).unwrap_or_else(|| value.to_string())
    }

    pub(crate) fn error_of(&self, code: u8) -> Option<String> {
        self.values.get(&code).and_then(|r| r.error.clone())
    }

    /// The current picture mode in words, for lock sentences and notices. Read
    /// straight from the monitor's own reading, so after a refused switch this cannot
    /// name a mode the panel never reported.
    pub(crate) fn mode_word(&self) -> String {
        match self.reading(0x15).and_then(codes::picture_mode_name) {
            Some(name) => name.to_string(),
            // Lower case mid-sentence ("Not available in the current
            // picture mode.", "locked by the current picture mode"). Where it starts a
            // sentence the caller capitalises the first letter (`mode_word_cap`).
            None => "the current picture mode".to_string(),
        }
    }

    /// `mode_word` for the start of a sentence: first letter capitalised.
    pub(crate) fn mode_word_cap(&self) -> String {
        let mut w = self.mode_word();
        if let Some(c) = w.get_mut(0..1) {
            c.make_ascii_uppercase();
        }
        w
    }

    /// An ordinary write, guarded by the code table. A row with no value cannot
    /// write. Returns whether a job really went out, so a profile Apply counts only
    /// writes it actually sent.
    ///
    /// The write registers its code's gesture. A gesture's
    /// "before" - the number the lock rule judges answers against - is the
    /// monitor's own last reported number AT GESTURE START, held until the gesture's
    /// answers arrive. A click and each keyboard step are gestures of their own and
    /// go out at once; a drag goes through `drag_begin`/`drag_preview`/`drag_end`
    /// (the write leaves when the finger lifts, as in LG's own app), so no answer is
    /// ever judged against an earlier answer of its own gesture (which showed as a
    /// false Volume lock). `New`
    /// deliberately REPLACES any leftover entry: the engine merges neighbouring
    /// same-code writes, so two quick key presses may answer fewer times than they
    /// were counted - a stale "before" must never outlive the gesture that captured
    /// it. (A second Apply of a profile that is still running sends nothing at all:
    /// `apply_profile`.)
    pub fn write(&mut self, code: u8, value: u16) -> bool {
        self.write_gestured(code, value, GestureStart::New)
    }

    fn write_gestured(&mut self, code: u8, value: u16, start: GestureStart) -> bool {
        match codes::check_write(code) {
            Ok(()) => {
                if self.values.get(&code).and_then(|r| r.current).is_none() {
                    return false;
                }
                let reading = self.reading(code);
                match start {
                    GestureStart::New => {
                        self.gestures.insert(
                            code,
                            Gesture { before: reading, preview: None, dirty: false, outstanding: 1 },
                        );
                    }
                    GestureStart::DragRelease => {
                        // `drag_end`, the only caller, has already returned when no
                        // gesture exists, and nothing between that check and this line
                        // removes one - so the gesture is always there.
                        if let Some(g) = self.gestures.get_mut(&code) {
                            g.outstanding += 1;
                        }
                    }
                }
                self.desired.insert(code, value);
                self.engine.send(Job::Set { code, value });
                true
            }
            Err(why) => {
                self.set_notice(format!("{} can\u{2019}t be changed here: {why}", spec_label(code)));
                false
            }
        }
    }

    /// The user pressed on a slider: the gesture starts HERE (its "before" is the
    /// monitor's number from this moment), and NOTHING goes to the monitor while
    /// the drag lasts (LG's own app likewise sends nothing when a drag starts).
    pub(crate) fn drag_begin(&mut self, code: u8) {
        let reading = self.reading(code);
        self.gestures.insert(
            code,
            Gesture { before: reading, preview: None, dirty: true, outstanding: 0 },
        );
    }

    /// The number on screen follows the finger; the monitor gets nothing.
    pub(crate) fn drag_preview(&mut self, code: u8, value: u16) {
        if let Some(g) = self.gestures.get_mut(&code) {
            g.dirty = true;
            g.preview = Some(value);
        }
        self.desired.insert(code, value);
    }

    /// The finger lifted: the gesture's ONE write goes out with the settled value,
    /// judged against the "before" captured at `drag_begin`. A drag that never
    /// actually changed the value (a click back onto the number that is already
    /// there) sends nothing - and sending nothing must not be mistaken for a
    /// refusal (it would lock a row nobody moved).
    pub(crate) fn drag_end(&mut self, code: u8) {
        let (dirty, preview) = match self.gestures.get(&code) {
            Some(g) => (g.dirty, g.preview),
            None => {
                // No tracked gesture behind this end: a number nobody sent must not
                // stay on screen.
                self.desired.remove(&code);
                return;
            }
        };
        let mut sent = false;
        if dirty {
            if let Some(v) = preview {
                sent = self.write_gestured(code, v, GestureStart::DragRelease);
            }
        }
        // If the row has lost its reading by the release, the write is skipped. A
        // drag's preview is a number nobody sent: clear it unless a real write went
        // out, so the stale value never shows once the drag is over.
        if !sent {
            self.desired.remove(&code);
        }
        if let Some(g) = self.gestures.get_mut(&code) {
            g.dirty = false;
            g.preview = None;
            if g.outstanding == 0 {
                self.gestures.remove(&code);
            }
        }
    }

    /// The value the mode list currently shows as chosen: the pending pick first,
    /// else the monitor's reading (the comparison happens against what the list
    /// shows, not only against the last reading).
    pub(crate) fn chosen_mode(&self) -> Option<u16> {
        self.desired.get(&0x15).copied().or_else(|| {
            self.values.get(&0x15).and_then(|r| r.current)
        })
    }

    /// The left-column mode list's write - the only path allowed to touch 0x15.
    /// A control whose value is unknown cannot write: with no reading of 0x15 the
    /// whole list is disabled and this refuses, so the one write that carries
    /// --permit-unknown-feature never goes out blind. A pick is compared against the
    /// CHOSEN mode (pending or read), so clicking back to the mode the monitor still
    /// reads - while another pick is pending - is never ignored: the user's last click
    /// is the mode the monitor ends in (the engine keeps only the newest pick, in its
    /// SetPictureMode branch).
    pub fn pick_picture_mode(&mut self, value: u16) {
        if !codes::picture_mode_value_ok(value) {
            return;
        }
        if !self.mode_known() {
            return;
        }
        if self.chosen_mode() == Some(value) {
            return;
        }
        self.desired.insert(0x15, value);
        self.engine.send(Job::SetPictureMode(value));
    }

    /// The panel answered this code at least once, even when the capability string
    /// does not list it. In LG's OnScreen Control for Windows the capability list is
    /// consulted only in its SDK layer, and its manager deliberately calls the variants
    /// that skip opcode verification, which is how Sharpness (0x87) works on this panel
    /// although it is missing from the capability string.
    fn answers(&self, code: u8) -> bool {
        self.values
            .get(&code)
            .is_some_and(|r| r.current.is_some() || r.max.is_some())
    }

    pub(crate) fn visible(&self, code: u8) -> bool {
        self.caps.contains_key(&code) || self.answers(code)
    }

    pub(crate) fn specs(&self, panel: Panel) -> Vec<&'static Spec> {
        codes::SPECS
            .iter()
            .filter(|s| s.panel == panel && self.visible(s.code))
            .collect()
    }

    /// Send a re-read now; if the app never found the monitor, re-detect instead, so a
    /// failed start is recoverable without restarting the app. Say so while it runs,
    /// so the "Can't reach" card never sits up while a detect is actually in flight.
    pub fn refresh_now(&mut self) {
        self.notice = None;
        if self.monitor.is_none() {
            self.detecting = true;
        }
        self.engine.send(Job::Refresh);
    }

    pub fn detect_now(&mut self) {
        self.notice = None;
        self.detecting = true;
        self.engine.send(Job::Detect);
    }

    /// The "Try again" button in the lock line: clears the locks; a lock that is
    /// real comes straight back on the next write. Not tied to focus or refresh, so
    /// the user is never snapped back by something they
    /// did not ask for.
    pub fn clear_locks(&mut self) {
        if !self.locked.is_empty() {
            // Name the setting(s), not "rows" - the user's word for the thing is the
            // setting's own name.
            let names: Vec<String> = self.locked.keys().map(|c| spec_label(*c).to_string()).collect();
            let lead = if names.len() == 1 { "Lock" } else { "Locks" };
            let text = format!(
                "{lead} cleared. Change {} again to see what the monitor accepts.",
                join_and(&names)
            );
            self.locked.clear();
            self.set_notice(text);
        }
    }

    /// The ONE rule for a profile's value, used by Apply and by
    /// Save alike, so Save never stores what Apply would refuse. A dropdown (Choice)
    /// setting may only hold a value THAT DROPDOWN WOULD OFFER: a hand-edited
    /// profiles.json holding, say, 0x14 = 1 or 0x14 = 100 (the window offers only 05,
    /// 08, 0B) is skipped by name at Apply, not clamped and sent, and a monitor reading
    /// the dropdown does not offer is left out at Save. The engine's `check_write`
    /// gates the CODE; this gates the VALUE.
    pub(crate) fn profile_value_offered(&self, spec: &Spec, value: u16) -> bool {
        spec.kind != codes::Kind::Choice || self.options(spec).iter().any(|(v, _)| *v == value)
    }

    /// Apply one saved profile. A code this app may not write is skipped by the same
    /// `check_write` the engine uses: picture mode, which is never saved, and the input
    /// source (0x60), which this app no longer writes but an older or hand-edited file
    /// may still hold. Neither is ever sent; the rest of the profile still applies.
    ///
    /// One Apply at a time: while ANY profile is still being applied, pressing Apply on
    /// any profile - the same or another - sends nothing and says, calmly, that the
    /// first one is still being applied. The first profile's own finish line is posted
    /// when it ends, so it is the last line shown. (Comparing the profile's NAME only
    /// would let a second, different profile replace the first: its writes would be
    /// answered against the wrong profile, and the first profile's verdict would never
    /// appear. Sending every press and keeping the first press's "before" per code does
    /// not work either: the engine joins neighbouring same-code writes, so two presses
    /// often come back as one answer.) Once the profile has finished, Apply works again
    /// as a fresh gesture.
    pub fn apply_profile(&mut self, index: usize) {
        let Some(profile) = self.profiles.profiles.get(index).cloned() else {
            return;
        };
        if let Some(running) = self.pending_profile.as_ref() {
            let note = format!(
                "Profile \u{2018}{}\u{2019} is still being applied. Try again when it has finished.",
                running.name
            );
            self.set_notice(note);
            return;
        }
        let mut sent_codes: BTreeSet<u8> = BTreeSet::new();
        let mut skipped: Vec<String> = Vec::new();
        let mut applicable = 0usize; // codes this app may write at all
        for (code, value) in &profile.values {
            let Ok(code) = u8::try_from(*code) else { continue }; // doesn't fit a byte: skip
            if code == 0x15 || codes::check_write(code).is_err() {
                continue;
            }
            let value = *value;
            if let Some(spec) = codes::spec(code) {
                if !self.profile_value_offered(spec, value) {
                    skipped.push(spec.label.to_string());
                    continue;
                }
            }
            applicable += 1;
            let value = value.min(self.max_of(code));
            if self.write_gestured(code, value, GestureStart::New) {
                sent_codes.insert(code);
            }
        }
        if sent_codes.is_empty() {
            self.notice_profile_sent_nothing(applicable, &skipped);
            return;
        }
        self.pending_profile = Some(PendingProfile {
            name: profile.name.clone(),
            codes: sent_codes,
            refused: Vec::new(),
            skipped,
        });
    }

    /// The notice for a profile Apply that sent nothing, and why.
    fn notice_profile_sent_nothing(&mut self, applicable: usize, skipped: &[String]) {
        let skipped_note = if skipped.is_empty() {
            String::new()
        } else {
            format!(" Not offered by this window, so left alone: {}.", join_and(skipped))
        };
        // A file that holds only the input source (0x60) gets the same sentence as
        // any other file with nothing this app may change.
        self.set_notice(if applicable == 0 {
            "There is nothing in that profile this app may change.".to_string()
        } else {
            // The rows had no reading (start-up, or a failed read): the writes
            // were skipped, not hung. Say so plainly.
            "Nothing could be applied yet: the monitor\u{2019}s current values have not \
             been read. Press \u{27F3} to read them, then try again."
                .to_string()
        } + &skipped_note);
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frame += 1;
        self.drain_events();
        self.keep_requested_screenshot(ctx);
        self.answer_focus_and_tray(ctx);

        // The window's close button means "out of sight, into the tray": the loop
        // ends and main() parks the app with only the tray alive, re-opening the
        // window on the next tray click. (winit cannot hide a window on Wayland -
        // set_visible is empty there, platform_impl/linux/wayland/window/mod.rs:252
        // - but closing and re-running the loop is eframe's supported path,
        // native/run.rs:50-51.) No CancelClose: on Wayland it would mean "nothing
        // at all".

        confirm_dialogs(self, ctx);
        let mut hud = Vec::new();
        nav_panel(self, ctx, &mut hud);
        // Focus follows creation order in egui
        // 0.31.1 (no sort-priority API - checked: no `sort_priority` anywhere in
        // the installed crate). So the bottom bar's only focusable widget (⟳) is
        // created AFTER the page, not before it: here an invisible panel merely
        // reserves its 40 px; `bottom_bar` paints it as an `egui::Area` after
        // the CentralPanel, at exactly the same rect.
        egui::TopBottomPanel::bottom("bottom_space")
            .exact_height(40.0)
            .frame(egui::Frame::new().fill(palette::BASE))
            .show(ctx, |_ui| {});
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette::BASE)
                    .inner_margin(egui::Margin { left: 24, right: 24, top: 24, bottom: 8 }),
            )
            .show(ctx, |ui| {
                self.page_body(ui, &mut hud);
            });
        bottom_bar(self, ctx);
        self.hud = hud;

        if let Some(cap) = self.shot_after {
            self.drive_check_picture(ctx, cap);
        } else {
            // Idle repaints keep "Updated 4 s ago" honest and results visible.
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if self.poke.is_some() {
            self.poke_events(raw_input);
        }
    }
}

/// The parts of `update` that are not drawing.
impl App {
    /// Check pictures only: keeps the screenshot the window asked for once it arrives.
    fn keep_requested_screenshot(&mut self, ctx: &egui::Context) {
        // `--screenshot`: the picture the window asked for arrives as an input event.
        if self.shot.is_none() {
            ctx.input(|i| {
                for event in &i.events {
                    if let egui::Event::Screenshot { image, .. } = event {
                        self.shot = Some(image.as_ref().clone());
                    }
                }
            });
        }
    }

    /// The focus and the tray: at most one re-read per frame and per raise, attention, the Close.
    fn answer_focus_and_tray(&mut self, ctx: &egui::Context) {
        // KDE's own brightness slider writes the same code, and the monitor's menu can
        // change anything at any time: re-read whenever the window regains focus. The read
        // itself starts below, after the tray queue is drained: a window brought forward by
        // a tray click or a second start regains its focus in the same frame that drains the
        // Open when it was minimised, and in a later frame when it was behind another window
        // (measured on a live desktop); starting a read for each would run two full reads.
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(false));
        let regained = focused && !self.was_focused;
        self.was_focused = focused;

        self.drain_tray_messages();
        // Several Opens drained in one batch are one gesture, not one re-read each. Refresh at most
        // once - also when the focus came back in this frame (below) - and pulse the taskbar at
        // most once.
        let (activated, opened) = self.drain_tray_commands();
        // One re-read per frame: an Open, the focus coming back, or both in one frame start ONE
        // read; the engine runs every `Job::Refresh` it is sent and merges none (engine.rs, the
        // `Job::Refresh` arm of `feed`). A frame that is quitting starts none, since nobody will
        // see the answer: the frame that drains the Quit, and the frame after it, in which eframe
        // reads the Close and still calls `update` (eframe-0.31.1
        // src/native/epi_integration.rs:270-283, `close` set at :285-295). The `oneread` step pins
        // both. The attention request stays tied to an Open that came without a token.
        //
        // One re-read per RAISE: when the Open and the focus it brings land in two
        // frames, the focus is not a second reason to read (`raise_awaits_focus`). Only the
        // FIRST focus regain after such an Open is spared, and only until a read answers; every
        // Open, every later focus regain (Alt+Tab, a click on the window) and a focus that comes
        // after the answer still read. The app cannot tell the compositor's focus from one the
        // user gives some other way inside that half second.
        let raise_focus = regained && self.raise_awaits_focus;
        if regained {
            self.raise_awaits_focus = false;
        }
        if (opened || (regained && !raise_focus)) && !self.quitting {
            self.refresh_now();
            if activated && !focused {
                self.raise_awaits_focus = true;
            }
        }
        if opened && !activated {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
        }
        if self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// The tray thread's messages since the last frame (the Settings page's tray note).
    fn drain_tray_messages(&mut self) {
        // Tray messages: the start verdict and plain-words notes for Settings.
        if let Some(rx) = self.tray_rx.as_ref() {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    // The start verdict was consumed by main() before this window
                    // existed; an App never sees it, so there is no `tray_up`
                    // field. Start messages here are stale and ignored.
                    TrayMsg::Start(_) => {}
                    TrayMsg::Note(note) => self.tray_note = note,
                }
            }
        }
    }

    /// The tray's queued clicks and menu picks; returns `(activated, opened)` for the whole batch.
    fn drain_tray_commands(&mut self) -> (bool, bool) {
        // Tray menu / icon clicks while this window is open.
        let cmds: Vec<crate::tray::TrayCmd> = {
            let mut queue = self.tray_queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.drain(..).collect()
        };
        let activated = cmds.contains(&crate::tray::TrayCmd::OpenActivated);
        let opened = activated || cmds.contains(&crate::tray::TrayCmd::Open);
        for cmd in cmds {
            match cmd {
                // Left click while the window is open: re-read. A click that came
                // with the tray host's activation token (`OpenActivated`) has already been
                // handed to the compositor from the tray thread (activate.rs), which raises
                // and un-minimises the window itself (so does a second start that
                // sent its launcher's token, tray.rs `AppIface`). An Open WITHOUT a
                // token - a second start that had none (a terminal), a tray host that sends
                // none, a token refused by its bounds, a session that cannot use one (X11) -
                // still asks the window manager for
                // attention: winit 0.30.13 cannot raise an
                // existing Wayland window itself (wayland/window/mod.rs:629 is empty), and
                // `RequestUserAttention` (mod.rs:520) makes the taskbar entry pulse.
                crate::tray::TrayCmd::Open | crate::tray::TrayCmd::OpenActivated => {}
                crate::tray::TrayCmd::ScreenOff => {} // the tray sends this to the engine directly
                // No watchdog stand-down here: the Close sent
                // after this drain (`answer_focus_and_tray`) is applied only by the NEXT
                // painted frame, which a window minimised
                // in between never paints. main's watchdog ends the process 500 ms after the
                // tray's Quit unless the session has ended and the process with it by then.
                crate::tray::TrayCmd::Quit => self.quitting = true,
            }
        }
        (activated, opened)
    }

    /// Check pictures only: waits for the picture's state, asks for the picture, ends the run.
    fn drive_check_picture(&mut self, ctx: &egui::Context, cap: usize) {
        // A check picture shows the state it is named after, every time, at any
        // refresh rate. A frame count would not: at 240 Hz the lock lands one
        // frame before the shot. So the picture
        // waits for the app's OWN state; the cap only bounds the run, and if the
        // state never comes, the run ends with no picture and main reports it.
        //
        // `--lockdemo` first drives the stand-in into the locked state exactly
        // like the real panel in Calibration 2 does (it keeps 70): write a
        // Contrast value, and retry every 20 frames until the first read has
        // landed and the row has actually locked.
        if self.lock_demo
            && !self.shot_sent
            && self.frame >= 30
            && self.frame.is_multiple_of(20)
            && self.locked.is_empty()
        {
            self.write(0x12, 65);
        }
        // The state each picture is named after:
        let ready = self.check_picture_state_shown();
        if !self.shot_sent {
            if ready {
                // A few frames after the state appears, so the lock/line has
                // painted and the row's colour has settled (not merely computed).
                if self.shot_ready_frames >= 6 {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
                    self.shot_sent = true;
                } else {
                    self.shot_ready_frames += 1;
                }
            } else if self.frame >= cap + 2000 {
                // The state never came: fail loudly, take no picture.
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if self.shot.is_some() {
            // The picture came back; end the run.
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
    }

    /// Whether the state a check picture is named after is on screen (and any `--poke` is done).
    fn check_picture_state_shown(&self) -> bool {
        let state = if self.lock_demo {
            !self.locked.is_empty()
        } else {
            // A plain page picture: the monitor is found and at least one real
            // read has landed, so the numbers on screen are the monitor's.
            self.monitor.is_some() && self.last_update.is_some()
        };
        state && self.poke.as_ref().is_none_or(Poke::finished)
    }
}

/// Check-picture input (`--screenshot <file> --poke <script>` only).
///
/// Input is injected through `eframe::App::raw_input_hook` (eframe-0.31.1/src/epi.rs:246),
/// eframe's own channel for injecting input events ("a virtual keyboard"); this only
/// decides WHICH events to hand it, one script per picture:
/// * `tab:N`  - press Tab N times (a keyboard-focus picture of the Nth Tab stop);
/// * `tabopen:N` - the same, then Enter (an open dropdown when the Nth stop is one);
/// * `scroll:N` - N wheel steps down over the page (Diagnostics: the rows move, the header stays);
/// * `drag:Label` - press on that slider's handle, drag it left by 40 % of its rail,
///   release, leave the pointer where it is for a second (the state after a REAL pointer
///   release: whether anything opens over the next row);
/// * `hold:Label` - the same drag, still held when the picture is taken.
///
/// The events are what winit would deliver for the same input. Nothing here runs unless the
/// flag was given, and the flag is only read in screenshot mode (main.rs).
#[derive(Debug)]
pub struct Poke {
    script: PokeScript,
    /// Frames the script has been running (the first events wait for a read).
    step: u32,
    tabs_sent: u32,
    pointer: Option<egui::Pos2>,
    released_at: Option<Instant>,
    done: bool,
}

#[derive(Debug)]
enum PokeScript {
    Tabs(u32, bool),
    Scroll(u32),
    Drag { label: String, hold: bool },
}

/// A `drag:`/`hold:` label must name a slider the window can move: the same test the page
/// uses to draw an interactive slider (a writable code, and `codes::check_write` agrees). A
/// label that names none would wait for the 2,000-frame cap and fail with "no picture came
/// back" about 35 s later.
fn slider_label(label: &str) -> Option<String> {
    codes::SPECS
        .iter()
        .any(|s| {
            s.label == label
                && s.kind == codes::Kind::Slider
                && s.access == codes::Access::Write
                && codes::check_write(s.code).is_ok()
        })
        .then(|| label.to_string())
}

impl Poke {
    /// `None` for an unknown word, a number that does not parse, or a drag/hold label that
    /// names no movable slider - `main` checks this BEFORE it creates anything.
    pub fn parse(text: &str) -> Option<Poke> {
        let (kind, arg) = text.split_once(':')?;
        let script = match kind {
            "tab" => PokeScript::Tabs(arg.parse().ok()?, false),
            "tabopen" => PokeScript::Tabs(arg.parse().ok()?, true),
            "scroll" => PokeScript::Scroll(arg.parse().ok()?),
            "drag" => PokeScript::Drag { label: slider_label(arg)?, hold: false },
            "hold" => PokeScript::Drag { label: slider_label(arg)?, hold: true },
            _ => return None,
        };
        Some(Poke { script, step: 0, tabs_sent: 0, pointer: None, released_at: None, done: false })
    }

    pub(crate) fn finished(&self) -> bool {
        self.done
    }

    /// One frame of a `tab:N`/`tabopen:N` script: Tab presses, then (tabopen) Enter, then settle.
    fn push_tab_keys(&mut self, raw: &mut egui::RawInput, n: u32, open: bool) {
        let key = |k: egui::Key, pressed: bool| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        // one press and one release on alternate frames, then a few frames to settle
        if self.tabs_sent < n {
            let pressing = self.step % 2 == 1;
            raw.events.push(key(egui::Key::Tab, pressing));
            if !pressing {
                self.tabs_sent += 1;
            }
        } else if open && self.step == 2 * n + 4 {
            raw.events.push(key(egui::Key::Enter, true));
        } else if open && self.step == 2 * n + 5 {
            raw.events.push(key(egui::Key::Enter, false));
        } else if self.step > 2 * n + 14 {
            self.done = true;
        }
    }

    /// One frame of a `scroll:N` script: the pointer over the page, N wheel steps down, settle.
    fn push_wheel_steps(&mut self, raw: &mut egui::RawInput, n: u32) {
        if self.step == 1 {
            raw.events.push(egui::Event::PointerMoved(egui::pos2(900.0, 500.0)));
        } else if self.step <= 1 + n {
            raw.events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -150.0),
                modifiers: egui::Modifiers::NONE,
            });
        } else if self.step > n + 12 {
            self.done = true;
        }
    }

    /// One frame of a `drag:`/`hold:` script along `from`..`to` at height `y`.
    fn push_drag_steps(&mut self, raw: &mut egui::RawInput, from: f32, to: f32, y: f32, hold: bool) {
        let button = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            button: egui::PointerButton::Primary,
            pos,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        match self.step {
            1 => {
                raw.events.push(egui::Event::PointerMoved(egui::pos2(from, y)));
            }
            2 => raw.events.push(button(egui::pos2(from, y), true)),
            3..=10 => {
                let t = (self.step - 2) as f32 / 8.0;
                let pos = egui::pos2(from + (to - from) * t, y);
                self.pointer = Some(pos);
                raw.events.push(egui::Event::PointerMoved(pos));
            }
            11 if hold => {}
            12.. if hold => {
                if self.step > 30 {
                    self.done = true;
                }
            }
            11 => {
                let pos = self.pointer.unwrap_or(egui::pos2(to, y));
                raw.events.push(button(pos, false));
                self.released_at = Some(Instant::now());
            }
            _ => {
                // Pointer at rest over the control, for a full second (egui opens a
                // tooltip after 0.5 s of stillness, style.rs:1276): the picture then
                // shows whatever the release left open.
                if self.released_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(1200)) {
                    self.done = true;
                }
            }
        }
    }
}

/// Where a drag script moves its slider's handle, `(from, to, y)`; `None` until drawn and read.
fn drag_line(hud: &[String], label: &str, values: &BTreeMap<u8, Reading>) -> Option<(f32, f32, f32)> {
    let rect = hud.iter().find_map(|h| {
        let rest = h.strip_prefix("slider-rect ")?.strip_prefix(label)?.trim_start();
        let n: Vec<f32> = rest.split(',').filter_map(|t| t.parse().ok()).collect();
        (n.len() == 4).then(|| egui::Rect::from_min_max(egui::pos2(n[0], n[1]), egui::pos2(n[2], n[3])))
    })?;
    let spec = codes::SPECS.iter().find(|s| s.label == label);
    let (Some(spec), true) = (spec, rect.width() > 40.0) else { return None };
    let (shown, max) = match (values.get(&spec.code).and_then(|r| r.current), values.get(&spec.code).and_then(|r| r.max)) {
        (Some(v), Some(m)) if m > 0 => (v as f32, m as f32),
        _ => return None,
    };
    // egui keeps the handle's centre one handle radius (9 px here) inside the rail
    let r = 9.0;
    let x_of = |frac: f32| rect.min.x + r + frac.clamp(0.0, 1.0) * (rect.width() - 2.0 * r);
    let y = rect.center().y;
    let from = x_of(shown / max);
    let to = x_of(shown / max - 0.4);
    Some((from, to, y))
}

impl App {
    /// One step of the `--poke` script (see `Poke`). Called from `raw_input_hook` every frame.
    fn poke_events(&mut self, raw: &mut egui::RawInput) {
        // The scripted run waits for a first reading: the layout it aims at (the hud's
        // slider rects) and the numbers on it are the monitor's.
        let ready = self.monitor.is_some() && self.last_update.is_some() && self.frame >= 30;
        let hud = self.hud.clone();
        let Some(poke) = self.poke.as_mut() else { return };
        if poke.done || !ready {
            return;
        }
        raw.focused = true;
        poke.step += 1;
        match &poke.script {
            PokeScript::Tabs(n, open) => poke.push_tab_keys(raw, *n, *open),
            PokeScript::Scroll(n) => poke.push_wheel_steps(raw, *n),
            PokeScript::Drag { label, hold } => {
                let Some((from, to, y)) = drag_line(&hud, label, &self.values) else { poke.step = 0; return };
                poke.push_drag_steps(raw, from, to, y, *hold);
            }
        }
    }
}

impl App {
    /// Shared by the pages module: tabs, the ONE fixed status line (intro normally,
    /// lock sentence when something is locked), and the fixed-width content block
    /// at a FIXED gutter from the sidebar (extra width collects on the right;
    /// centring the content would put the controls 1026 px from the mode list at 3440).
    pub(crate) fn page_body(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>) {
        // The tab row, the intro/lock line and (on Diagnostics) the column headings are drawn
        // BEFORE the scroll area, so only the rows scroll. They are placed in the same content
        // block (a fixed gutter from the sidebar) the page below uses, so the left edge is 392
        // whether or not the scroll bar is there.
        let top = ui.cursor().min;
        let head_rect = egui::Rect::from_min_size(
            egui::pos2(top.x + CONTENT_GUTTER, top.y),
            egui::vec2(CONTENT_W, 400.0),
        );
        let mut rows_top = top.y;
        ui.allocate_new_ui(
            egui::UiBuilder::new()
                .max_rect(head_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                tab_row(self, ui, hud);
                ui.add_space(16.0);
                self.status_slot(ui, hud);
                ui.add_space(16.0);
                if self.page == Page::Advanced {
                    self.advanced_header(ui, hud);
                }
                rows_top = ui.cursor().min.y;
            },
        );
        // The scrolling part: a child ui over the rest of the panel (nothing follows it, so
        // the parent's cursor is not advanced).
        let body_rect = egui::Rect::from_min_max(egui::pos2(top.x, rows_top), ui.max_rect().max);
        let mut body = ui.new_child(egui::UiBuilder::new().max_rect(body_rect));
        let ui = &mut body;
        // SOLID scroll bars (style.rs:533-552: "Solid scroll bars are always opaque") appear
        // whenever the content overflows, so it is visible that Diagnostics scrolls BEFORE you
        // scroll - a hint sentence at the end of the page would be both invisible and false. egui
        // 0.31.1 takes the bar style from the UI's spacing (there is no per-ScrollArea `style`
        // setter in this version - checked: only `scroll_bar_visibility`,
        // containers/scroll_area.rs:291), so this sets it on the page's own style. The other tabs
        // never overflow at the sizes that matter, so nothing else changes.
        // The thumb is drawn from the scroll area's PARENT ui's `widgets.<state>.bg_fill`
        // (containers/scroll_area.rs:1234-1237, with `foreground_color` off): at rest the control
        // border's grey (3.07:1 on the page, a scrollbar and not content), brighter on hover and
        // drag through the styles' own fills. Turning `foreground_color` on to lift the 1.93:1 rail
        // grey would make the thumb the brightest thing on the page (15.3:1). The content ui
        // below gets the rail colour back, so the sliders in it are unchanged.
        ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
        ui.visuals_mut().widgets.inactive.bg_fill = palette::BORDER;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.visuals_mut().widgets.inactive.bg_fill = palette::RAIL;
                // The content's LEFT edge is a fixed gutter from the sidebar at every
                // width from the minimum up. A conditional gutter (`x_off = GUTTER` only
                // if the space still fit it) would let the Diagnostics tab's solid
                // scrollbar (10 px) tip that condition at window widths 1504-1513,
                // sliding the whole page 56 px left under the pointer. `WIN_MIN`'s width
                // leaves room for the scrollbar, and the gutter is unconditional, so the
                // left edge never moves.
                let w = CONTENT_W;
                let x_off = CONTENT_GUTTER;
                let top = ui.cursor().min;
                let rect =
                    egui::Rect::from_min_size(egui::pos2(top.x + x_off, top.y), egui::vec2(w, 1400.0));
                ui.allocate_new_ui(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        if self.monitor.is_none() && !self.detecting {
                            card(
                                ui,
                                "Can\u{2019}t reach the LG monitor. Check that it is switched on, then try again.",
                            );
                            ui.add_space(8.0);
                            if ui
                                .add_sized([120.0, 32.0], egui::Button::new("Try again"))
                                .clicked()
                            {
                                self.detect_now();
                            }
                            ui.add_space(16.0);
                        }

                        // The `lockshift` self-test step reads this: with the lock
                        // sentence living IN the intro line's slot, this y must
                        // not change when a lock appears, and must be the same on
                        // every tab.
                        self.page_top_y = ui.cursor().min.y;

                        match self.page {
                            Page::Monitor => self.page_monitor(ui, hud),
                            Page::Screen => self.page_screen(ui, hud),
                            Page::Profiles => self.page_profiles(ui, hud),
                            Page::Settings => self.page_settings(ui, hud),
                            Page::Advanced => self.page_advanced(ui, hud),
                        }
                    },
                );
            });
    }

    /// One fixed 24 px line under the tabs, on every tab. It shows the
    /// page intro normally; while something on this tab is locked it shows the
    /// lock sentence in the SAME slot, with "Try again" as a boxed button (Save's fill,
    /// border and corner, 24 px tall) 8 px after the sentence. Because the slot always ends with
    /// `advance_cursor_after_rect`, a lock appearing or clearing moves nothing
    /// below it (`allocate_new_ui` sets the parent cursor to the child's bottom,
    /// egui-0.31.1/src/ui.rs:1434-1436 + layout.rs:758-760, which made a 10 px jump;
    /// the slot reserves its height and pays it back).
    /// Grammar: one setting is "it", several are "them".
    fn status_slot(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>) {
        let top = ui.cursor().min;
        let rect = egui::Rect::from_min_size(top, egui::vec2(CONTENT_W, 24.0));
        let names = self.locked_names_for_page();
        let (text, show_check) = if names.is_empty() {
            (self.page.intro().to_string(), false)
        } else {
            let change_word = if names.len() == 1 { "it" } else { "them" };
            (
                format!(
                    "{} locks {}. Choose another picture mode to change {}.",
                    self.mode_word_cap(),
                    join_and(&names),
                    change_word
                ),
                true,
            )
        };
        let mut clicked = false;
        {
            // `new_child` places the child without moving the parent cursor
            // (egui-0.31.1/src/ui.rs:250) - the parent advance comes from the slot.
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            // The control that clears a lock is "Try again": it clears the lock so the
            // next change is tried again, it reads nothing. Its pill is sized from its
            // word, 8 px of padding on each side.
            let button_w = ui.fonts(|f| {
                f.layout_no_wrap(
                    TRY_AGAIN.to_string(),
                    egui::FontId::proportional(14.0),
                    palette::TEXT,
                )
                .rect
                .width()
            }) + 16.0;
            if show_check {
                // leave room so a long sentence truncates before its own button
                child.set_max_width(rect.width() - button_w - 16.0);
            }
            child.add(
                egui::Label::new(egui::RichText::new(text).size(14.0).color(palette::MUTED))
                    .truncate(),
            );
            if show_check {
                // "Try again" is a button AT REST -
                // the same egui::Button the app's other buttons are (Save, Cancel, refresh):
                // `widgets.inactive` gives it the CONTROL fill, the 1 px BORDER frame and
                // the corner radius (egui-0.31.1 widgets/button.rs, frame from
                // `visuals.widgets.inactive`). Fitted to the 24 px slot like the refresh
                // button (4 px vertical padding), 8 px of side padding, so the width stays
                // `button_w` and the egui item spacing still leaves 8 px after the sentence.
                child.spacing_mut().button_padding = egui::vec2(8.0, 4.0);
                let r = child.add_sized(
                    [button_w, 24.0],
                    egui::Button::new(egui::RichText::new(TRY_AGAIN).size(14.0).color(palette::TEXT)),
                );
                // The sentence before the button says to choose
                // another mode, so the button says what it really does, once, on hover.
                clicked = r
                    .on_hover_text(TRY_AGAIN_HELP)
                    .clicked();
            }
        }
        ui.advance_cursor_after_rect(rect);
        if clicked {
            self.clear_locks();
        }
        if !names.is_empty() {
            hud.push(format!("lockline {}", names.join(",")));
            hud.push(format!("lockbutton {TRY_AGAIN}"));
        }
    }

    /// Labels of the locked codes that are visible on the current tab.
    fn locked_names_for_page(&self) -> Vec<String> {
        if self.locked.is_empty() {
            return Vec::new();
        }
        let panels: &[Panel] = match self.page {
            Page::Monitor => &[Panel::Basic, Panel::Colour, Panel::Game],
            Page::Screen => &[Panel::Screen],
            Page::Advanced => &[Panel::Basic, Panel::Colour, Panel::Game, Panel::Screen],
            _ => &[],
        };
        let mut names: Vec<String> = Vec::new();
        for spec in codes::SPECS {
            if panels.contains(&spec.panel) && self.locked.contains_key(&spec.code) {
                names.push(spec.label.to_string());
            }
        }
        names
    }

    pub(crate) fn notice_text(&self) -> Option<&String> {
        self.notice.as_ref()
    }

    pub(crate) fn status_line(&self) -> String {
        self.status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| String::new())
    }

    pub(crate) fn engine_log(&self) -> &VecDeque<String> {
        &self.log
    }

    pub(crate) fn update_age(&self) -> String {
        match self.last_update {
            None => "No reading yet".into(),
            Some(at) => {
                let secs = at.elapsed().as_secs();
                // "Just now" for the first 8 s.
                if secs < 8 {
                    "Updated just now".into()
                } else if secs < 60 {
                    format!("Updated {secs} s ago")
                } else {
                    format!("Updated {} min ago", secs / 60)
                }
            }
        }
    }

    pub(crate) fn diagnostics(&self) -> bool {
        self.profiles.diagnostics
    }
}

// ---------------------------------------------------------------- style

pub fn apply_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();

    // The type scale: body and labels 16, values 16, helper 14,
    // group headings 13 capitals, page title 22. Nothing below 13 px. Measured to
    // fit at 3440x1440 / about 83 PPI.
    style.text_styles = [
        (egui::TextStyle::Small, egui::FontId::proportional(14.0)),
        (egui::TextStyle::Body, egui::FontId::proportional(16.0)),
        (egui::TextStyle::Button, egui::FontId::proportional(16.0)),
        (egui::TextStyle::Heading, egui::FontId::proportional(22.0)),
        (egui::TextStyle::Monospace, egui::FontId::monospace(16.0)),
    ]
    .into();

    // 8 px grid everywhere.
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.spacing.window_margin = egui::Margin::same(16);

    use palette::{ACCENT, BASE, BORDER, CARD, CONTROL, HANDLE, HOVER, MUTED, PRESSED, RAIL, TEXT};
    style.visuals.dark_mode = true;
    style.visuals.panel_fill = BASE;
    style.visuals.window_fill = CARD;
    style.visuals.window_stroke = egui::Stroke::new(1.0_f32, BORDER);
    style.visuals.faint_bg_color = CARD;
    style.visuals.extreme_bg_color = egui::Color32::from_rgb(8, 8, 10);
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.hyperlink_color = MUTED;

    // Surfaces: steps big enough to read near black; control borders >= 3:1.
    // Pressed/focused stay neutral grey - the accent never marks focus. The
    // slider handle is drawn with the hovered state's bg_fill
    // (egui-0.31.1 slider.rs:807) and the rail with the inactive bg_fill
    // (slider.rs:766), so the hovered bg_fill is set brighter than the rail and
    // the handle reads as a handle (110,110,118 on 64,64,72).
    // egui 0.31.1 maps KEYBOARD FOCUS to the *active*
    // visuals (style.rs:1076-1078), and the 2 px TEXT `active.bg_stroke` is the
    // focus frame on buttons, dropdowns, checkboxes, the mode rows and tabs (which
    // draw it themselves) and the text field (which uses `selection.stroke`).
    // The ring is NOT the visible focus on sliders: the handle paints a fill + a
    // fg_stroke and never draws bg_stroke (slider.rs:803-809), so a focused handle
    // would look like a hovered one (1.15:1). The handle's drawn radius DOES add
    // `visuals.expansion` (slider.rs:806), so `active.expansion = 2` makes a
    // focused or dragged handle 2 px BIGGER than rest (64,64,72) or hover
    // (110,110,118): a size change, not a hue change. (Set globally, it would make
    // pressed/focused stock buttons draw 2 px larger; the global value is 0, set further
    // down, and only the slider's own ui raises it.)
    {
        let s = &mut style.visuals.widgets;
        s.noninteractive.weak_bg_fill = BASE;
        s.noninteractive.bg_fill = egui::Color32::from_rgb(40, 40, 46);
        s.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(40, 40, 46));
        s.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
        s.noninteractive.expansion = 0.0;

        s.inactive.weak_bg_fill = CONTROL;
        s.inactive.bg_fill = RAIL;
        s.inactive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER);
        s.inactive.fg_stroke = egui::Stroke::new(2.0_f32, TEXT); // handle ring
        s.inactive.expansion = 0.0;

        s.hovered.weak_bg_fill = HOVER;
        s.hovered.bg_fill = HANDLE;
        s.hovered.bg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(120, 120, 128));
        s.hovered.fg_stroke = egui::Stroke::new(2.0_f32, TEXT);
        s.hovered.expansion = 0.0;

        s.active.weak_bg_fill = PRESSED;
        s.active.bg_fill = egui::Color32::from_rgb(120, 120, 128);
        s.active.bg_stroke = egui::Stroke::new(2.0_f32, TEXT); // focus frame
        s.active.fg_stroke = egui::Stroke::new(2.0_f32, TEXT);
        // Focus and press must NEVER move a control's edges. egui maps focus and
        // press to the `active` visuals and reads this one field, so a global
        // `expansion = 2` would make every focused/pressed Button, ComboBox, Checkbox
        // and TextEdit grow 2 px per side. It is 0 everywhere; only the slider's own
        // ui raises it (pages.rs::row_slider), where the handle is the one control
        // allowed to change size.
        s.active.expansion = 0.0;

        // An OPEN dropdown draws with a fifth state, `widgets.open`
        // (containers/combo_box.rs:464-466), that the four above do not cover: left alone
        // it takes egui's default (45,45,45) fill, a 1.79:1 border and a 2 px corner
        // directly above a popup with 6 px ones. It takes the control's own palette:
        // the pressed fill (the box is "held down" while its list is out), the control
        // BORDER (3.07:1) and the one corner radius, so the box does not change shape or
        // lose its edge when it opens. (The radius is set with the other four below.)
        s.open.weak_bg_fill = PRESSED;
        s.open.bg_fill = RAIL;
        s.open.bg_stroke = egui::Stroke::new(1.0_f32, BORDER);
        s.open.fg_stroke = egui::Stroke::new(2.0_f32, TEXT);
        s.open.expansion = 0.0;
    }

    // egui's default selection colour is blue (style.rs:1393, (0,92,128)); it would
    // leak into selected list rows, text selection and the slider's trailing
    // fill (slider.rs:793 paints selection.bg_fill). Replace it with the accent.
    // A near-white 1 px selection.stroke ring on every selected item would read as a
    // focus ring.
    // TextEdit draws its FOCUS frame with `selection.stroke`
    // (text_edit/builder.rs:442-448). At 1 px accent that is a 1.09:1 hue shift -
    // invisible to colour-blind eyes, and against the rule that the accent never
    // marks focus. It carries the SAME 2 px TEXT frame every other control
    // uses; the custom rows do not use selection.stroke for anything, so this
    // cannot bring back a double ring (the accent FILL is still what marks a
    // selected item).
    style.visuals.selection.bg_fill = ACCENT;
    style.visuals.selection.stroke = egui::Stroke::new(2.0_f32, TEXT);
    style.visuals.slider_trailing_fill = true;

    // "One corner radius" must reach the STOCK widgets too, not only the app's own painted
    // pills/cards: egui's default keeps the dropdowns, buttons, the text field, the checkbox, the
    // refresh glyph and the selected row inside an open dropdown at about 2 px beside the 6 px
    // pills. `WidgetVisuals::corner_radius` is read by each of those (button.rs, combo_box.rs,
    // checkbox.rs, text_edit/builder.rs) for the widget's state, so set it on every interactive
    // state. The slider handle is a disc and the rail clamps the radius to its own half-height, so
    // neither is affected.
    {
        let radius = egui::CornerRadius::same(RADIUS);
        let s = &mut style.visuals.widgets;
        s.noninteractive.corner_radius = radius;
        s.inactive.corner_radius = radius;
        s.hovered.corner_radius = radius;
        s.active.corner_radius = radius;
        s.open.corner_radius = radius;
    }

    ctx.set_style(style);
}

// ---------------------------------------------------------------- chrome

/// A 13 px capital heading with the app's one letter-spacing. One shared helper
/// so no heading can drift - every 13 px capitals heading in
/// the app (sidebar groups, Monitor columns, Screen groups, Profiles, Settings,
/// Diagnostics column names) uses this and looks identical.
pub(crate) fn heading_text(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text.into().to_uppercase())
        .size(13.0)
        .color(palette::MUTED)
        .extra_letter_spacing(1.0)
}

/// The single corner radius of the app: buttons, dropdowns, text fields, cards,
/// popups, modals, the selected mode pill and the tab pills all share it. 6 px is
/// what egui already uses for popups and modals. The slider handle
/// stays a disc (a knob is round in every system) and the slider's rail clamps
/// this to its own half-height, giving fully round rail ends.
pub const RADIUS: u8 = 6;

/// The left column: monitor card on top, then the picture modes as a grouped
/// list. Everything shares ONE centre line: the title, the
/// drawing, the name, the resolution, the separator, the group headings and the
/// mode items.
///
/// There is no reserved waiting-note slot: it would leave a 76 px band above GAME
/// MODE (against the 36 px rhythm the other two groups set) and truncate the same
/// sentence the bottom bar shows in full. While the current mode is unknown the
/// reason shows in the bottom bar AND as the hover text of the dimmed rows - exactly
/// where the pointer is. The first heading sits at the same rhythm as the others.
///
/// All eleven live-mapped modes show, the registers mark/dim/gate nothing, only the
/// current mode gets the accent fill, rows carry no border at rest, one radius, and
/// the list reaches the screen reader. The list dims as a whole ONLY while 0x15 is
/// unread - once, through egui's own disabled fade (passing a dim colour INTO the
/// disabled ui would be faded again, landing at 1.95:1; passing TEXT inside a
/// disabled ui lands at 4.4:1).
///
/// The list stays disabled until 0x15 has a reading (gated by the one `mode_known`
/// predicate), which also gates accessibility clients (egui context.rs:1272-1276).
fn nav_panel(app: &mut App, ctx: &egui::Context, hud: &mut Vec<String>) {
    egui::SidePanel::left("nav")
        .resizable(false)
        .exact_width(SIDEBAR_W)
        .frame(
            egui::Frame::new()
                .fill(palette::BASE)
                // The bottom line stops at this divider, so the sidebar is ONE
                // full-height column and nothing is drawn in its last 40 px (no
                // empty box in the bottom-left corner). The padding keeps the
                // sidebar's content clear of the bar.
                .inner_margin(egui::Margin { left: 16, right: 16, top: 16, bottom: 40 }),
        )
        .show(ctx, |ui| {
            let centre_x = ui.cursor().min.x + (ui.available_width() / 2.0);
            ui.vertical_centered(|ui| {
                sidebar_monitor_card(app, ui, hud);
                sidebar_mode_list(app, ui, hud, centre_x);
                if let Some(c) = app.reading(0x15).and_then(codes::picture_mode_name) {
                    hud.push(format!("current {c}"));
                }
            });
            app.sidebar_bottom = ui.cursor().min.y;
        });
}

/// The sidebar's top block: title, monitor drawing, model, KDE's mode, separator.
fn sidebar_monitor_card(app: &App, ui: &mut egui::Ui, hud: &mut Vec<String>) {
    // The window title and the content's tab row share one centre line. The
    // sidebar's top margin (16 px) sits 8 px above the CentralPanel's (24 px),
    // which would put the 22 px title's cap centre about 9 px above the 16 px
    // tabs' (27 against 36). The title must come DOWN, so 8 px is added above
    // it. (Lifting the block instead does not work: `add_space` cannot go
    // backwards - egui ui.rs:1784 -> layout.rs:675, amounts are clamped to
    // >= 0 - and an advance through a zero-size rect at `y - 8.0` is a no-op,
    // because egui clamps the cursor to the row bottom, layout.rs:758-760.)
    ui.add_space(8.0);
    ui.label(egui::RichText::new(APP_TITLE).size(22.0));
    ui.add_space(8.0);

    draw_monitor_glyph(ui);
    ui.add_space(8.0);
    match app.monitor.as_ref() {
        Some(m) => {
            ui.label(egui::RichText::new(m.model.clone()).size(16.0));
            hud.push(format!("monitor {}", m.model));
        }
        None => {
            ui.label(
                egui::RichText::new(if app.detecting {
                    "Finding your monitor\u{2026}"
                } else {
                    "No monitor found"
                })
                .size(14.0)
                .color(palette::MUTED),
            );
        }
    }
    if let Some(mode) = app.mode.clone() {
        ui.add_space(4.0);
        hud.push(mode.clone());
        ui.label(egui::RichText::new(mode).size(14.0).color(palette::MUTED));
    }
    ui.add_space(8.0);
    ui.separator();
}

/// The grouped picture-mode list, its rows centred on `centre_x` (the column's centre line).
fn sidebar_mode_list(app: &mut App, ui: &mut egui::Ui, hud: &mut Vec<String>, centre_x: f32) {
    // All three sidebar headings sit the SAME distance above. With egui's
    // pending 8 px item spacing, a 16 px `add_space` before a heading measures
    // the same rect gap for the first group as for the others. But the layout
    // boxes being equal (24 px each) is not enough, because the EYE compares
    // the line and the text: GAME MODE would sit 29 px under the separator
    // while the other two headings sit 36 px under the last mode's ink. 7 px
    // more here (23 px in all) makes the first gap what the other two are.
    ui.add_space(23.0);

    let known = app.mode_known();
    let chosen = app.chosen_mode();
    for (gi, (group, modes)) in codes::PICTURE_MODE_GROUPS.iter().enumerate() {
        // The group heading stays a full-contrast section label; only the
        // mode ROWS dim while the current mode is unknown. Putting the
        // heading inside `add_enabled_ui(false)` would fade MUTED to 2.43:1
        // (hard to read). The heading is drawn enabled.
        if gi > 0 {
            ui.add_space(16.0);
        }
        ui.label(heading_text(format!("{group} MODE")));
        // Same gap for every group: 16 px + egui's pending 8 px, the
        // identical rule the first heading uses above.
        ui.add_enabled_ui(known, |ui| {
            for m in *modes {
                let y = ui.cursor().min.y;
                let rect = egui::Rect::from_min_size(
                    egui::pos2(centre_x - (SIDEBAR_W - 32.0) / 2.0, y),
                    egui::vec2(SIDEBAR_W - 32.0, 32.0),
                );
                // TEXT, never a hand-dimmed colour - inside a
                // disabled ui egui fades the painter's colours once
                // (toward the base), which lands at 4.4:1.
                let response = flat_selectable(
                    ui,
                    rect,
                    m.name,
                    chosen == Some(m.value),
                    16.0,
                    palette::TEXT,
                );
                if !known {
                    // The reason for the disabled list, at the
                    // pointer, on the same `mode_known` predicate that
                    // disables it. `on_disabled_hover_text` works on
                    // rows allocated in a disabled ui (response.rs:828).
                    response
                        .clone()
                        .on_disabled_hover_text(MODE_NOT_READ);
                }
                if response.clicked() {
                    app.pick_picture_mode(m.value);
                }
                hud.push(format!("mode {}", m.name));
                // The 40 px row pitch is the 32 px row + egui's 8 px
                // spacing, already paid by `allocate_rect`.
            }
        });
    }
}

/// A selectable list row: no border at rest, a fill on hover, the accent fill
/// for the chosen one, ONE corner radius for both states, a visible 2 px focus
/// frame (from `active.bg_stroke`), and a screen-reader announcement that carries the selected
/// state ("Calibration 2, selected"). `Ui::interact` makes it keyboard-focusable
/// (ui.rs:1060 -> create_widget with allow_focus=true).
pub(crate) fn flat_selectable(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    text: &str,
    selected: bool,
    size: f32,
    text_colour: egui::Color32,
) -> egui::Response {
    let response = ui.allocate_rect(rect, egui::Sense::click());
    // The app's ONE corner radius (`RADIUS`), shared with tabs,
    // buttons, dropdowns, cards, modals and popups.
    let radius = egui::CornerRadius::same(RADIUS);
    let visuals = ui.style().interact_selectable(&response, selected);
    let fill = if selected {
        palette::ACCENT
    } else if response.is_pointer_button_down_on() {
        palette::PRESSED
    } else if response.hovered() {
        palette::HOVER
    } else if response.has_focus() {
        palette::CONTROL
    } else {
        egui::Color32::TRANSPARENT
    };
    if fill != egui::Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, radius, fill);
    }
    if response.has_focus() {
        // `active.bg_stroke` is 2 px of TEXT (apply_style) - egui 0.31.1 has
        // no separate focus-ring setting.
        ui.painter()
            .rect_stroke(rect, radius, visuals.bg_stroke, egui::StrokeKind::Inside);
    }
    let colour = if selected { palette::TEXT } else { text_colour };
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(size),
        colour,
    );
    response.widget_info(|| {
        let mut w = egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), text);
        w.selected = Some(selected);
        w
    });
    response
}

/// A monitor drawn with shapes (this app's own; no LG artwork). Reserved as one
/// block so `vertical_centered` centres it on the same axis as the text under it.
fn draw_monitor_glyph(ui: &mut egui::Ui) {
    // The box is as tall as the drawing's ink (the frame's top is at y 1, the stand's
    // bottom at 57.5) plus 2 px, so the space under the drawing is the space above it.
    let (rect, _) = ui.allocate_exact_size(egui::vec2(120.0, 60.0), egui::Sense::hover());
    let at = rect.min;
    let painter = ui.painter();
    let frame = egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(200, 200, 210));
    let screen = egui::Rect::from_min_max(at + egui::vec2(12.0, 2.0), at + egui::vec2(108.0, 46.0));
    painter.rect_filled(screen.shrink(3.0), 2.0, palette::BASE);
    painter.rect_stroke(screen, 3.0, frame, egui::StrokeKind::Middle);
    // the accent bar suggests a picture, and it is this app's colour, not LG's
    painter.rect_filled(
        egui::Rect::from_min_max(at + egui::vec2(24.0, 28.0), at + egui::vec2(66.0, 34.0)),
        1.0,
        palette::ACCENT,
    );
    painter.line_segment(
        [at + egui::vec2(60.0, 46.0), at + egui::vec2(60.0, 56.0)],
        frame,
    );
    painter.line_segment(
        [at + egui::vec2(44.0, 56.0), at + egui::vec2(76.0, 56.0)],
        egui::Stroke::new(3.0_f32, egui::Color32::from_rgb(200, 200, 210)),
    );
}

/// The small tab row at the top of the content: Monitor · Sound & power · Profiles ·
/// Settings, and Diagnostics only when switched on. Tab labels are 16 px, the
/// body size. Rows draw like the mode list: one corner radius, visible focus, and
/// the current tab announced to screen readers.
///
/// Each pill HUGS its word - 16 px of padding each side, 8 px between pills. A fixed 88 px pitch
/// would make the eye read gaps of 30 to 48 px between the words, and "Diagnostics" (79 px of ink)
/// would fill its pill edge to edge. Word widths come from the laid-out text
/// (`Fonts::layout_no_wrap`, epaint-0.31.1/src/text/fonts.rs:582), the way egui's own
/// SelectableLabel sizes itself; the first pill still starts on the content edge.
fn tab_row(app: &mut App, ui: &mut egui::Ui, hud: &mut Vec<String>) {
    let mut pages: Vec<(Page, &str)> = Page::ALL.to_vec();
    if app.diagnostics() {
        pages.push((Page::Advanced, "Diagnostics"));
    }
    let current = app.page;
    let top = ui.cursor().min;
    // Evidence of where the tab row was drawn this frame (the `gestures` step scrolls
    // Diagnostics and checks it did not move).
    hud.push(format!("tabrow {:.0},{:.0}", top.x, top.y));
    let row = egui::Rect::from_min_size(top, egui::vec2(CONTENT_W, 24.0));
    const PILL_PAD: f32 = 16.0;
    const PILL_GAP: f32 = 8.0;
    let widths: Vec<f32> = pages
        .iter()
        .map(|(_, label)| {
            ui.fonts(|f| {
                f.layout_no_wrap((*label).to_string(), egui::FontId::proportional(16.0), palette::TEXT)
                    .rect
                    .width()
            }) + 2.0 * PILL_PAD
        })
        .collect();
    let mut picked: Option<Page> = None;
    {
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(row)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let mut x = row.min.x;
        for (i, (page, label)) in pages.iter().enumerate() {
            let rect = egui::Rect::from_min_size(egui::pos2(x, row.min.y), egui::vec2(widths[i], 24.0));
            hud.push(format!("tab {label}"));
            let r = flat_selectable(&mut child, rect, label, current == *page, 16.0, palette::TEXT);
            if r.clicked() {
                picked = Some(*page);
            }
            x += widths[i] + PILL_GAP;
        }
    }
    // Fixed pitch: the row pays back exactly its height (every tab's first
    // heading starts at the same y, with or without a lock).
    ui.advance_cursor_after_rect(row);
    if let Some(page) = picked {
        app.page = page;
        app.notice = None; // a new tab clears the old notice
    }
}

pub(crate) fn bottom_bar(app: &mut App, ctx: &egui::Context) {
    // Fixed slot: the notice changes text, never the page height. Margins
    // and the 40 px height match the page grid; the notice truncates instead of
    // running under the right-hand items, and shows its full text on hover
    // (label.rs:256). Created AFTER the page on purpose (focus order): the
    // reservation panel already holds the space; this Area paints it.
    let screen = ctx.screen_rect();
    let bar = egui::Rect::from_min_max(
        egui::pos2(screen.min.x, screen.max.y - 40.0),
        egui::pos2(screen.max.x, screen.max.y),
    );
    // A fixed Area senses clicks by default, and a click sense is focusable, so the
    // bar itself would be one invisible Tab stop on every page (one Tab press would
    // land on nothing and show no focus mark, the stop before the refresh glyph).
    // `Sense::hover()` keeps the bar non-focusable; its only real control, the
    // refresh glyph added inside, still takes focus normally.
    // `fade_in(false)` (containers/area.rs:338). An Area fades in for 1/12 s after it
    // first shows (area.rs:147, :558-566); the bar would be painted at 67-78 % strength
    // in a plain check picture (taken ~40 ms after the first frame), so two runs of one
    // picture would differ, and the user would see the bar fade in on every window open.
    egui::Area::new(egui::Id::new("bottom-area"))
        .fade_in(false)
        .order(egui::Order::Background)
        .sense(egui::Sense::hover())
        .fixed_pos(bar.min)
        .show(ctx, |ui| {
            // The divider line starts at the SIDEBAR's edge, not at
            // x = 0: the sidebar is one full-height column (its frame pads its last
            // 40 px), so the bar and the sidebar meet cleanly at the divider instead
            // of crossing each other and leaving an empty 311 x 39 box in the
            // bottom-left corner.
            ui.painter().hline(
                SIDEBAR_W..=bar.max.x,
                bar.min.y,
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(40, 40, 46)),
            );
            let avail = egui::Rect::from_min_max(
                egui::pos2(bar.min.x + 16.0, bar.min.y + 8.0),
                egui::pos2(bar.max.x - 16.0, bar.max.y - 8.0),
            );
            // The fixed-status variants live in this slot and run off the ONE
            // `mode_known` predicate (bottom bar, sidebar gate and row hover test
            // the same thing).
            let waiting_mode = app.monitor.is_some() && !app.mode_known();
            let notice = if app.detecting && app.monitor.is_none() {
                Some("Looking for your monitor\u{2026}".to_string())
            } else if let Some(text) = app.notice_text() {
                // A notice - the failure one included - is never hidden by the
                // waiting line; the line is for the slot when nothing else is in it.
                Some(text.clone())
            } else if waiting_mode {
                Some(MODE_NOT_READ.to_string())
            } else {
                None
            };
            let age = app.update_age();
            // The age and the refresh control END on the content
            // block's right edge, the same fixed line the notice starts under -
            // nav, content and their controls read as one composition at every
            // window width, and at 3440 the refresh is no longer ~1,800 px from
            // everything it applies to.
            let content_right = (SIDEBAR_W + 24.0 + CONTENT_GUTTER + CONTENT_W)
                .min(avail.max.x);
            let age_w = ui.fonts(|f| {
                f.layout_no_wrap(age.clone(), egui::FontId::proportional(14.0), palette::MUTED)
                    .rect
                    .width()
            });
            let right_w = 24.0 + 8.0 + age_w; // the 24 x 24 button, its gap, the age label
            let right = egui::Rect::from_min_max(
                egui::pos2(content_right - right_w, avail.min.y),
                egui::pos2(content_right, avail.max.y),
            );
            // The notice starts at the CONTENT's left edge - the
            // same fixed gutter from the sidebar the page uses - so a message
            // sits under the settings it talks about, not 1000 px to their left.
            let content_left = (SIDEBAR_W + 24.0 + CONTENT_GUTTER).min(right.min.x);
            let left = egui::Rect::from_min_max(
                egui::pos2(content_left, avail.min.y),
                egui::pos2(right.min.x - 16.0, avail.max.y),
            );
            // Focus order: the page widgets come first, then the notice
            // label (not focusable), and the refresh glyph LAST - egui follows
            // creation order for Tab focus.
            if let Some(text) = notice {
                ui.allocate_new_ui(
                    egui::UiBuilder::new()
                        .max_rect(left)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(text).size(14.0).color(palette::TEXT),
                            )
                            .truncate(),
                        );
                    },
                );
            }
            let mut refresh = false;
            ui.allocate_new_ui(
                egui::UiBuilder::new()
                    .max_rect(right)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
                |ui| {
                    // `add_sized` cannot go below the button's own padding + glyph +
                    // padding (8 + 13 + 8 = 29 px wide at the app's button padding),
                    // so the "24 x 24" refresh would be 29 x 24. 4 px of
                    // side padding in this one ui makes the glyph button fit its 24 px.
                    ui.spacing_mut().button_padding = egui::vec2(4.0, 4.0);
                    let r = ui.add_sized(
                        [24.0, 24.0],
                        egui::Button::new(egui::RichText::new("\u{27F3}").size(14.0)),
                    );
                    // A bare glyph has no accessible name; give the screen
                    // reader "Refresh" (response.rs:946).
                    r.widget_info(|| {
                        let mut w = egui::WidgetInfo::new(egui::WidgetType::Button);
                        w.label = Some("Refresh".to_string());
                        w
                    });
                    refresh = r.clicked();
                    ui.label(egui::RichText::new(age).size(14.0).color(palette::MUTED));
                },
            );
            if refresh {
                app.refresh_now();
            }
        });
}

/// The profile-overwrite confirmation as a true modal: `egui::Modal` blocks
/// interaction with the page behind it and closes on Esc
/// (egui-0.31.1/src/containers/modal.rs:12, :146). The title uses the page style so
/// it sits on the type scale.
fn confirm_dialogs(app: &mut App, ctx: &egui::Context) {
    if let Some(name) = app.confirm_overwrite.clone() {
        let mut result: Option<bool> = None;
        let response = egui::Modal::new(egui::Id::new("confirm-overwrite"))
            .frame(modal_frame())
            .show(ctx, |ui| {
            ui.label(egui::RichText::new(format!("Replace \u{2018}{name}\u{2019}?")).size(22.0));
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new("A profile with that name already exists. Saving overwrites it.")
                    .size(14.0),
            );
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                // No `.fill()` override here - it would squash egui's hover and
                // focus feedback (the button.rs fill trap).
                if ui.add_sized([96.0, 32.0], egui::Button::new("Replace")).clicked() {
                    result = Some(true);
                }
                if ui.add_sized([96.0, 32.0], egui::Button::new("Cancel")).clicked() {
                    result = Some(false);
                }
            });
        });
        if let Some(answer) = result {
            app.confirm_overwrite = None;
            if answer {
                app.save_profile_named(&name);
            }
        } else if response.should_close() {
            app.confirm_overwrite = None;
        }
    }
}

/// The confirm dialog's frame: `egui::Modal` draws with the popup frame, whose
/// margin is `menu_margin` (6 px), which would make the dialog the most cramped
/// surface in the app. This frame
/// puts the modal on the app's own spacing scale: 16 px padding, the shared
/// `RADIUS`, the card fill and a 1 px border, matching every other box.
fn modal_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(palette::CARD)
        .corner_radius(RADIUS)
        .inner_margin(16)
        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER))
}

pub(crate) fn card(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .fill(palette::CARD)
        .corner_radius(RADIUS) // the one radius, shared with every box
        .inner_margin(12)
        .show(ui, |ui| {
            // A card fills the content block's width (its text wraps
            // inside it) instead of hugging its own words, so the two cards that end the
            // Diagnostics page end on the same edge.
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(text).size(14.0).color(palette::TEXT));
        });
}

/// "a, b and c" - the lock sentence names its settings in words.
pub(crate) fn join_and(names: &[String]) -> String {
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        _ => {
            let (last, rest) = names.split_last().expect("len checked");
            format!("{} and {}", rest.join(", "), last)
        }
    }
}

pub(crate) fn spec_label(code: u8) -> &'static str {
    codes::spec(code).map(|s| s.label).unwrap_or("Setting")
}
