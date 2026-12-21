//! The engine thread: every ddcutil / kscreen-doctor call happens here, never on the
//! UI thread. A slider drag does NOT stream writes (the UI sends one write when the
//! drag ends, as LG's OnScreen Control for Windows also writes on release); the engine
//! still coalesces SAME-code neighbours that arrive inside its short settle window (a
//! keyboard burst, two Applies at clicking pace), so only the latest value for that code
//! leaves.
//!
//! The app does **one** ddcutil call per write, with `--noverify` (ddcutil 3.0.2
//! verifies by default - `ddcutil --help`: "--verify  Verify the value set by
//! setvcp (default)", so leaving that on would stack a second check on top of ours),
//! then one read-back. A value the panel keeps against a write is therefore sent
//! exactly once and reported to the UI as a refusal with the monitor's own number -
//! the UI turns that row into "Locked". There is no app-level retry loop: ddcutil
//! already retries the bus itself (`--maxtries`, and
//! `--max-setvcp-and-verify-tries=count  Max set/verify cycles for setvcp. Default=1.`,
//! both from `ddcutil --help`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::codes;
use crate::ddcutil::{self, CapEntry, Monitor, Programs, Reading};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// Find the monitor again, then read its capabilities and values.
    Detect,
    /// Re-read the values of every code we know about. Without a monitor this re-detects.
    Refresh,
    /// An ordinary write (sliders, colour temperature, volume).
    Set { code: u8, value: u16 },
    /// A picture mode picked in the left column's mode list - the only path that may
    /// write VCP 0x15. The engine validates it against the eleven measured values.
    SetPictureMode(u16),
    DpmsOff,
}

#[derive(Debug)]
pub enum Event {
    /// The monitor, plus KDE's mode for its connector, read once here (never on the
    /// UI thread, never per frame).
    Detected(Result<(Monitor, Option<String>), String>),
    Caps(BTreeMap<u8, CapEntry>),
    Values(BTreeMap<u8, Reading>),
    /// A write the engine ran or refused. `readback` is what the single read-back
    /// after the write returned - `None` means "no number" (the write never started,
    /// or the read-back itself failed); the result text says which. There is no
    /// in-band sentinel number. `reread` says whether the engine really followed this
    /// answer with a full re-read of every code. The UI may only say "every value was
    /// read again" when it is true; the mode path's two early returns (no monitor, a
    /// value outside the eleven) re-read nothing.
    Written {
        code: u8,
        value: u16,
        readback: Option<u16>,
        reread: bool,
        result: Result<(), String>,
    },
    Info(String),
}

/// The write queue, kept apart from the thread so the self-test can exercise it
/// without touching a monitor.
///
/// An ORDERED Vec, not a BTreeMap. Writes leave in the order the user made them;
/// `push` merges only with the entry DIRECTLY before it, and only when that one
/// carries the same code. A map keyed by code would sort every batch by code number
/// and merge a code across whatever sat between the two writes: red 40 / preset
/// 6500K / brightness 30 / red 41 would go out as `10 30`, `14 5`, `16 41`, with
/// brightness jumping ahead and red merged across the preset.
#[derive(Debug, Default)]
pub struct Pending {
    order: Vec<(u8, u16)>,
}

impl Pending {
    /// Queues the newest value for a code. A repeat of the code that sits at the
    /// end of the queue replaces that entry (one gesture of that code coalesces);
    /// a repeat across a different code does NOT - it keeps its place in order.
    pub fn push(&mut self, code: u8, value: u16) {
        match self.order.last_mut() {
            Some(last) if last.0 == code => *last = (code, value),
            _ => self.order.push((code, value)),
        }
    }

    pub fn take(&mut self) -> Vec<(u8, u16)> {
        std::mem::take(&mut self.order)
    }
}

/// A cheap handle for waking the window's painter from another thread. The window
/// installs its `egui::Context` when it opens and clears it when it closes; while no
/// window is open, wake-ups are simply dropped.
pub type Repaint = Arc<Mutex<Option<egui::Context>>>;

pub(crate) fn wake(repaint: &Repaint) {
    let ctx = repaint
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(ctx) = ctx {
        ctx.request_repaint();
    }
}

pub struct Engine {
    tx: Sender<Job>,
    pub events: Receiver<Event>,
    /// One terse line telling whoever reads diagnostics what happened last. Plain-word
    /// feedback for the user is built by the UI from the events, not from this.
    pub status: Arc<Mutex<String>>,
    /// The shared repaint slot: the window installs its `egui::Context` here when it
    /// opens and clears it when it closes; the engine wakes the painter through it after
    /// every job, and main.rs's tray handler (`deliver_tray_cmd`) wakes it the same way
    /// after it queues an Open or a Quit for the window.
    pub repaint: Repaint,
    handle: Option<JoinHandle<()>>,
    /// Cleared by `Engine::drop` so the worker leaves its wait loop even if another
    /// component still holds a clone of the job sender (the tray does).
    running: Arc<AtomicBool>,
}

impl Engine {
    pub fn start(programs: Programs) -> Engine {
        let (tx, rx) = mpsc::channel();
        let (etx, events) = mpsc::channel();
        let status = Arc::new(Mutex::new(String::from("starting")));
        let repaint: Repaint = Arc::new(Mutex::new(None));
        let running = Arc::new(AtomicBool::new(true));
        let worker_status = Arc::clone(&status);
        let worker_repaint = Arc::clone(&repaint);
        let worker_running = Arc::clone(&running);
        let handle = thread::Builder::new()
            .name("engine".into())
            .spawn(move || {
                worker(rx, etx, worker_repaint, worker_status, programs, worker_running)
            })
            .expect("spawn engine thread");
        Engine {
            tx,
            events,
            status,
            repaint,
            handle: Some(handle),
            running,
        }
    }

    pub fn send(&self, job: Job) {
        let _ = self.tx.send(job);
    }

    /// A clone of the job sender for threads that must not own the engine (tray).
    pub fn sender(&self) -> Sender<Job> {
        self.tx.clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Clear the run flag: the worker checks it after every wait (waits are capped
        // at 500 ms) and leaves its loop. We do NOT join here: a ddcutil already running
        // is a separate child process that finishes on its own and is never cut off
        // halfway, and the sandboxed self-test replaces it with its own stand-in. The
        // self-test's `shutdown` step measures the real wait instead of assuming it.
        // (Unverified against the installed source: std threads keep running detached
        // when their JoinHandle is dropped, per the std docs.)
        self.running.store(false, Ordering::SeqCst);
        self.handle.take();
    }
}

fn set_status(status: &Mutex<String>, text: impl Into<String>) {
    *status.lock().unwrap_or_else(|e| e.into_inner()) = text.into();
}

fn worker(
    rx: Receiver<Job>,
    out: Sender<Event>,
    repaint: Repaint,
    status: Arc<Mutex<String>>,
    programs: Programs,
    running: Arc<AtomicBool>,
) {
    let mut monitor: Option<Monitor> = None;
    let mut pending = Pending::default();
    // No periodic re-read: LG's OnScreen Control for Windows has none either. Every
    // read here answers a job.

    while let Some(job) = next_job(&rx, &running) {
        match job {
            Job::Set { code, value } => {
                pending.push(code, value);
                let disconnected = write_burst(&rx, &programs, &mut pending, &mut monitor, &out, &status);
                wake(&repaint);
                if disconnected {
                    break;
                }
            }
            Job::SetPictureMode(value) => {
                // Discrete mode pick: take the newest pick that is IMMEDIATELY
                // adjacent (the user's last click is the mode the monitor ends
                // in, and the engine keeps only the newest of several queued picks).
                // The first job of another kind is a barrier - a Set queued
                // between two picks runs BETWEEN them, never after the second. The
                // sliders' queued values go out first, then the mode switch, then
                // the kept jobs; a Set that comes back through `feed` is flushed
                // after. (Apart from the older picks, nothing taken from the queue
                // is dropped.)
                let (value, later, disconnected) = take_adjacent_picks(&rx, value);
                flush(&programs, &mut pending, &mut monitor, &out, &status);
                write_picture_mode(&programs, value, &mut monitor, &out, &status);
                for job in later {
                    feed(&programs, job, &mut pending, &mut monitor, &out, &status);
                }
                flush(&programs, &mut pending, &mut monitor, &out, &status);
                wake(&repaint);
                if disconnected {
                    break;
                }
            }
            other => {
                feed(&programs, other, &mut pending, &mut monitor, &out, &status);
                // `feed` queues no Set for these jobs, so this flush normally writes
                // nothing; it is here so `pending` is empty at the top of the loop
                // (see `next_job`) whatever `feed` does.
                flush(&programs, &mut pending, &mut monitor, &out, &status);
                wake(&repaint);
            }
        }
    }
}

/// The worker's wait for its next job; `None` when it must leave its loop (the app is
/// quitting, or every sender is gone).
fn next_job(rx: &Receiver<Job>, running: &AtomicBool) -> Option<Job> {
    loop {
        if !running.load(Ordering::SeqCst) {
            return None;
        }
        // Never sleep longer than 500 ms, so the worker sees `Engine::drop` (which
        // clears `running`) within half a second.
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(job) => return Some(job),
            Err(RecvTimeoutError::Timeout) => {
                // Re-check after the wait: the app may be quitting. There is NO "flush
                // pending on a timeout" branch: every path that queues a Set drains it
                // before returning to the top of the loop (the settle loop writes once
                // the writes stop arriving), so `pending` is always empty at the top.
                // The self-test's `act` step checks that the queue drains on its own.
                if !running.load(Ordering::SeqCst) {
                    return None;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// A `Job::Set` and the Sets right behind it: written once they settle, then the job that
/// ended the burst; `true` when the queue's senders are gone.
fn write_burst(
    rx: &Receiver<Job>,
    programs: &Programs,
    pending: &mut Pending,
    monitor: &mut Option<Monitor>,
    out: &Sender<Event>,
    status: &Arc<Mutex<String>>,
) -> bool {
    // A slider drag does not stream writes (the UI sends one at release),
    // so this absorbs the writes that DO arrive back-to-back: a held key
    // repeating, or two Applies of the same profile at clicking pace. Absorb
    // LATER, IMMEDIATELY ADJACENT Set jobs and keep re-anchoring the settle
    // clock at every new value, so only the latest value for that code
    // leaves. The first job of another kind is a barrier - it
    // goes back through `feed` after this write, and Sets queued BEHIND
    // it are not pulled forward. Merging only joins neighbouring writes
    // of the same code; no write moves across a picture-mode pick in
    // either direction.
    let mut barrier: Option<Job> = None;
    let mut last_set = Instant::now();
    let disconnected = loop {
        match rx.try_recv() {
            Ok(Job::Set { code, value }) => {
                pending.push(code, value);
                last_set = Instant::now();
            }
            Ok(other) => {
                barrier = Some(other);
                break false;
            }
            Err(TryRecvError::Empty) => {
                if last_set.elapsed() >= SETTLE {
                    break false;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(TryRecvError::Disconnected) => break true,
        }
    };
    flush(programs, pending, monitor, out, status);
    // The barrier itself, in queue order. If it is a mode pick, FIRST
    // absorb any picks immediately adjacent to it (the user's last
    // click is the mode the monitor ends in - two clicks in the same
    // pending burst merge to the newest), stopping at the next job of
    // another kind, which goes back through `feed`.
    let mut later: VecDeque<Job> = VecDeque::new();
    match barrier {
        Some(Job::SetPictureMode(mut value)) => {
            loop {
                match rx.try_recv() {
                    Ok(Job::SetPictureMode(v)) => value = v,
                    Ok(other) => {
                        later.push_back(other);
                        break;
                    }
                    Err(_) => break,
                }
            }
            flush(programs, pending, monitor, out, status);
            write_picture_mode(programs, value, monitor, out, status);
        }
        Some(job) => later.push_back(job),
        None => {}
    }
    for job in later {
        feed(programs, job, pending, monitor, out, status);
    }
    // A Set that arrived through `later` (queued behind the barrier job)
    // must still go out: the settle it waited for has already passed.
    flush(programs, pending, monitor, out, status);
    disconnected
}

/// The picks right behind a `Job::SetPictureMode`: returns the newest pick, the job that
/// ended the run (kept for `feed`), and `true` when the senders are gone.
fn take_adjacent_picks(rx: &Receiver<Job>, value: u16) -> (u16, VecDeque<Job>, bool) {
    let mut value = value;
    let mut later: VecDeque<Job> = VecDeque::new();
    let disconnected = loop {
        match rx.try_recv() {
            Ok(Job::SetPictureMode(v)) => value = v,
            Ok(other) => {
                later.push_back(other);
                break false;
            }
            Err(TryRecvError::Empty) => break false,
            Err(TryRecvError::Disconnected) => break true,
        }
    };
    (value, later, disconnected)
}

/// Handle everything that is not part of a write burst.
fn feed(
    programs: &Programs,
    job: Job,
    pending: &mut Pending,
    monitor: &mut Option<Monitor>,
    out: &Sender<Event>,
    status: &Arc<Mutex<String>>,
) {
    match job {
        Job::Set { code, value } => pending.push(code, value),
        Job::SetPictureMode(value) => write_picture_mode(programs, value, monitor, out, status),
        Job::Detect => detect(programs, monitor, out, status),
        Job::Refresh => {
            // With no monitor, a refresh *is* a detect: a failed start (monitor asleep
            // at login) must be recoverable without restarting the app.
            match monitor.as_ref() {
                Some(m) => read_all(programs, m, out, status),
                None => detect(programs, monitor, out, status),
            }
        }
        Job::DpmsOff => {
            set_status(status, "screen off (KDE power save; move the mouse to wake)");
            match ddcutil::dpms(programs, "off") {
                Ok(_) => {
                    let _ = out.send(Event::Info("Screen switched off. Move the mouse or press a key to wake it.".into()));
                }
                Err(e) => {
                    let _ = out.send(Event::Info(format!("Screen off failed: {}", e.short())));
                }
            }
        }
    }
}

fn detect(
    programs: &Programs,
    monitor: &mut Option<Monitor>,
    out: &Sender<Event>,
    status: &Arc<Mutex<String>>,
) {
    set_status(status, "looking for the monitor");
    match ddcutil::detect(programs) {
        Ok(m) => {
            // The screen's mode is read once here, off the UI thread, from ddcutil's
            // own connector for this monitor - never another screen's.
            let mode = ddcutil::current_mode(programs, &m.connector);
            *monitor = Some(m.clone());
            let _ = out.send(Event::Detected(Ok((m.clone(), mode))));
            set_status(status, format!("{} on i2c-{}", m.model, m.bus));
            match ddcutil::capabilities(programs, &m.bus) {
                Ok(c) => {
                    let _ = out.send(Event::Caps(c));
                }
                Err(e) => {
                    let _ = out.send(Event::Info(format!("Could not read the monitor\u{2019}s list of features: {}", e.short())));
                }
            }
            read_all(programs, &m, out, status);
        }
        Err(e) => {
            *monitor = None;
            set_status(status, e.short());
            let _ = out.send(Event::Detected(Err(e.short())));
        }
    }
}

fn read_all(
    programs: &Programs,
    monitor: &Monitor,
    out: &Sender<Event>,
    status: &Arc<Mutex<String>>,
) {
    let codes = codes::read_codes();
    match ddcutil::getvcp(programs, &monitor.bus, &codes) {
        Ok(values) => {
            set_status(status, format!("values read ({} codes)", values.len()));
            let _ = out.send(Event::Values(values));
        }
        Err(e) => {
            set_status(status, format!("read failed: {}", e.short()));
            let _ = out.send(Event::Info(format!(
                "The monitor did not answer the last read: {}",
                e.short()
            )));
        }
    }
}

/// How long the engine waits for back-to-back writes to settle before writing: 60 ms
/// of *silence after the newest value*. A slider drag sends one write when it ends, so
/// what this absorbs is a held key repeating or two Applies at clicking pace. This is
/// this app's own choice - LG's OnScreen Control for Windows has no equivalent on the
/// input side, it only ever waits on the bus side (`SETTLE_AFTER_WRITE_MS`).
const SETTLE: Duration = Duration::from_millis(60);

/// The pause after one write before its read-back: 100 ms, the pause LG's OnScreen
/// Control for Windows makes after every write, and 500 ms for a picture mode (below).
/// ddcutil's own dynamic sleep covers the bus timings; this only lets the panel settle
/// before the one read-back.
fn settle_after(code: u8) -> Duration {
    if code == 0x15 {
        // This wait is this app's own choice: the live mode switch settled inside a
        // second and 500 ms is the conservative half of that. What LG's OnScreen
        // Control for Windows actually does:
        // * for `0x15` it only LOGS that a delay was asked for; its long 8-second wait
        //   belongs to codes `0x04`/`0x1E`, never to `0x15`;
        // * it asks for that delay for eleven EDID product codes only (`5BC0 5BBF 7799
        //   779A 7797 7798 9E83 9E84 7787 7788 7789`). This panel is `9E8C`, so LG asks
        //   for no special picture-mode handling here at all;
        // * the number LG really times around a refresh is 500 ms: a timer between the
        //   window's all-values request and the read that answers it. Same size as this
        //   wait, different moment - credited as a coincidence, not as the reason.
        Duration::from_millis(500)
    } else {
        Duration::from_millis(codes::SETTLE_AFTER_WRITE_MS)
    }
}

fn flush(
    programs: &Programs,
    pending: &mut Pending,
    monitor: &mut Option<Monitor>,
    out: &Sender<Event>,
    status: &Arc<Mutex<String>>,
) {
    let batch = pending.take();
    if batch.is_empty() {
        return;
    }
    let Some(monitor) = monitor else {
        for (code, value) in batch {
            set_status(status, "no monitor found; nothing written");
            let _ = out.send(Event::Written {
                code,
                value,
                readback: None,
                reread: false,
                result: Err("no monitor".into()),
            });
        }
        return;
    };
    let mut applied: Vec<String> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
    for (code, value) in batch {
        if let Err(why) = codes::check_write(code) {
            set_status(status, format!("refused {:02X}: {why}", code));
            let _ = out.send(Event::Written {
                code,
                value,
                readback: None,
                reread: false,
                result: Err(why.into()),
            });
            refused.push(format!("{code:02X}"));
            continue;
        }
        let (result, readback) = write_and_read_back(programs, monitor, code, value);
        let _ = out.send(Event::Written {
            code,
            value,
            readback,
            reread: false,
            result: result.clone(),
        });
        match &result {
            Ok(()) => applied.push(format!("{code:02X}={value}")),
            Err(text) => {
                refused.push(format!("{code:02X}"));
                set_status(status, format!("write {:02X} {value}: {text}", code));
            }
        }
    }
    // One final status that reports both halves, so a partly refused batch can never
    // hide its refusals behind an "applied" line. When every write was refused, each
    // code is named the way the Diagnostics CODE column spells it (0x12) with this
    // app's word for it, so the line reads without cross-referencing the table; a
    // mixed batch lists the refused codes as bare hex.
    match (applied.is_empty(), refused.is_empty()) {
        (true, false) => set_status(
            status,
            format!(
                "monitor refused {}",
                refused
                    .iter()
                    .map(|c| {
                        let code = u8::from_str_radix(c, 16).unwrap_or(0);
                        match codes::spec(code).map(|s| s.label) {
                            Some(label) => format!("0x{code:02X} ({label})"),
                            None => format!("0x{code:02X}"),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        (false, true) => set_status(status, format!("applied {}", applied.join(", "))),
        (false, false) => set_status(
            status,
            format!("applied {}; monitor refused {}", applied.join(", "), refused.join(" ")),
        ),
        (true, true) => {}
    }
}

/// One write of `flush`'s batch and its single read-back: the result the user sees, and
/// the number the monitor answered.
fn write_and_read_back(
    programs: &Programs,
    monitor: &Monitor,
    code: u8,
    value: u16,
) -> (Result<(), String>, Option<u16>) {
    // One send, one attempt: ddcutil is asked not to verify (`--noverify`) so its
    // own set/verify cycle cannot double the traffic, and this call cannot be
    // repeated by the app.
    let mut result = ddcutil::setvcp(programs, &monitor.bus, code, value).map_err(|e| e.short());
    let mut readback = None;
    if result.is_ok() {
        thread::sleep(settle_after(code));
        // The app's single read-back: the one check that reaches the user.
        match ddcutil::read_one(programs, &monitor.bus, code) {
            Ok(r) if r.current == Some(value) => {
                readback = r.current;
            }
            Ok(r) => {
                readback = r.current;
                result = Err(match r.current {
                    Some(got) => format!("monitor kept {got}, not {value}"),
                    None => "the monitor didn't answer the check".into(),
                });
            }
            Err(e) => {
                result = Err(format!("write sent, the check-back failed: {}", e.short()));
            }
        }
    }
    (result, readback)
}

/// The only path that writes VCP 0x15. Only the eleven measured mode values are ever
/// sent, and after a switch the engine re-reads every value, because each mode keeps
/// its own settings. The result is Ok ONLY when the check-read confirms the new
/// value - a failed or disagreeing check is reported as a refusal (a disagreeing one
/// carries the panel's own number as `readback`, a failed one `None`), and the value
/// the app SENT is never stored as "the panel's reading" (the UI gate "the current
/// mode is known" then rests only on real reads).
fn write_picture_mode(
    programs: &Programs,
    value: u16,
    monitor: &mut Option<Monitor>,
    out: &Sender<Event>,
    status: &Arc<Mutex<String>>,
) {
    let name = codes::picture_mode_name(value)
        .map(|n| n.to_string())
        .unwrap_or_else(|| format!("Mode {value}"));
    let Some(monitor) = monitor.clone() else {
        let _ = out.send(Event::Written {
            code: 0x15,
            value,
            readback: None,
            reread: false,
            result: Err("no monitor".into()),
        });
        return;
    };
    if !codes::picture_mode_value_ok(value) {
        set_status(status, format!("refused 15={value}: not one of the eleven measured modes"));
        let _ = out.send(Event::Written {
            code: 0x15,
            value,
            readback: None,
            reread: false,
            result: Err("only the eleven measured picture modes can be chosen".into()),
        });
        return;
    }
    // `--permit-unknown-feature` is added by ddcutil::setvcp for 0x15 only: ddcutil
    // refuses to send this code at all without it (measured on this monitor).
    let mut result = ddcutil::setvcp(programs, &monitor.bus, 0x15, value).map_err(|e| e.short());
    // Only wait for the panel to settle after a write that actually went out; a
    // failed setvcp needs no 500 ms.
    let sent = result.is_ok();
    if sent {
        thread::sleep(settle_after(0x15));
    }
    let mut readback = None;
    if sent {
        match ddcutil::read_one(programs, &monitor.bus, 0x15) {
            Ok(r) if r.current == Some(value) => {
                readback = r.current;
            }
            Ok(r) => {
                // A DISAGREEING mode check carries the panel's own number, exactly
                // as `flush` does for every other code. Only a failed read carries
                // none. This is what lets the UI tell the user "the monitor kept its
                // current picture mode".
                // The number never enters `App::values` for 0x15: the UI's error
                // branch stores nothing, and the full re-read below is what updates
                // the mode.
                readback = r.current;
                result = Err(match r.current {
                    Some(got) => format!("monitor kept mode {got}, not {value}"),
                    None => "the monitor did not answer the mode check".into(),
                });
            }
            Err(e) => {
                result = Err(format!("mode sent, the check-back failed: {}", e.short()));
            }
        }
    }
    let _ = out.send(Event::Written {
        code: 0x15,
        value,
        readback,
        reread: true, // both match arms below re-read every code
        result: result.clone(),
    });
    match &result {
        Ok(()) => {
            set_status(status, format!("picture mode -> {name}"));
            // Every mode keeps its own brightness/contrast/...: re-read everything once.
            read_all(programs, &monitor, out, status);
        }
        Err(text) => {
            set_status(status, format!("picture mode {name}: {text}"));
            // The state is least certain exactly when a mode write is unconfirmed:
            // read everything again, whatever the outcome.
            read_all(programs, &monitor, out, status);
        }
    }
}
