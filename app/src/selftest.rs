//! `--self-test <file.json>`: start the app the way a person would, drive it with
//! scripted input, measure from the app's own state whether each part of the loop
//! works, and write the result out.
//!
//! Phase A runs the engine directly against stand-ins; phase B opens a real window
//! over a second stand-in and drives it. Nothing in the self-test touches the real
//! monitor, the user's real config files, or the real autostart entry - the engine
//! gets the stand-in's Programs and the App gets the stand-in folder's store paths.
//! It never touches `io.github.elienop.SoftKnob` either: the user may be running the
//! real app, which owns that name. The single-instance path is exercised on a private
//! name instead (`guard` step). What no in-test probe can cover is KDE's own tray
//! watcher and the icon's appearance, which have to be checked live; the registration
//! with a watcher the check stages on its private bus is covered (`traylate`,
//! `trayslow`).
//!
//! The window steps call the App's own entry points (`drag_begin`/`drag_preview`/
//! `drag_end`, `App::write`, `App::pick_picture_mode`, `App::apply_profile`)
//! directly; they prove the App's bookkeeping, not the pointer-to-widget wiring.
//! Only `gestures` feeds real egui pointer and key events into `row_slider`, and
//! `close` asks the compositor itself to close a real window.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::codes;
use crate::ddcutil::{self, setvcp_args};
use crate::engine::{Engine, Event, Job};
use crate::profiles::{self, Profile, Store};
use crate::standin::StandIn;
use crate::tray;
use crate::ui::{self, App, AppPaths, Page};

#[derive(serde::Serialize)]
struct Step {
    step: &'static str,
    passed: bool,
    detail: String,
}

fn step(name: &'static str, passed: bool, detail: impl Into<String>) -> Step {
    Step {
        step: name,
        passed,
        detail: detail.into(),
    }
}

/// How many steps a complete run holds, `stepcount` included. `stepcount` fails when the
/// run's actual number differs, so a step lost in a merge or an edit reads red, not green.
const EXPECTED_STEPS: usize = 47;

/// Runs every step, writes the report, and answers the names of the steps that went red
/// (empty when all passed). `main` exits non-zero when that list is not empty, so a red run
/// does not look like a green one to a script.
pub fn run(report_path: &std::path::Path) -> Result<Vec<&'static str>, String> {
    let mut steps: Vec<Step> = Vec::new();

    // Every stand-in's whole log is collected, and `never-sent` scans ALL of it, not only
    // the engine phase's.
    let mut logs: Vec<String> = Vec::new();

    // ---- phase A: the engine against stand-ins -----------------------------------
    match StandIn::create() {
        Ok(stand) => {
            steps.extend(engine_steps(&stand));
            steps.extend(files_steps(&stand));
            logs.push(stand.call_log());
        }
        Err(e) => {
            steps.push(step("detect", false, e.clone()));
            steps.push(step("caps", false, e.clone()));
            steps.push(step("read", false, e.clone()));
            steps.push(step("act", false, e));
        }
    }
    // The tuple-of-function-pointer array trips clippy's `type_complexity`; a short alias
    // names it without changing what runs.
    type EngineStep = fn(&StandIn) -> Step;
    let phase_a: [(&str, EngineStep); 6] = [
        ("mode", mode_step),
        ("queue", queue_step),
        ("order", order_step),
        ("moderefuse", mode_refuse_step),
        ("shutdown", shutdown_step),
        ("nopoll", no_poll_step),
    ];
    for (name, f) in phase_a {
        run_on_fresh_standin(name, f, &mut steps, &mut logs);
    }
    steps.push(mask_step());
    steps.push(refresh_step());
    steps.push(guard_step());
    // The command line and the stand-in's own rule, two windowless pins.
    steps.push(flags_step());
    steps.push(standin_gone_step());

    // ---- phase B: the window and profiles against a fresh stand-in ---------------
    match StandIn::create() {
        Ok(stand) => {
            let drawn = window_step(&stand);
            steps.extend(drawn);
            // The window phase's stand-in log is scanned by `never-sent` too, not just the
            // engine phase's.
            logs.push(stand.call_log());
        }
        Err(e) => {
            for name in [
                "move", "lockpause", "lockrule", "applytwice", "profile", "modeback", "hud",
                "lockmark", "lockshift", "fit",
            ] {
                steps.push(step(name, false, e.clone()));
            }
        }
    }

    // The compositor closes a real window, the app runs the release pass `main` runs before
    // parking, and the compositor's own list must lose the window within a second; a
    // reopened window must paint.
    steps.push(close_step());
    run_on_fresh_standin("quit", quit_step, &mut steps, &mut logs);
    // A tray click brings the window to the front - minimised (its frame stalled) and closed
    // to the tray - through the activation token the tray host hands over, with the app's
    // real window and real tray objects.
    match StandIn::create() {
        Ok(stand) => {
            steps.extend(raise_steps(&stand));
            logs.push(stand.call_log());
        }
        Err(e) => {
            steps.push(step("raise", false, e.clone()));
            steps.push(step("raisetray", false, e));
        }
    }
    // A second start hands the launcher's activation token to the running copy, whose window
    // then comes forward as from a tray click - with a real second process.
    run_on_fresh_standin("relaunch", relaunch_step, &mut steps, &mut logs);
    // A start at login, `--hidden`, as a child process running main's own start, while the
    // check's private bus has no tray watcher yet and then one that never answers
    // (`traylate`), or one that is there but slow (`trayslow`). Both compare the child's
    // monitor calls with what one start makes, measured here first.
    let start = start_calls();
    let (traylate, late_log) = tray_late_step(&start);
    steps.push(traylate);
    logs.push(late_log);
    let (trayslow, slow_log) = tray_slow_step(&start);
    steps.push(trayslow);
    logs.push(slow_log);
    // The minimised case of the tray Quit is the watchdog's, and the watchdog ends its
    // process, so this step runs the app as a child process.
    let (quitmin, child_log) = quit_min_step();
    steps.push(quitmin);
    logs.push(child_log);
    // The same child, minimised and then sent the Quit after several short delays - the
    // moments when a frame can see the Quit and still stall.
    let (quitsweep, sweep_log) = quit_sweep_step();
    steps.push(quitsweep);
    logs.push(sweep_log);
    // A click with a token next to the Quit, in both orders, minimised.
    let (quitclick, click_log) = quit_click_step();
    steps.push(quitclick);
    logs.push(click_log);

    // App-level pins, each on its own stand-in.
    let app_steps: [(&str, EngineStep); 7] = [
        ("unsent", unsent_step),
        ("profilerules", profile_rules_step),
        ("autostart", autostart_step),
        ("applyone", apply_one_step),
        ("loginexec", login_exec_step),
        ("oneread", one_read_step),
        ("screenpage", screen_page_step),
    ];
    for (name, f) in app_steps {
        run_on_fresh_standin(name, f, &mut steps, &mut logs);
    }

    // A windowless step that feeds REAL egui pointer/key events into the page and counts
    // the stand-in's writes, plus finds the padlock in the PAINTED shapes.
    run_on_fresh_standin("gestures", gesture_events_step, &mut steps, &mut logs);

    // The "monitor kept its current picture mode" path (engine.rs answers Err with a
    // read-back carrying a DIFFERENT mode) has a step; it drives its own stand-in.
    run_on_fresh_standin("modekept", mode_kept_step, &mut steps, &mut logs);

    // The ALLOW-LIST scan runs LAST, over every stand-in log the process made - engine phase,
    // window phase, the gesture-events step and the mode-kept step.
    steps.extend(never_sent_step(&logs.join("\n")));

    // The number of steps is pinned, so a step lost in a merge or an edit reads RED, not
    // green. The count includes this step. Change it together with the step list, in the
    // same edit.
    let total = steps.len() + 1;
    steps.push(step(
        "stepcount",
        total == EXPECTED_STEPS,
        format!(
            "the run holds {total} steps including this one; the list in selftest.rs expects \
             {EXPECTED_STEPS}. A step that was dropped (or one added without updating the number) \
             fails here."
        ),
    ));

    let text = serde_json::to_string_pretty(&steps).map_err(|e| e.to_string())?;
    let body = format!("{{\"version\": 1, \"steps\": {text}}}\n");
    if let Some(parent) = report_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(report_path, &body).map_err(|e| format!("{}: {e}", report_path.display()))?;
    println!("{body}");
    Ok(steps.iter().filter(|s| !s.passed).map(|s| s.step).collect())
}

/// Runs one step on a fresh stand-in and keeps that stand-in's call log for `never-sent`; a
/// stand-in that cannot be made turns the step `name` red with the reason.
fn run_on_fresh_standin(
    name: &'static str,
    f: fn(&StandIn) -> Step,
    steps: &mut Vec<Step>,
    logs: &mut Vec<String>,
) {
    match StandIn::create() {
        Ok(stand) => {
            steps.push(f(&stand));
            logs.push(stand.call_log());
        }
        Err(e) => steps.push(step(name, false, e)),
    }
}

/// A test toggle is either verifiably IN EFFECT or the step says so loudly. An ignored write
/// error (`let _ = fs::write(...)`) would let a probe run with its pause silently off while
/// its report still said the reads were paused one second each.
fn set_toggle(stand: &StandIn, name: &str) -> Result<(), String> {
    std::fs::write(stand.dir().join("state").join(name), "")
        .map_err(|e| format!("toggle {name} could not be written: {e}"))
}

fn clear_toggle(stand: &StandIn, name: &str) -> Result<(), String> {
    let path = stand.dir().join("state").join(name);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("toggle {name} could not be cleared: {e}"))?;
    }
    Ok(())
}

/// Wording for a step's report about its `pause` toggle. A failed toggle fails the step, so
/// this sentence uses the same condition as the pass test: a green line never reads "the
/// pause toggle write itself failed".
fn pause_note(toggle_err: &str) -> String {
    if toggle_err.is_empty() {
        "the pause toggle was written, so every stand-in read AND write sleeps one second"
            .to_string()
    } else {
        format!("THE PAUSE TOGGLE WRITE FAILED ({toggle_err}) - the probe ran WITHOUT the pause")
    }
}

/// Count CALL lines only: the stand-in logs a "#done <ms>: <args>" echo when a call ENDS;
/// every "exactly once" count must skip those echoes.
fn calls_containing(log: &str, needle: &str) -> usize {
    log.lines()
        .filter(|l| l.contains(needle) && !l.starts_with("#done"))
        .count()
}


fn wait_event(engine: &Engine, timeout: Duration, want: impl Fn(&Event) -> bool) -> Option<Event> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match engine.events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => {
                if want(&event) {
                    return Some(event);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
    None
}

// ------------------------------------------------------------------ phase A

/// The list-register decoding, measured on this panel 2026-12-17 20:15: the mask is the
/// CURRENT reply field, the maximum field is LG's 0xFFFF placeholder and is never read as a
/// mask, and a current of 0 is an empty list. The table rule follows the one in LG's
/// OnScreen Control for Windows, and the parser keeps its rule that "current 0 *and*
/// maximum 0 is a refusal, not a value". An unexpected reply length sets `error`, never
/// panics.
fn mask_step() -> Step {
    let mut detail = String::new();
    mask_decode_misses(&mut detail);
    mask_parser_misses(&mut detail);
    // Security invariant: no decode result feeds the mode list. The clickable eleven come
    // from PICTURE_MODE_GROUPS; nothing here may add to them, remove one, or gate a click.
    // The mode list code path never calls any of these functions (ui.rs's nav_panel reads
    // no register), pinned by the `hud` step drawing all eleven without any mark.
    step(
        "masks",
        detail.is_empty(),
        if detail.is_empty() {
            "the table rule on the measured CURRENT-field masks: \
             4D/8002 -> 01 0F, 4E/400C -> 12 13 1E, 4F/1B82 -> 21 27 28 29 2B 2C, 45/0000 -> \
             empty list, F4/0006 -> 01 02; the xff xff maximum is never a mask; 0/0 reads \
             become 'not supported'; a three-number reply is an error, not a \
             panic".into()
        } else {
            detail
        },
    )
}

/// `masks`, the decode half: the table rule on each measured mask, and which reply field
/// becomes the mask. Each miss is added to `detail`.
fn mask_decode_misses(detail: &mut String) {
    // Table-rule cases (base + bit), one per table this app decodes, each mask
    // taken from the CURRENT field of the measured reply.
    let cases: [(u8, u16, &[u16]); 5] = [
        (0x4D, 0x8002, &[0x01, 0x0F]),
        (0x4E, 0x400C, &[0x12, 0x13, 0x1E]),
        (0x4F, 0x1B82, &[0x21, 0x27, 0x28, 0x29, 0x2B, 0x2C]),
        (0x45, 0x0000, &[]),
        (0xF4, 0x0006, &[0x01, 0x02]),
    ];
    for (code, mask, want) in cases {
        let got = codes::bitmask_options(code, mask);
        if got.as_deref() != Some(want) {
            detail.push_str(&format!("{code:02X}/{mask:04X}: {got:?} != {want:?}; "));
        }
    }
    // The field pick: the current field, whatever the maximum says. The panel's xff xff
    // placeholder must never reach the decode as a mask.
    if codes::bitmask_current(Some(0x8002)) != Some(0x8002) {
        detail.push_str("current field not used; ");
    }
    if codes::bitmask_current(Some(0)) != Some(0) {
        detail.push_str("current 0 is not an empty list; ");
    }
    if codes::bitmask_current(None).is_some() {
        detail.push_str("no reading became a mask; ");
    }
}

/// `masks`, the parser half: the real 0x45 reply, the 0/0 refusal and a reply with one
/// number too few. Each miss is added to `detail`.
fn mask_parser_misses(detail: &mut String) {
    // The real 0x45 line decodes to an EMPTY list, not sixteen options (reading the maximum
    // 0xFFFF as the mask would claim "16 options").
    let parsed = ddcutil::parse_terse_getvcp("VCP 45 CNC xff xff x00 x00\n");
    match parsed.get(&0x45) {
        Some(r) if r.current == Some(0) && r.max == Some(0xFFFF) => {
            let opts = codes::bitmask_options(0x45, codes::bitmask_current(r.current).unwrap());
            if opts.as_deref() != Some(&[] as &[u16]) {
                detail.push_str("0x45 real reply decoded as options; ");
            }
        }
        other => detail.push_str(&format!("0x45 real reply parsed wrong: {other:?}; ")),
    }
    // The 0/0 refusal rule (an all-zero reply is "the panel does not know this
    // code", not an empty list): both fields zero is an error, current 0 with a
    // real maximum is a value.
    let parsed = ddcutil::parse_terse_getvcp("VCP 4D CNC x00 x00 x00 x00\n");
    match parsed.get(&0x4D) {
        Some(r) if r.error.as_deref() == Some("not supported") && r.current.is_none() => {}
        other => detail.push_str(&format!("0/0 not refused: {other:?}; ")),
    }
    // A three-number line must be reported, not indexed past the end.
    let odd = ddcutil::parse_terse_getvcp("VCP 73 T x01 x02 x03\n");
    match odd.get(&0x73) {
        Some(r) if r.error.is_some() && r.current.is_none() => {}
        other => detail.push_str(&format!("three-number reply not handled: {other:?}; ")),
    }
}

/// The read list is tied to `LG_REFRESH_CODES`, the codes LG's OnScreen Control for Windows
/// reads when it builds its status of the monitor. This step
/// fails if this build stops reading any of those codes (apart from the ones this panel
/// refuses, which are in `NOT_POLLED`), starts reading the service codes LG reaches only on
/// two flagged models, or lets LG's failure marker 1001 be read as "not available in this
/// mode".
fn refresh_step() -> Step {
    // This step keeps ONLY what a change to this app can break. It does not compare
    // compile-time constants with themselves, and it does not claim that this build polls
    // every code on LG's own list: this panel REFUSES 0x2E (and 0xF0, 0xAA), so those reads
    // are dropped. Everything here fails if an edit to the poll list, the write policy, or
    // `reads_as_not_available` regresses.
    let mut detail = String::new();
    let polled = codes::read_codes();

    refresh_forbidden_misses(&polled, &mut detail);
    refresh_never_read_misses(&polled, &mut detail);
    // 4. 0xF9 (Black Stabilizer) is a read-only row that fails check_write.
    match codes::spec(0xF9) {
        Some(s) if s.access == codes::Access::Read => {}
        Some(_) => detail.push_str("0xF9 is writable here; "),
        None => detail.push_str("0xF9 has no row; "),
    }
    if codes::check_write(0xF9).is_ok() {
        detail.push_str("0xF9 passed check_write; ");
    }
    // 5. LG's read-fail marker 1001 is never read as "not available in this mode"
    //    (the test keys on 0xFF). Regression-prone if reads_as_not_available changes.
    for code in [0x10u8, 0x12, 0x62, 0xF9] {
        if codes::reads_as_not_available(code, 1001) {
            detail.push_str(&format!("{code:02X} 1001 read as not-available; "));
        }
    }
    // 6. The input source (0x60) is never read - its control is removed, this panel
    //    misreads it, and LG's own program never reads it. A poll of it would be a
    //    reading the app could show as a fact.
    if polled.contains(&0x60) {
        detail.push_str("60 (input source) polled; ");
    }
    step(
        "lgrefresh",
        detail.is_empty(),
        if detail.is_empty() {
            format!(
                "this build's {}-code poll carries no forbidden code, no E-service code and \
                 no repeat; the three codes the read-only probe saw refused (2E, F0, AA: ERR in \
                 ~225 ms each) are all in NOT_POLLED and none is polled; every other code on \
                 LG's own status list is polled; 0xF9 is a read-only row that fails \
                 check_write; 1001 is never read as 'not available'; and the input source \
                 (0x60) is not polled. Each of these fails if the poll list, the \
                 never-read list, the write policy, or reads_as_not_available regresses.",
                polled.len()
            )
        } else {
            detail
        },
    )
}

/// `lgrefresh` checks 1 and 2: the poll list carries no forbidden code, no E-service code and
/// no code twice. Each miss is added to `detail`.
fn refresh_forbidden_misses(polled: &[u8], detail: &mut String) {
    // 1. No forbidden code and no E-service code is ever polled.
    for code in codes::FORBIDDEN_ALWAYS {
        if polled.contains(code) {
            detail.push_str(&format!("forbidden {code:02X} polled; "));
        }
    }
    for code in 0xE0u8..=0xEB {
        if polled.contains(&code) {
            detail.push_str(&format!("{code:02X} polled; "));
        }
    }
    // 2. The poll list repeats nothing.
    if polled.len() != polled.iter().collect::<HashSet<_>>().len() {
        detail.push_str("poll list repeats a code; ");
    }
}

/// `lgrefresh` checks 3 and 3b: the never-read list, both ways - the codes the panel refuses
/// are on it and never polled, and every other code LG refreshes is polled. Each miss is
/// added to `detail`.
fn refresh_never_read_misses(polled: &[u8], detail: &mut String) {
    // 3. The codes this panel refuses are never read. The list below is the read-only
    //    probe's own (2E, F0 and AA answer ERR), held here independently of
    //    `codes::NOT_POLLED`, so a code that drops out of NOT_POLLED and comes back as a
    //    polled row turns this red, and so does `read_codes` forgetting to skip
    //    NOT_POLLED.
    const PROBE_REFUSED: [u8; 3] = [0x2E, 0xF0, 0xAA];
    for code in PROBE_REFUSED {
        if polled.contains(&code) {
            detail.push_str(&format!("{code:02X} polled again; "));
        }
        if !codes::NOT_POLLED.contains(&code) {
            detail.push_str(&format!("{code:02X} not in NOT_POLLED; "));
        }
    }
    for code in codes::NOT_POLLED {
        if polled.contains(code) {
            detail.push_str(&format!("NOT_POLLED {code:02X} polled; "));
        }
    }
    // 3b. But every OTHER code LG's program refreshes is still polled here: a dropped live
    //     row is what this direction of the check is for. The exceptions are the one
    //     never-read list, NOT_POLLED - no second exception lives in this test.
    for code in codes::LG_REFRESH_CODES {
        if !codes::NOT_POLLED.contains(code) && !polled.contains(code) {
            detail.push_str(&format!("{code:02X} not polled; "));
        }
    }
}

/// The profile store's load path: an unparseable file AND a file that cannot be read (one
/// non-UTF-8 byte gives `InvalidData`) are both moved aside, never reported as "no profiles"
/// and later overwritten.
fn files_steps(stand: &StandIn) -> Vec<Step> {
    let dir = stand.dir();

    // Case 1: not JSON at all.
    let path_a = dir.join("profiles-a.json");
    let garbage = "{ this is not json ".to_string();
    if let Err(e) = std::fs::write(&path_a, &garbage) {
        return vec![step("profiles-file", false, e.to_string())];
    }
    let (store, note_a) = profiles::load_from(&path_a);
    let bad_a = dir.join("profiles-a.json.bad");
    let moved_a =
        bad_a.exists() && std::fs::read_to_string(&bad_a).map(|t| t == garbage).unwrap_or(false);

    // Case 2: one Latin-1 byte (`read_to_string` answers InvalidData; treating every read
    // error as "no file" would let the next save overwrite it).
    let path_b = dir.join("profiles-b.json");
    let raw: Vec<u8> = b"{\"profiles\":[{\"name\":\"Caf\xE9\",\"values\":{}}]}".to_vec();
    if let Err(e) = std::fs::write(&path_b, &raw) {
        return vec![step("profiles-file", false, e.to_string())];
    }
    let (_, note_b) = profiles::load_from(&path_b);
    let bad_b = dir.join("profiles-b.json.bad");
    let moved_b = bad_b.exists() && std::fs::read(&bad_b).map(|t| t == raw).unwrap_or(false);
    // And the original is gone from its old name (nothing can overwrite it):
    let original_b_gone = !path_b.exists();

    // The next save is atomic (temp file + rename).
    let saved = profiles::save_to(&store, &path_a);
    let valid_after = std::fs::read_to_string(&path_a)
        .map(|t| serde_json::from_str::<Store>(&t).is_ok())
        .unwrap_or(false);
    let tmp_left = dir.join("profiles-a.json.tmp").exists();

    vec![step(
        "profiles-file",
        note_a.is_some()
            && moved_a
            && note_b.is_some()
            && moved_b
            && original_b_gone
            && saved.is_ok()
            && valid_after
            && !tmp_left,
        format!(
            "unparseable profiles.json: reported and renamed to .bad with its contents kept: \
             {moved_a}; a file with one non-UTF-8 byte is moved aside the same way \
             ({moved_b}) and never reported as 'no profiles'; its old name is free \
             ({original_b_gone}); the next save wrote a fresh valid file through a temp file \
             ({})",
            saved.is_ok()
        ),
    )]
}

fn engine_steps(stand: &StandIn) -> Vec<Step> {
    let programs = stand.programs.clone();
    let engine = Engine::start(programs.clone());
    engine.send(Job::Detect);
    // One engine, four steps in the order its answers come: the detect, the capabilities, the
    // first read, then the writes (`act` ends the engine). A vec! runs its items left to right.
    vec![detect_step(&engine), caps_step(&engine), read_step(&engine), act_step(engine, stand)]
}

/// `detect`, on `engine_steps`' engine: the LG found by one detect, with KDE's mode for its
/// connector.
fn detect_step(engine: &Engine) -> Step {
    // detect: find the LG even though the stand-in prints an `Invalid display`
    // section after it, and carry KDE's mode for THIS connector.
    let (monitor_ok, mode_ok, mode_text) = match wait_event(engine, Duration::from_millis(3000), |e| {
        matches!(e, Event::Detected(_))
    }) {
        Some(Event::Detected(Ok((m, mode)))) => (
            m.bus == "99"
                && m.mfg == "GSM"
                && m.product == 0x9E8C
                && m.connector == "card1-HDMI-A-1",
            mode.as_deref() == Some("3440 × 1440 @ 240 Hz"),
            mode.unwrap_or_else(|| "<none>".into()),
        ),
        _ => (false, false, "<no event>".into()),
    };
    step(
        "detect",
        monitor_ok && mode_ok,
        format!(
            "detect found the LG (bus 99, GSM/0x9E8C, connector card1-HDMI-A-1) even with an \
             Invalid display section printed after it: {monitor_ok}; the mode \"{mode_text}\" was \
             read once on the engine thread at detect time, from this connector only: {mode_ok}"
        ),
    )
}

/// `caps`, on `engine_steps`' engine: the capability names, read once after the detect.
fn caps_step(engine: &Engine) -> Step {
    // caps: names parsed correctly.
    let caps_ok = match wait_event(engine, Duration::from_millis(3000), |e| {
        matches!(e, Event::Caps(_))
    }) {
        Some(Event::Caps(caps)) => {
            caps.get(&0xC0).map(|c| c.name == "Display usage time") == Some(true)
                && caps
                    .get(&0x14)
                    .map(|c| c.values.iter().any(|(v, n)| *v == 0x05 && n == "6500 K"))
                    == Some(true)
        }
        _ => false,
    };
    step(
        "caps",
        caps_ok,
        format!(
            "capability names read correctly (C0 is \"Display usage time\", not \
             \"0 (Display usage time)\"; the colour-preset values carry their names): {caps_ok}"
        ),
    )
}

/// `read`, on `engine_steps`' engine: the first batched read, compared with the live panel's
/// values.
fn read_step(engine: &Engine) -> Step {
    // read: the batched values arrive and look like the live panel - including the
    // mode-list registers answered BYTE FOR BYTE as measured at 20:15 (2026-12-17): mask in
    // CURRENT, xff xff maximum.
    let (read_ok, _brightness_before) = match wait_event(engine, Duration::from_millis(3000), |e| {
        matches!(e, Event::Values(_))
    }) {
        Some(Event::Values(v)) => {
            let cur = |c: u8| v.get(&c).and_then(|r| r.current);
            let max = |c: u8| v.get(&c).and_then(|r| r.max);
            let values_ok = cur(0x10) == Some(100)
                && cur(0x12) == Some(70)
                && cur(0x15) == Some(0x13);
            // The measured replies.
            let lists_ok = cur(0x4D) == Some(0x8002)
                && max(0x4D) == Some(0xFFFF)
                && cur(0x4E) == Some(0x400C)
                && cur(0x4F) == Some(0x1B82)
                && cur(0x45) == Some(0x0000)
                && cur(0xF4) == Some(0x0006);
            // And the invariant: these decoded numbers are NOT the eleven modes.
            // Gamer 1 (0x2D), Gamer 2 (0x2E), RTS (0x1F), Vivid (0x31) and Color
            // Weakness (0x06) are proven on the menu and absent from the union -
            // pinning that here so a future reply cannot become the mode list.
            let mut union: Vec<u16> = Vec::new();
            for c in [0x4Du8, 0x4E, 0x4F] {
                if let Some(mask) = cur(c) {
                    union.extend(codes::bitmask_options(c, mask).unwrap_or_default());
                }
            }
            let mismatch_ok = [0x2Du16, 0x2E, 0x1F, 0x31, 0x06]
                .iter()
                .all(|m| !union.contains(m));
            (values_ok && lists_ok && mismatch_ok, cur(0x10))
        }
        _ => (false, None),
    };
    step(
        "read",
        read_ok,
        format!(
            "one batched --terse getvcp answered the live values: brightness 100 (max 100), \
             contrast 70, picture mode 0x13 (Calibration 2), and the mode-list registers the \
             way the panel answered them at 20:15 (4D current 0x8002 / max 0xFFFF, 4E 0x400C, \
             4F 0x1B82, 45 0x0000, F4 0x0006). Five of the eleven walked modes are outside \
             those registers - proof the registers are not the mode list: {read_ok}"
        ),
    )
}

/// `act`, on `engine_steps`' engine, which it ends: the forbidden codes refused before the bus,
/// and a kept value sent once and reported with the monitor's number.
fn act_step(engine: Engine, stand: &StandIn) -> Step {
    // act: codes the app must never send are refused before anything touches the
    // bus - including 0x15 through the ordinary path (the mode-pick path is
    // `mode`) and 0x60 (the input source: the control is removed, and
    // a `Set` of it handed to the engine is refused like any other unapproved code).
    // (The drag steps live in phase B, through the App.)
    let forbidden: [u8; 10] = [0x04, 0x06, 0x08, 0x0A, 0xD6, 0xE6, 0xF7, 0xF9, 0x15, 0x60];
    for code in forbidden {
        engine.send(Job::Set { code, value: 1 });
    }
    let mut refused: HashSet<u8> = HashSet::new();
    let refuse_deadline = Instant::now() + Duration::from_millis(4000);
    while refused.len() < forbidden.len() && Instant::now() < refuse_deadline {
        if let Some(Event::Written {
            code, readback, result, ..
        }) = wait_event(&engine, Duration::from_millis(200), |e| matches!(e, Event::Written { .. }))
        {
            // "refused before the bus" is proven by NO read-back AND the write policy's own
            // reason, never by `is_err` alone. An `is_err` that carried a read-back would be
            // a write that REACHED the panel and was kept, not a refusal. Checking only
            // `is_err() && readback.is_none()` would let a missing `check_write` count the
            // SENT writes as refused too (their "no monitor" answers carry no read-back
            // either), so the reason is compared with `codes::check_write`'s own text. The
            // zero-`setvcp`-line check below is the other half.
            let policy_reason = codes::check_write(code).err().map(String::from);
            if readback.is_none() && policy_reason.is_some() && result.err() == policy_reason {
                refused.insert(code);
            }
        }
    }
    let act_refused_ok = forbidden.iter().all(|c| refused.contains(c));

    // locked + no retry: the stand-in keeps 70 against a write of 80; the app sends
    // the write exactly once and the single read-back reports the refusal with the
    // monitor's number. (The window steps assert the user-facing rule - a kept
    // before-value locks a DRAG too, and a moved value never does - see `lockrule`.)
    engine.send(Job::Set { code: 0x12, value: 80 });
    let lock_ok = matches!(
        wait_event(&engine, Duration::from_millis(4000), |e| {
            matches!(e, Event::Written { code: 0x12, .. })
        }),
        Some(Event::Written {
            value: 80,
            readback: Some(70),
            result: Err(_),
            ..
        })
    );
    drop(engine); // the worker sees the stop flag; the stand-in stays alive below

    let log = stand.call_log();
    let lines_12 = calls_containing(&log, "setvcp 12 ");
    // Not one forbidden code reached the bus. Each `setvcp` argument is the code
    // in UPPER-case hex (setvcp_args), so grep the code with a trailing space.
    let sent_forbidden: Vec<String> = forbidden
        .iter()
        .filter(|c| calls_containing(&log, &format!("setvcp {:02X} ", c)) > 0)
        .map(|c| format!("{c:02X}"))
        .collect();
    let no_forbidden_on_bus = sent_forbidden.is_empty();
    step(
        "act",
        act_refused_ok && no_forbidden_on_bus && lock_ok && lines_12 == 1,
        format!(
            "{} of 10 forbidden codes (04 06 08 0A D6 E6 F7 F9, 15 through the ordinary path, and \
             60 - the input source, whose control is removed) refused before the bus, each with NO \
             read-back and the write-policy reason \
             ({act_refused_ok}); and ZERO `setvcp` lines exist for any of them in the log \
             (offending: {}) - that is what proves the refusal happened before the bus, not a \
             `result.is_err()` that could hide a write the panel kept. A value \
             the panel keeps (contrast 80 -> stayed 70) went out exactly ONCE - {lines_12} \
             setvcp line for 12, so no retry and ddcutil verify was asked off - and the single \
             read-back reported it as refused with the monitor's number: {lock_ok}",
            forbidden.iter().filter(|c| refused.contains(c)).count(),
            if sent_forbidden.is_empty() { "none".into() } else { sent_forbidden.join(", ") },
        ),
    )
}

fn mode_step(stand: &StandIn) -> Step {
    // The picture-mode path, on a fresh stand-in so its log is clean.
    let programs = stand.programs.clone();
    let engine = Engine::start(programs.clone());
    engine.send(Job::Detect);
    let detected =
        wait_event(&engine, Duration::from_millis(3000), |e| {
            matches!(e, Event::Detected(_))
        })
        .is_some();
    let _ = wait_event(&engine, Duration::from_millis(3000), |e| {
        matches!(e, Event::Values(_))
    });
    // An ordinary Set must never write 0x15, even with a valid mode value:
    engine.send(Job::Set { code: 0x15, value: 45 });
    let ordinary_refused = matches!(
        wait_event(&engine, Duration::from_millis(2000), |e| {
            matches!(e, Event::Written { code: 0x15, .. })
        }),
        Some(Event::Written { result: Err(_), .. })
    );
    // The mode-pick path does:
    engine.send(Job::SetPictureMode(45)); // 45 = 0x2D = Gamer 1
    let mode_written = matches!(
        wait_event(&engine, Duration::from_millis(4000), |e| {
            matches!(e, Event::Written { code: 0x15, .. })
        }),
        Some(Event::Written {
            value: 45,
            readback: Some(45),
            result: Ok(()),
            ..
        })
    );
    let mode_reread = match wait_event(&engine, Duration::from_millis(4000), |e| {
        matches!(e, Event::Values(_))
    }) {
        Some(Event::Values(v)) => v.get(&0x15).and_then(|r| r.current) == Some(45),
        _ => false,
    };
    // And a value it was never told: outside the eleven is refused before the bus.
    engine.send(Job::SetPictureMode(99)); // not one of the eleven
    let bogus_refused = matches!(
        wait_event(&engine, Duration::from_millis(2000), |e| {
            matches!(e, Event::Written { code: 0x15, .. })
        }),
        Some(Event::Written { result: Err(_), .. })
    );
    drop(engine);
    let log = stand.call_log();
    let mode_lines: Vec<String> = log
        .lines()
        .filter(|l| l.contains("setvcp 15 ") && !l.starts_with("#done"))
        .map(|l| l.to_string())
        .collect();
    let want_mode = setvcp_args("99", 0x15, 45).join(" ");
    let permit_lines = calls_containing(&log, "--permit-unknown-feature");
    step(
        "mode",
        detected
            && ordinary_refused
            && mode_written
            && mode_reread
            && bogus_refused
            && mode_lines.len() == 1
            && mode_lines.first().map(String::as_str) == Some(want_mode.as_str())
            && permit_lines == 1,
        format!(
            "0x15 through the ordinary path: refused, nothing reached the bus ({ordinary_refused}); \
             through the mode-pick path: exactly one `{want_mode}` line ({} found) - the only line \
             in the whole log carrying --permit-unknown-feature ({permit_lines}); the monitor \
             confirmed mode 45: {mode_written}; every value was re-read afterwards and shows 45: \
             {mode_reread}; a value outside the eleven refused before the bus: {bogus_refused}",
            mode_lines.len()
        ),
    )
}

/// The "monitor kept its CURRENT picture mode" path (engine.rs `write_picture_mode`: the
/// write is sent, the check-back answers a mode that differs, so the engine reports Err WITH
/// the panel's number in `readback`) needs a stand-in that answers a different mode, or the
/// arm and the UI notice never run. This step drives exactly that: the `15.keepmode` toggle
/// lets the mode write succeed but leaves the panel reading its old mode 0x13, so the
/// engine's Written event for 0x15 carries readback Some(0x13) with an Err. Reach it and the
/// arm is proven live; break the disagreement-carrying-read-back line and it goes red.
fn mode_kept_step(stand: &StandIn) -> Step {
    let programs = stand.programs.clone();
    let engine = Engine::start(programs.clone());
    // The toggle must really be in effect (set_toggle is honest, not `let _ =`).
    let toggle_ok = set_toggle(stand, "15.keepmode").is_ok();
    engine.send(Job::Detect);
    let _ = wait_event(&engine, Duration::from_millis(3000), |e| {
        matches!(e, Event::Detected(_))
    });
    let base = wait_event(&engine, Duration::from_millis(3000), |e| {
        matches!(e, Event::Values(_))
    });
    let at_13 = matches!(&base, Some(Event::Values(v)) if v.get(&0x15).and_then(|r| r.current) == Some(0x13));
    engine.send(Job::SetPictureMode(45)); // ask for Gamer 1 (0x2D)
    let kept = matches!(
        wait_event(&engine, Duration::from_millis(4000), |e| matches!(
            e,
            Event::Written { code: 0x15, .. }
        )),
        Some(Event::Written {
            value: 45,
            readback: Some(0x13),
            result: Err(_),
            ..
        })
    );
    // The write DID go out (one setvcp 15 45 line) - it is the read-back that disagreed.
    drop(engine);
    let log = stand.call_log();
    let sent_15 = calls_containing(&log, "setvcp 15 45");
    let read_15 = calls_containing(&log, "getvcp") > 0 || log.contains("15");

    // The App's half. The same answer reaches an App through the mode list's own path
    // (`pick_picture_mode`), and the sentence the user reads must be the one ui.rs gives
    // this case.
    let mut app = standin_app(stand);
    app.detect_now();
    let read = pump(&mut app, Duration::from_secs(6), |a| a.reading(0x15) == Some(0x13));
    app.pick_picture_mode(0x2D);
    let answered = pump(&mut app, Duration::from_secs(6), |a| !a.desired.contains_key(&0x15));
    let ui_notice = app.notice.clone();
    let ui_ok = read
        && answered
        && ui_notice.as_deref() == Some("The monitor kept its current picture mode.");
    step(
        "modekept",
        toggle_ok && at_13 && kept && sent_15 == 1 && read_15 && ui_ok,
        format!(
            "with the mode write accepted but the panel answering its OLD mode (stand-in \
             toggle `15.keepmode`, written: {toggle_ok}). Engine half: the Written for 0x15 \
             carries the panel's number (readback Some(0x13)) and an Err: base mode 0x13 \
             {at_13}, disagreeing read-back reported {kept}, one `setvcp 15 45` line sent \
             ({sent_15}), check-read made: {read_15}. App half: an App on the same \
             stand-in read 0x13 ({read}), picked Gamer 1 through the mode list, the answer \
             arrived ({answered}) and the notice is {ui_notice:?} - must be 'The monitor kept \
             its current picture mode.'"
        ),
    )
}

/// An App on a stand-in, the way the windowless steps build one: its own engine, the
/// stand-in folder's store and login-entry paths.
fn standin_app(stand: &StandIn) -> App {
    let engine = Engine::start(stand.programs.clone());
    let paths = AppPaths {
        profiles: stand.dir().join("profiles.json"),
        autostart: stand.dir().join("io.github.elienop.SoftKnob.desktop"),
    };
    App::new(
        engine,
        Arc::new(Mutex::new(std::collections::VecDeque::<tray::TrayCmd>::new())),
        paths,
    )
}

/// Pump the App's engine answers (what `App::update` does first every frame) until
/// `done` holds or `timeout` passes; answers whether `done` held.
fn pump(app: &mut App, timeout: Duration, done: impl Fn(&App) -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        app.drain_events();
        if done(app) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Queue a re-read behind everything the App has sent and wait for its values: the
/// engine takes jobs in order, so once they arrive every earlier write is in the log.
fn pump_barrier(app: &mut App) -> bool {
    let mark = app.last_update;
    app.engine.send(Job::Refresh);
    pump(app, Duration::from_secs(6), |a| a.last_update != mark)
}

/// Lines of the call log that END with `tail` exactly (`setvcp 14 1` must not count
/// `setvcp 14 100`), CALL lines only.
fn calls_ending(log: &str, tail: &str) -> usize {
    log.lines()
        .filter(|l| !l.starts_with("#done") && l.trim_end().ends_with(tail))
        .count()
}

/// The command line is pinned through its pure functions - what `main` calls first. An
/// argument the app does not know is refused (it must never start the real app), the known
/// ones pass, a flag whose value is missing is not given the next flag as its value, and a
/// `--poke` script is checked in full (a bad word, a bad number, a label that names no
/// slider).
fn flags_step() -> Step {
    let args = |v: &[&str]| -> Vec<String> {
        std::iter::once("softknob").chain(v.iter().copied()).map(String::from).collect()
    };
    let refused: [&[&str]; 14] = [
        &["--selftest", "x.json"],
        &["--poke=tab:1"],
        &["--foo"],
        &["stray"],
        &["--screenshot", "a.png", "stray"],
        &["--self-test", "a.json", "--lockdemoo"],
        &["--hidden", "--Hidden"],
        // The quit child's flag exists only on a line that also holds --self-test
        // (before or after it).
        &["--quit-child"],
        &["--hidden", "--quit-child"],
        &["--screenshot", "a.png", "--quit-child"],
        // The relaunch child's flag, the same rule.
        &["--relaunch-child"],
        &["--hidden", "--relaunch-child"],
        // The hidden child's flag, the same rule.
        &["--hidden-child"],
        &["--hidden", "--hidden-child"],
    ];
    let accepted: [&[&str]; 11] = [
        &[],
        &["--hidden"],
        &["--help"],
        &["-h"],
        &["--self-test", "c.json"],
        &["--self-test", "folder", "--quit-child"],
        &["--self-test", "io.github.elienop.SoftKnob.SelfTest.Relaunch.X1", "--relaunch-child"],
        &["--self-test", "folder", "--hidden-child"],
        &[
            "--screenshot", "a.png", "--lockdemo", "--poke", "drag:Contrast", "--start-page",
            "diagnostics", "--window", "1600x900",
        ],
        &["--screenshot", "--poke", "tab:2"], // value missing: refused later, by its own check
        &["--start-page"],
    ];
    let refused_bad: Vec<String> = refused
        .iter()
        .filter(|a| crate::check_args(&args(a)).is_ok())
        .map(|a| a.join(" "))
        .collect();
    let accepted_bad: Vec<String> = accepted
        .iter()
        .filter(|a| crate::check_args(&args(a)).is_err())
        .map(|a| a.join(" "))
        .collect();
    // The next flag is not a file name.
    let no_name = crate::value_of(&args(&["--screenshot", "--poke", "tab:2"]), "--screenshot").is_none();
    let with_name = crate::value_of(&args(&["--screenshot", "a.png"]), "--screenshot")
        == Some(std::path::PathBuf::from("a.png"));
    let self_test_no_name = crate::value_of(&args(&["--self-test", "--hidden"]), "--self-test").is_none();
    // The script, in full.
    let good = ["tab:2", "tabopen:3", "scroll:4", "drag:Contrast", "hold:Brightness"];
    let bad = [
        "zzz:1", "tab:x", "tab", "scroll:-1", "drag:Nope", "hold:Brigthness", "drag:", "drag:Colour temperature",
    ];
    let good_bad: Vec<&str> = good.iter().copied().filter(|t| ui::Poke::parse(t).is_none()).collect();
    let bad_bad: Vec<&str> = bad.iter().copied().filter(|t| ui::Poke::parse(t).is_some()).collect();
    let ok = refused_bad.is_empty()
        && accepted_bad.is_empty()
        && no_name
        && with_name
        && self_test_no_name
        && good_bad.is_empty()
        && bad_bad.is_empty();
    step(
        "flags",
        ok,
        format!(
            "check_args (what `main` runs before anything exists) refused all {} unknown \
             spellings (accepted by mistake: {refused_bad:?}) and let all {} known command lines \
             through (refused by mistake: {accepted_bad:?}); `--screenshot` followed by another \
             flag has no file name -> {no_name} (and a real name is taken -> {with_name}); \
             `--self-test --hidden` has no file name -> {self_test_no_name}; the poke scripts \
             {good:?} parse (failed: {good_bad:?}) and {bad:?} do not (parsed by mistake: \
             {bad_bad:?}). Red if an unknown flag can fall through to the real app.",
            refused.len(),
            accepted.len(),
        ),
    )
}

/// A stand-in call that finds its own `state/` folder gone stops with exit 70 and brings
/// nothing back - it must not recreate the folder (`mkdir -p` once did) and must not log.
/// Through the app's own launcher (`ddcutil::detect` runs the fake exactly as the real
/// program is run).
fn standin_gone_step() -> Step {
    let stand = match StandIn::create() {
        Ok(s) => s,
        Err(e) => return step("standin70", false, e),
    };
    let state = stand.dir().join("state");
    let removed = std::fs::remove_dir(&state).is_ok();
    let result = ddcutil::detect(&stand.programs);
    let code = match &result {
        Err(ddcutil::Error::Exit { code, .. }) => Some(*code),
        _ => None,
    };
    let state_back = state.exists();
    let log_made = stand.dir().join("calls.log").exists();
    step(
        "standin70",
        removed && code == Some(70) && !state_back && !log_made,
        format!(
            "with the stand-in's state/ folder removed ({removed}), a call of its fake ddcutil \
             (through the app's own launcher) ended with exit {code:?} (must be 70); state/ came \
             back: {state_back}; a calls.log appeared: {log_made} (both must be false)."
        ),
    )
}

/// ONE Apply at a time, for ANY profile. Profile A and a different profile B are applied back
/// to back; B (and a repeat of A) must send nothing and the bottom line must say that A is
/// still being applied; A's own finish line comes last.
fn apply_one_step(stand: &StandIn) -> Step {
    let mut app = standin_app(stand);
    app.detect_now();
    let ready = pump(&mut app, Duration::from_secs(8), |a| {
        a.reading(0x10).is_some() && a.reading(0x62).is_some()
    });
    let push = |app: &mut App, name: &str, pairs: &[(u16, u16)]| -> usize {
        app.profiles.profiles.push(Profile { name: name.into(), values: pairs.iter().copied().collect() });
        app.profiles.profiles.len() - 1
    };
    let a = push(&mut app, "first", &[(0x10, 41)]);
    let b = push(&mut app, "second", &[(0x62, 33)]);
    app.apply_profile(a);
    let pending_a = app.pending_profile.as_ref().map(|p| p.name.clone());
    app.apply_profile(a); // the same profile again
    let note_same = app.notice.clone().unwrap_or_default();
    app.apply_profile(b); // a different profile, while the first is still being applied
    let note_other = app.notice.clone().unwrap_or_default();
    let pending_after = app.pending_profile.as_ref().map(|p| p.name.clone());
    let b_untouched = !app.gestures.contains_key(&0x62) && !app.desired.contains_key(&0x62);
    let finished = pump(&mut app, Duration::from_secs(8), |x| x.pending_profile.is_none());
    let barrier = pump_barrier(&mut app);
    let last_line = app.notice.clone().unwrap_or_default();
    let log = stand.call_log();
    let lines_a = calls_ending(&log, "setvcp 10 41");
    let lines_b = calls_ending(&log, "setvcp 62 33");
    let says = |n: &str| n.contains("still being applied") && n.contains("first");
    let ok = ready
        && pending_a.as_deref() == Some("first")
        && says(&note_same)
        && says(&note_other)
        && pending_after.as_deref() == Some("first")
        && b_untouched
        && finished
        && barrier
        && lines_a == 1
        && lines_b == 0
        && last_line == "Profile \u{2018}first\u{2019} applied.";
    step(
        "applyone",
        ok,
        format!(
            "Apply on 'first' (Brightness 41), again on 'first', then on 'second' (Volume 33) \
             while 'first' was still pending ({pending_a:?}): both later presses said {note_same:?} \
             / {note_other:?} (each must say 'first' is still being applied); 'first' stayed the \
             pending profile ({pending_after:?}) and Volume had no gesture or preview: {b_untouched}; \
             after 'first' finished ({finished}) and a re-read queued behind everything answered \
             ({barrier}) the log holds {lines_a} `setvcp 10 41` (must be 1) and {lines_b} `setvcp 62 33` \
             (must be 0); the last line shown is {last_line:?} (must be first's own finish line)."
        ),
    )
}

/// A CALL line of the stand-in's log (not a `#done` echo) whose words include `word`.
fn is_call_of(line: &str, word: &str) -> bool {
    !line.starts_with("#done") && line.split_whitespace().any(|w| w == word)
}

/// One frame of the window starts at most ONE re-read of the monitor, and a frame that is
/// quitting starts none. The app's REAL `App::update` runs here without a window, through
/// eframe's own constructor for calling an app outside one (`eframe::Frame::_new_kittest`,
/// eframe-0.31.1 src/epi.rs:676-694, `doc(hidden)`, "for testing [App]s"), with the root viewport's
/// `focused` set the way egui-winit sets it from the window (egui-winit-0.31.1 src/lib.rs:1017)
/// and the tray queue filled the way the tray thread fills it. Each frame's re-reads are
/// counted in the stand-in's log: a re-detect is queued behind the frame, the engine runs its
/// jobs in order, so every read the frame started is logged before that `detect` line (and
/// the frame is done only when the detect's own read has ended, so nothing of it lands in the
/// next frame's count). Every frame must also write nothing. This checks the app's rule;
/// whether the desktop delivers the focus and the Open (or the Quit) in one frame is the
/// desktop's.
///
/// After the thirteen single frames, GROUPS of frames run back to back with no re-detect
/// between them, so the read the first frame started is still unanswered when the later
/// frames run - as on the desktop, where the focus follows the Open by a few frames and a read
/// takes about half a second. The stand-in's `pause` toggle makes that certain: it is written
/// before a group's first frame and removed after its last, so the first read either waits a
/// second or reaches the stand-in's toggle check only after every frame of the group has run;
/// either way no frame of the group can see its answer. The reads of a group are counted
/// together, behind one re-detect. A raise in two frames (an Open with a token while the
/// window has no focus, then its focus) must read once; every other case here must keep its
/// read: a second Open, the focus after an Open the window had focus for, Alt+Tab back while a
/// read is still unanswered, and the focus after a read that answered or failed (`noanswer`
/// toggle).
///
/// G7 (a raise in two frames, then Alt+Tab away and back while its read is still unanswered:
/// two reads) pins that the first focus regain SPENDS the wait; G8 (an Open without a token on
/// an unfocused window, then the focus: two reads) pins that only an Open WITH a token sets
/// it; G9 (closed to the tray with the wait set, the answer arriving while no frame runs, the
/// reopened window's first frame focused: two reads) pins that a frame applies the engine's
/// answers before it judges the focus.
fn one_read_step(stand: &StandIn) -> Step {
    let mut app = standin_app(stand);
    app.detect_now();
    let ready = pump(&mut app, Duration::from_secs(8), |a| a.monitor.is_some() && a.last_update.is_some());
    let ctx = egui::Context::default();
    ui::apply_style(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 900.0));
    let mut sim_t = 0.0f64;
    // One frame: `cmds` queued as the tray thread queues them, `App::update` with the window's
    // focus as given. Answers (attention asked, Close sent).
    let mut run_frame = |app: &mut App, focused: bool, cmds: &[tray::TrayCmd]| -> (bool, bool) {
        app.tray_queue.lock().unwrap_or_else(|e| e.into_inner()).extend(cmds.iter().copied());
        sim_t += 1.0 / 60.0;
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(sim_t),
            focused,
            ..Default::default()
        };
        raw.viewports.entry(egui::ViewportId::ROOT).or_default().focused = Some(focused);
        let out = ctx.run(raw, |c| eframe::App::update(app, c, &mut frame));
        let sent = out.viewport_output.get(&egui::ViewportId::ROOT).map(|v| v.commands.clone()).unwrap_or_default();
        let attention = sent.iter().any(|c| matches!(c, egui::ViewportCommand::RequestUserAttention(_)));
        (attention, sent.contains(&egui::ViewportCommand::Close))
    };
    let mut ok = ready;
    let mut lines = Vec::new();
    ok &= one_read_single_frames(&mut app, stand, &mut run_frame, &mut lines);

    // ---- groups of frames, the first frame's read still unanswered ----
    app.quitting = false; // frame 13 quit; the groups run as a running app again
    ok &= one_read_unanswered_groups(&mut app, stand, &mut run_frame, &mut lines);
    // The focus that comes after the raise's read has ANSWERED (the compositor refused the token,
    // the user comes back later): it reads. G5 with a reading as the answer, G6 with a failed
    // read (`noanswer`: the engine's "did not answer" line). Each: the Open's frame, the answer
    // pumped in, then the focus's frame; both reads counted behind one re-detect.
    for (tag, fail) in [("G5", false), ("G6", true)] {
        ok &= one_read_answered_pair(&mut app, stand, &mut run_frame, tag, fail, &mut lines);
    }
    ok &= one_read_reopen_after_close(&mut app, stand, &mut run_frame, &mut lines);
    step(
        "oneread",
        ok,
        format!(
            "the app's real App::update, windowless (eframe::Frame::_new_kittest), on a stand-in \
             (first reading in: {ready}); each frame's or group's reads counted in the stand-in's log \
             before a re-detect queued behind it: {}. A raise (the focus and the Open in one frame) starts \
             one read, not two; a quitting frame starts none, also the one after the Quit. A \
             raise whose focus arrives frames after the Open (G1) starts one read; a second Open (G2), the \
             focus after an Open the window had focus for (G3), Alt+Tab back while a read is unanswered \
             (G4) and the focus after the read answered or failed (G5, G6) each keep their read. \
             Alt+Tab back after the raise's focus, its read unanswered (G7), the focus after an \
             Open without a token (G8), and the reopen's focus after a close whose answer came while no \
             frame ran (G9) each keep theirs. Not provable here: in which frames the desktop delivers the \
             focus, the Open and the Quit, and whether the focus that follows an Open is the compositor's \
             or one the user gave some other way.",
            lines.join("; ")
        ),
    )
}

/// `oneread`'s frame: `App::update` once, windowless, with the window's focus and the tray's
/// commands as given; answers (attention asked, Close sent).
type OneReadFrame<'a> = dyn FnMut(&mut App, bool, &[tray::TrayCmd]) -> (bool, bool) + 'a;

/// The barrier: a re-detect queued behind everything sent since log line `from`. Answers (reads
/// started, writes sent) since `from`, or `None` when it did not come back within 8 s.
fn one_read_barrier(app: &mut App, stand: &StandIn, from: usize) -> Option<(usize, usize)> {
    // The stand-in's `#done` line is in the log BEFORE the engine has sent that read's answer
    // to the App. A barrier that returned at the log line would leave the re-detect's own
    // answer on its way; landing between the first two frames of the next group it would end
    // that group's wait for the raise's focus (`drain_events`: any answer ends it, by design),
    // and the group would read once too often (seen once as G7 red with 3 reads for 2). So the
    // barrier goes on applying answers for `BARRIER_SETTLE` after the line - the same allowance
    // G9 makes below. An answer slower than that can only make G1 or G7 red (one read too
    // many), never green.
    const BARRIER_SETTLE: Duration = Duration::from_millis(100);
    app.detect_now();
    let by = Instant::now() + Duration::from_secs(8);
    loop {
        app.drain_events();
        let log = stand.call_log();
        let lines: Vec<&str> = log.lines().skip(from).collect();
        if let Some(at) = lines.iter().position(|l| is_call_of(l, "detect")) {
            if lines[at..].iter().any(|l| l.starts_with("#done") && l.split_whitespace().any(|w| w == "getvcp")) {
                let reads = lines[..at].iter().filter(|l| is_call_of(l, "getvcp")).count();
                let writes = lines[..at].iter().filter(|l| is_call_of(l, "setvcp")).count();
                let settled = Instant::now() + BARRIER_SETTLE;
                while Instant::now() < settled {
                    app.drain_events();
                    std::thread::sleep(Duration::from_millis(5));
                }
                app.drain_events();
                return Some((reads, writes));
            }
        }
        if Instant::now() > by {
            return None;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// `oneread`'s thirteen single frames: each frame's reads counted behind a re-detect of its own.
fn one_read_single_frames(
    app: &mut App,
    stand: &StandIn,
    run_frame: &mut OneReadFrame<'_>,
    lines: &mut Vec<String>,
) -> bool {
    use tray::TrayCmd::{Open, OpenActivated, Quit};
    // (what the frame is, focused in it, queued for it, reads wanted, attention wanted, Close
    // wanted). Each "focus comes back" frame follows one where the window had no focus.
    type FrameCase<'a> = (&'a str, bool, Vec<tray::TrayCmd>, usize, bool, bool);
    let frames: [FrameCase; 13] = [
        ("unfocused, nothing queued", false, vec![], 0, false, false),
        ("the focus comes back and an Open with no token, in one frame", true, vec![Open], 1, true, false),
        ("focus lost", false, vec![], 0, false, false),
        ("the focus comes back and an Open with a token (a raise), in one frame", true, vec![OpenActivated], 1, false, false),
        ("an Open with no token, the focus held", true, vec![Open], 1, true, false),
        ("focus lost", false, vec![], 0, false, false),
        ("the focus comes back alone", true, vec![], 1, false, false),
        ("focus lost", false, vec![], 0, false, false),
        ("the focus comes back and the Quit, in one frame", true, vec![Quit], 0, false, true),
        ("focus lost, still quitting", false, vec![], 0, false, true),
        ("the focus comes back in the frame after the Quit (the one eframe reads the Close in)", true, vec![], 0, false, true),
        ("focus lost (a new session: no longer quitting)", false, vec![], 0, false, false),
        ("the focus comes back, an Open with a token and the Quit, in one frame", true, vec![OpenActivated, Quit], 0, false, true),
    ];
    let mut ok = true;
    for (i, (name, focused, cmds, want_reads, want_attention, want_close)) in frames.iter().enumerate() {
        if i == 11 {
            app.quitting = false; // as the window steps do between sessions: from a running app again
        }
        let from = stand.call_log().lines().count();
        let (attention, close) = run_frame(app, *focused, cmds);
        match one_read_barrier(app, stand, from) {
            Some((reads, writes)) => {
                let good = reads == *want_reads && writes == 0 && attention == *want_attention && close == *want_close;
                ok &= good;
                lines.push(format!(
                    "{}({}) {name}: {reads} read(s) (want {want_reads}), {writes} write(s), attention asked: \
                     {attention}, Close sent: {close}",
                    if good { "" } else { "RED " },
                    i + 1
                ));
            }
            None => {
                ok = false;
                lines.push(format!("RED ({}) {name}: the re-detect behind the frame did not come back within 8 s", i + 1));
            }
        }
    }
    ok
}

/// `oneread`'s groups (G1-G4, G7, G8): frames run back to back while the first read is
/// still unanswered, their reads counted together behind one re-detect.
fn one_read_unanswered_groups(
    app: &mut App,
    stand: &StandIn,
    run_frame: &mut OneReadFrame<'_>,
    lines: &mut Vec<String>,
) -> bool {
    use tray::TrayCmd::{Open, OpenActivated};
    // (tag, what the group is, its frames as (focused, queued), reads wanted for the whole group,
    // attention wanted per frame). No frame of a group may write or send the Close. G7 and G8
    // run here with the other groups whose first read is still unanswered, so before G5 and
    // G6, which pump an answer in.
    type Group<'a> = (&'a str, &'a str, Vec<(bool, Vec<tray::TrayCmd>)>, usize, Vec<bool>);
    let groups: [Group; 6] = [
        (
            "G1",
            "a raise in two frames: an Open with a token while the window has no focus, an idle frame, then the focus the token asked for",
            vec![(false, vec![OpenActivated]), (false, vec![]), (true, vec![])],
            1,
            vec![false, false, false],
        ),
        (
            "G2",
            "an Open with a token while the window has no focus, then a second Open (no token) in the frame its focus arrives in",
            vec![(false, vec![OpenActivated]), (true, vec![Open])],
            2,
            vec![false, true],
        ),
        (
            "G3",
            "an Open with a token while the window HAS focus, focus lost, the focus comes back (Alt+Tab)",
            vec![(true, vec![OpenActivated]), (false, vec![]), (true, vec![])],
            2,
            vec![false, false, false],
        ),
        (
            "G4",
            "focus lost, the focus comes back, lost again, back again (Alt+Tab twice, the first read unanswered)",
            vec![(false, vec![]), (true, vec![]), (false, vec![]), (true, vec![])],
            2,
            vec![false, false, false, false],
        ),
        (
            "G7",
            "a raise in two frames, then Alt+Tab away and back while the raise's read is still unanswered (the first focus regain spends the wait, the second reads)",
            vec![(false, vec![OpenActivated]), (true, vec![]), (false, vec![]), (true, vec![])],
            2,
            vec![false, false, false, false],
        ),
        (
            "G8",
            "an Open WITHOUT a token while the window has no focus (the taskbar entry pulses), then the focus (the user clicks that entry)",
            vec![(false, vec![Open]), (true, vec![])],
            2,
            vec![true, false],
        ),
    ];
    let mut ok = true;
    for (tag, name, group, want_reads, want_attention) in groups.iter() {
        let from = stand.call_log().lines().count();
        if let Err(e) = set_toggle(stand, "pause") {
            ok = false;
            lines.push(format!("RED {tag} {name}: {e}"));
            continue;
        }
        let seen: Vec<(bool, bool)> = group.iter().map(|(focused, cmds)| run_frame(app, *focused, cmds)).collect();
        let cleared = clear_toggle(stand, "pause");
        let attention: Vec<bool> = seen.iter().map(|s| s.0).collect();
        let close = seen.iter().any(|s| s.1);
        match (one_read_barrier(app, stand, from), cleared) {
            (Some((reads, writes)), Ok(())) => {
                let good = reads == *want_reads && writes == 0 && attention == *want_attention && !close;
                ok &= good;
                lines.push(format!(
                    "{}{tag} {name}: {reads} read(s) for the group (want {want_reads}), {writes} write(s), \
                     attention asked per frame {attention:?} (want {want_attention:?}), Close sent: {close}",
                    if good { "" } else { "RED " },
                ));
            }
            (None, _) => {
                ok = false;
                lines.push(format!("RED {tag} {name}: the re-detect behind the group did not come back within 8 s"));
            }
            (_, Err(e)) => {
                ok = false;
                lines.push(format!("RED {tag} {name}: {e}"));
            }
        }
    }
    ok
}

/// One of `oneread`'s G5 and G6: an Open with a token whose read answers (`fail` false) or fails,
/// then the focus; both reads counted behind one re-detect.
fn one_read_answered_pair(
    app: &mut App,
    stand: &StandIn,
    run_frame: &mut OneReadFrame<'_>,
    tag: &str,
    fail: bool,
    lines: &mut Vec<String>,
) -> bool {
    use tray::TrayCmd::OpenActivated;
    let mut ok = true;
    let name = if fail {
        "an Open with a token while the window has no focus whose read FAILS, then the focus comes back"
    } else {
        "an Open with a token while the window has no focus whose read answers, then the focus comes back"
    };
    let from = stand.call_log().lines().count();
    let toggled = if fail { set_toggle(stand, "noanswer") } else { Ok(()) };
    let before = app.last_update;
    let (att_open, close_open) = run_frame(app, false, &[OpenActivated]);
    let answered = toggled.is_ok()
        && pump(app, Duration::from_secs(8), |a| {
            if fail {
                a.notice.as_deref().is_some_and(|n| n.contains("did not answer"))
            } else {
                a.last_update != before
            }
        });
    let untoggled = if fail { clear_toggle(stand, "noanswer") } else { Ok(()) };
    let (att_focus, close_focus) = run_frame(app, true, &[]);
    match (one_read_barrier(app, stand, from), toggled.and(untoggled)) {
        (Some((reads, writes)), Ok(())) => {
            let good = answered && reads == 2 && writes == 0 && !att_open && !att_focus && !close_open && !close_focus;
            ok &= good;
            lines.push(format!(
                "{}{tag} {name}: the answer arrived before the focus: {answered}; {reads} read(s) for the \
                 pair (want 2), {writes} write(s), attention asked: {}, Close sent: {}",
                if good { "" } else { "RED " },
                att_open || att_focus,
                close_open || close_focus,
            ));
        }
        (None, _) => {
            ok = false;
            lines.push(format!("RED {tag} {name}: the re-detect behind the pair did not come back within 8 s"));
        }
        (_, Err(e)) => {
            ok = false;
            lines.push(format!("RED {tag} {name}: {e}"));
        }
    }
    ok
}

/// `oneread`'s G9: a close to the tray while the raise's read is unanswered, the answer arriving
/// while no frame runs, and the reopened window's first frame focused.
fn one_read_reopen_after_close(
    app: &mut App,
    stand: &StandIn,
    run_frame: &mut OneReadFrame<'_>,
    lines: &mut Vec<String>,
) -> bool {
    use tray::TrayCmd::OpenActivated;
    // G9: the window is closed to the tray while the raise's read is unanswered, the answer
    // reaches the engine's channel while NO frame runs (the App outlives the window; nothing
    // drains the channel in between), and the reopened window's first frame already has the
    // focus - the strictest order: that frame must apply the answer (`drain_events` at the top
    // of `update`) before it judges the focus, or the flag left from the old session swallows
    // the reopen's one read (and no poll exists to cover it). No frame runs until the read's
    // `#done` line is in the stand-in log plus 300 ms for the engine to send its answer; a
    // slower answer can only make this group red, never green.
    let mut ok = true;
    let name = "closed to the tray while a raise's read is unanswered, the answer arrives while no frame runs, \
                the reopened window's first frame has the focus";
    let from = stand.call_log().lines().count();
    let (att_open, close_open) = run_frame(app, false, &[OpenActivated]);
    let by = Instant::now() + Duration::from_secs(8);
    let mut answered = false;
    while Instant::now() < by {
        let log = stand.call_log();
        if log.lines().skip(from).any(|l| l.starts_with("#done") && l.split_whitespace().any(|w| w == "getvcp")) {
            answered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    std::thread::sleep(Duration::from_millis(300));
    let (att_focus, close_focus) = run_frame(app, true, &[]);
    match one_read_barrier(app, stand, from) {
        Some((reads, writes)) => {
            let good = answered && reads == 2 && writes == 0 && !att_open && !att_focus && !close_open && !close_focus;
            ok &= good;
            lines.push(format!(
                "{}G9 {name}: the read's #done was in the log before the reopen: {answered}; {reads} read(s) \
                 for the pair (want 2), {writes} write(s), attention asked: {}, Close sent: {}",
                if good { "" } else { "RED " },
                att_open || att_focus,
                close_open || close_focus,
            ));
        }
        None => {
            ok = false;
            lines.push(format!("RED G9 {name}: the re-detect behind the pair did not come back within 8 s"));
        }
    }
    ok
}

/// What the login entry would say. `desktop_exec` is called on a path with a quote, a dollar
/// sign, a backslash and a space (and one with a tab), and `set_autostart` is called on a
/// path INSIDE THE STAND-IN FOLDER - never the user's login folder - so the whole entry text
/// is read. Nothing is ticked and nothing in the home is written.
fn login_exec_step(stand: &StandIn) -> Step {
    let tricky = std::path::Path::new("/tmp/a b\"c$d\\e/softknob");
    let got = crate::pages::desktop_exec(tricky);
    let want = r#""/tmp/a b\\"c\\$d\\\\e/softknob" --hidden"#;
    let tabbed = crate::pages::desktop_exec(std::path::Path::new("/tmp/x\ty/softknob"));
    let want_tab = "\"/tmp/x\\ty/softknob\" --hidden";
    let entry = stand.dir().join("login-pin.desktop");
    let said = crate::pages::set_autostart(true, &entry);
    let body = std::fs::read_to_string(&entry).unwrap_or_default();
    // A second tick REPLACES the entry - tmp + rename gives it a new inode, because the old
    // file and the new one exist at the same moment - instead of rewriting the old file in
    // place (same inode), and leaves no `.tmp` behind.
    let inode = |p: &std::path::Path| {
        std::fs::metadata(p).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok()
    };
    let first_inode = inode(&entry);
    let said_again = crate::pages::set_autostart(true, &entry);
    let second_inode = inode(&entry);
    let replaced = first_inode.is_some() && second_inode.is_some() && first_inode != second_inode;
    let tmp_left = stand.dir().join("login-pin.desktop.tmp").exists();
    let exe_line = std::env::current_exe()
        .ok()
        .and_then(|e| crate::pages::desktop_exec(&e).ok())
        .map(|x| format!("Exec={x}\n"))
        .unwrap_or_default();
    let body_ok = body.starts_with("[Desktop Entry]\nType=Application\nName=SoftKnob\n")
        && !exe_line.is_empty()
        && body.contains(&exe_line)
        && body.ends_with("X-KDE-autostart-phase=2\n");
    // The one menu entry in `packaging/` is named `<app id>.desktop`: KWin matches the
    // window's app id (`APP_BUS_NAME`) to the menu entry by that file name. `include_str!` fails
    // the build if the file is renamed away from the name written here.
    let menu_entry = include_str!("../../packaging/io.github.elienop.SoftKnob.desktop");
    // The menu entry's icon, the tray's icon name and the pixmaps behind it are all the app's
    // own: the entry names the app id, the tray names the app id plus `-symbolic`, and every
    // pixmap holds exactly width x height ARGB pixels (a short one would draw garbage) and is
    // not blank. The two names are tied to the icon files themselves: `include_bytes!` fails
    // the build if `packaging/icons` no longer holds a file of that name, and the file must
    // be an SVG drawing.
    let icon_files: [&[u8]; 3] = [
        include_bytes!("../../packaging/icons/hicolor/scalable/apps/io.github.elienop.SoftKnob.svg"),
        include_bytes!("../../packaging/icons/hicolor/16x16/apps/io.github.elienop.SoftKnob-symbolic.svg"),
        include_bytes!("../../packaging/icons/hicolor/22x22/apps/io.github.elienop.SoftKnob-symbolic.svg"),
    ];
    let icon_line = format!("\nIcon={}\n", crate::tray::APP_BUS_NAME);
    let pixmaps = crate::tray::icon_pixmaps();
    let icons_ok = menu_entry.contains(&icon_line)
        && crate::tray::APP_BUS_NAME == "io.github.elienop.SoftKnob"
        && crate::tray::TRAY_ICON_NAME == "io.github.elienop.SoftKnob-symbolic"
        && icon_files.iter().all(|f| f.starts_with(b"<svg "))
        && !pixmaps.is_empty()
        && pixmaps.iter().all(|(w, h, bytes)| {
            *w > 0
                && *w == *h
                && bytes.len() == (*w as usize) * (*h as usize) * 4
                && bytes.iter().any(|b| *b != 0)
        });
    let menu_name_ok = format!("{}.desktop", crate::tray::APP_BUS_NAME) == "io.github.elienop.SoftKnob.desktop"
        && menu_entry.contains("\nExec=softknob\n")
        && menu_entry.contains("\nTryExec=softknob\n")
        && icons_ok;
    let ok = got.as_deref() == Ok(want)
        && tabbed.as_deref() == Ok(want_tab)
        && said.is_ok()
        && menu_name_ok
        && body_ok
        && said_again.is_ok()
        && replaced
        && !tmp_left;
    step(
        "loginexec",
        ok,
        format!(
            "desktop_exec of a path holding a space, a quote, a dollar sign and a backslash gave {got:?} \
             (must be {want:?}); of a path holding a tab gave {tabbed:?} (must be {want_tab:?}); \
             set_autostart into the stand-in folder answered {said:?} and wrote an entry whose \
             Exec line is this binary's own quoted path and that starts and ends as expected: \
             {body_ok}. The packaged menu entry is named `<app id>.desktop` and runs `softknob`: \
             {menu_name_ok} (its Icon line is the app id, the tray's icon name is the app id plus \
             `-symbolic`, an icon file of each name is in `packaging/icons`, and each tray pixmap is \
             width x height x 4 bytes and not blank: {icons_ok}). A second tick answered {said_again:?}; it must REPLACE the entry through \
             `.tmp` + rename, not rewrite it in place: inode {first_inode:?} -> {second_inode:?} \
             (must differ: {replaced}), a `.tmp` left behind: {tmp_left}. No file in the user's \
             home is touched."
        ),
    )
}

/// The three lines that keep "a number nobody sent" off the screen, each pinned by the case
/// it exists for, through the App's own entry points (`write`,
/// `drag_begin`/`drag_preview`/`drag_end`, `close_dialogs`) against a stand-in. No timing:
/// the App's state is read right after each call, and a re-read queued behind everything
/// proves what reached the log.
fn unsent_step(stand: &StandIn) -> Step {
    let mut app = standin_app(stand);
    app.detect_now();
    let ready = pump(&mut app, Duration::from_secs(8), |a| {
        [0x10u8, 0x12, 0x62].iter().all(|c| a.reading(*c).is_some())
    });

    // (a) ui.rs lock branch: a row that locks while a drag is held keeps no preview.
    //     Contrast: one write the stand-in refuses (it keeps 70), then a drag held on
    //     the same row before that answer is read.
    let sent_a = app.write(0x12, 65);
    app.drag_begin(0x12);
    app.drag_preview(0x12, 60);
    let locked = pump(&mut app, Duration::from_secs(6), |a| a.locked.contains_key(&0x12));
    let a_state = (
        app.shown(0x12),
        app.desired.contains_key(&0x12),
        app.gestures.contains_key(&0x12),
    );
    app.drag_end(0x12); // the held finger lifts after the lock
    let barrier_a = pump_barrier(&mut app);
    let a_lines = calls_ending(&stand.call_log(), "setvcp 12 60");
    let a_ok = sent_a && locked && a_state == (Some(70), false, false) && barrier_a && a_lines == 0;

    // (b) drag_end: the row lost its reading before the release - the write is
    //     skipped, and the preview must not stay on screen. The test takes the reading
    //     away itself, as a failed re-read does.
    app.drag_begin(0x10);
    app.drag_preview(0x10, 33);
    if let Some(r) = app.values.get_mut(&0x10) {
        r.current = None;
    }
    app.drag_end(0x10);
    let b_state = (app.shown(0x10), app.desired.contains_key(&0x10), app.gestures.contains_key(&0x10));
    let barrier_b = pump_barrier(&mut app);
    let b_lines = calls_ending(&stand.call_log(), "setvcp 10 33");
    let b_ok = b_state == (None, false, false) && barrier_b && b_lines == 0;

    // (c) cancel_open_drags: the window closes mid-drag (`close_dialogs`, called by
    //     main's window shim on close); a release delivered later sends nothing.
    let vol_before = app.reading(0x62);
    app.drag_begin(0x62);
    app.drag_preview(0x62, 44);
    app.close_dialogs();
    let c_state = (app.shown(0x62), app.desired.contains_key(&0x62), app.gestures.contains_key(&0x62));
    app.drag_end(0x62);
    let barrier_c = pump_barrier(&mut app);
    let c_lines = calls_ending(&stand.call_log(), "setvcp 62 44");
    let c_ok = c_state == (vol_before, false, false) && barrier_c && c_lines == 0;

    step(
        "unsent",
        ready && a_ok && b_ok && c_ok,
        format!(
            "through the App's own calls on a stand-in (readings in: {ready}). (a) Contrast \
             written 65 (sent: {sent_a}), a drag to 60 held on it, then the refusal locked the \
             row ({locked}): (shown, preview kept, gesture kept) = {a_state:?} (must be \
             (Some(70), false, false) - ui.rs lock branch); the late release then sent {a_lines} \
             `setvcp 12 60` lines (must be 0). (b) Brightness drag to 33 released after the \
             row lost its reading: {b_state:?} (must be (None, false, false) - drag_end) and \
             {b_lines} `setvcp 10 33` lines. (c) Volume drag to 44, window closed mid-drag \
             (close_dialogs): {c_state:?} (must be ({vol_before:?}, false, false) - \
             cancel_open_drags) and a later release sent {c_lines} `setvcp 62 44` lines. Each \
             count was read after a re-read queued behind everything had answered \
             ({barrier_a}/{barrier_b}/{barrier_c})."
        ),
    )
}

/// The profile value rule, ONE rule for Apply and Save, through the App's own calls. A
/// profile file that holds the input source (0x60) never writes it, the rest of the profile
/// still applies, and what the app says is the general sentence - nothing names the input.
fn profile_rules_step(stand: &StandIn) -> Step {
    let mut app = standin_app(stand);
    app.detect_now();
    let ready = pump(&mut app, Duration::from_secs(8), |a| {
        a.reading(0x14).is_some() && !a.caps.is_empty()
    });
    let mut profile = |name: &str, pairs: &[(u16, u16)]| -> usize {
        app.profiles.profiles.push(Profile {
            name: name.into(),
            values: pairs.iter().copied().collect(),
        });
        app.profiles.profiles.len() - 1
    };
    let ct1 = profile("ct1", &[(0x14, 1)]);
    let ct100 = profile("ct100", &[(0x14, 100)]);
    let ct5 = profile("ct5", &[(0x14, 5)]);
    let only_input = profile("input", &[(0x60, 0x11)]);
    let input_and_more = profile("inputplus", &[(0x60, 0x11), (0xF9, 50), (0x04, 1)]);
    let input_volume = profile("inputvol", &[(0x60, 0x12), (0x62, 37)]);

    // Colour temperature 1 and 100 - the window offers 05, 08 and 0B only. Each
    // Apply is followed by a re-read queued behind it: the engine joins neighbouring
    // same-code writes within its settle window, so without the barrier a wrongly sent
    // `14 1` and `14 100` would be merged into the `14 5` below and never reach the log
    // (measured: with the offered-value check reverted, the line counts stayed 0 and
    // only the notice caught it).
    app.apply_profile(ct1);
    let n1 = app.notice.clone().unwrap_or_default();
    let barrier_1 = pump_barrier(&mut app);
    app.apply_profile(ct100);
    let n100 = app.notice.clone().unwrap_or_default();
    let barrier_100 = pump_barrier(&mut app);
    // An offered value goes out once.
    app.apply_profile(ct5);
    let ct5_done = pump(&mut app, Duration::from_secs(6), |a| a.pending_profile.is_none());
    let barrier = pump_barrier(&mut app);
    let log = stand.call_log();
    let lines_1 = calls_ending(&log, "setvcp 14 1");
    let lines_100 = calls_ending(&log, "setvcp 14 100");
    let lines_5 = calls_ending(&log, "setvcp 14 5");
    let names = |n: &str| n.contains("Colour temperature") && n.contains("Not offered by this window");
    let f1_ok = names(&n1)
        && names(&n100)
        && barrier_1
        && barrier_100
        && ct5_done
        && barrier
        && lines_1 == 0
        && lines_100 == 0
        && lines_5 == 1;

    // Save never stores what Apply would refuse. The monitor reports a colour
    // preset the dropdown does not offer (4): Save leaves it out and says so; an
    // offered one (5) is stored.
    if let Some(r) = app.values.get_mut(&0x14) {
        r.current = Some(4);
    }
    app.save_profile_named("saved4");
    let saved4 = app.profiles.profiles.iter().find(|p| p.name == "saved4").map(|p| p.values.get(&0x14).copied());
    let save_notice = app.notice.clone().unwrap_or_default();
    if let Some(r) = app.values.get_mut(&0x14) {
        r.current = Some(5);
    }
    app.save_profile_named("saved5");
    let saved5 = app.profiles.profiles.iter().find(|p| p.name == "saved5").map(|p| p.values.get(&0x14).copied());
    let e3_ok = saved4 == Some(None)
        && save_notice.contains("Colour temperature")
        && saved5 == Some(Some(5));

    // 0x60 goes the general refused way (`check_write`). A file holding only
    // 0x60, and one holding 0x60 with a read-only and a forbidden code, both get the general
    // sentence and leave nothing pending; a file holding 0x60 and Volume applies Volume once
    // and finishes with the plain "applied"; no `setvcp 60` reaches the stand-in, and neither
    // a notice nor the engine log names the input.
    const NOTHING: &str = "There is nothing in that profile this app may change.";
    app.apply_profile(only_input);
    let n_only = app.notice.clone().unwrap_or_default();
    let only_idle = app.pending_profile.is_none();
    app.apply_profile(input_and_more);
    let n_more = app.notice.clone().unwrap_or_default();
    let more_idle = app.pending_profile.is_none();
    app.apply_profile(input_volume);
    let vol_pending = app.pending_profile.is_some();
    let vol_done = pump(&mut app, Duration::from_secs(6), |a| a.pending_profile.is_none());
    let n_vol = app.notice.clone().unwrap_or_default();
    let barrier_vol = pump_barrier(&mut app);
    let log_r4 = stand.call_log();
    let lines_60 = calls_containing(&log_r4, "setvcp 60 ");
    let lines_62 = calls_ending(&log_r4, "setvcp 62 37");
    let log_names_input = app
        .engine_log()
        .iter()
        .any(|l| l.to_ascii_lowercase().contains("input"));
    let vol_finish = "Profile \u{2018}inputvol\u{2019} applied.";
    let r4_ok = n_only == NOTHING
        && n_more == NOTHING
        && only_idle
        && more_idle
        && vol_pending
        && vol_done
        && barrier_vol
        && n_vol == vol_finish
        && lines_60 == 0
        && lines_62 == 1
        && !log_names_input;

    // A profile card counts what Apply would send, by Apply's own rule, and says "1 setting"
    // in the singular. Three files, drawn on the Profiles page windowless: Volume alone (1),
    // Volume plus the input source (still 1: 0x60 is never sent), and the input source alone
    // (0). The card texts are read in row order (top to bottom).
    app.profiles.profiles = vec![
        Profile { name: "cardone".into(), values: [(0x62, 37)].into_iter().collect() },
        Profile { name: "cardplus".into(), values: [(0x62, 37), (0x60, 0x11)].into_iter().collect() },
        Profile { name: "cardnone".into(), values: [(0x60, 0x11)].into_iter().collect() },
    ];
    app.goto(Page::Profiles);
    let ctx = egui::Context::default();
    ui::apply_style(&ctx);
    ctx.set_pixels_per_point(1.0);
    let screen =
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(ui::WIN_DEFAULT[0], ui::WIN_DEFAULT[1]));
    let mut sim_t = 0.0_f64;
    let _ = run_page_frame(&mut app, &ctx, screen, &mut sim_t, vec![]);
    let (card_out, _) = run_page_frame(&mut app, &ctx, screen, &mut sim_t, vec![]);
    let mut cards: Vec<(String, egui::Pos2)> = painted_texts(&card_out)
        .into_iter()
        .filter(|(t, _)| t.ends_with(" setting") || t.ends_with(" settings"))
        .collect();
    cards.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
    let card_texts: Vec<&str> = cards.iter().map(|(t, _)| t.as_str()).collect();
    let cards_ok = card_texts == ["1 setting", "1 setting", "0 settings"];

    step(
        "profilerules",
        ready && f1_ok && e3_ok && r4_ok && cards_ok,
        format!(
            "readings and capabilities in: {ready}. Apply of colour \
             temperature 1 said {n1:?} and of 100 said {n100:?} (each must name Colour \
             temperature as not offered); a re-read queued behind each of those two Applies \
             answered ({barrier_1}/{barrier_100}), so the engine could not join a wrongly sent \
             value into the next one; after an offered 5 was applied ({ct5_done}) and a \
             re-read queued behind it answered ({barrier}), the log holds exactly \
             {lines_1} `setvcp 14 1`, {lines_100} `setvcp 14 100` (both must be 0, counted by \
             whole line) and {lines_5} `setvcp 14 5` lines. With the monitor reporting \
             preset 4 (not offered), Save stored {saved4:?} for 0x14 (must be Some(None)) and \
             said {save_notice:?}; with 5, Save stored {saved5:?}. The input \
             source goes the general refused way: a file holding only 0x60 said {n_only:?} \
             (nothing pending: {only_idle}); one holding 0x60 plus a read-only and a forbidden \
             code said {n_more:?} (nothing pending: {more_idle}) - both must be {NOTHING:?}; a \
             file holding 0x60 and Volume 37 started ({vol_pending}), finished ({vol_done}) and \
             said {n_vol:?} (must be {vol_finish:?}); after a re-read queued behind it \
             ({barrier_vol}) the log holds {lines_62} `setvcp 62 37` (must be 1) and {lines_60} \
             `setvcp 60` lines in this step's whole run (must be 0); the engine log names the \
             input: {log_names_input} (must be false). Profile cards, top to \
             bottom for Volume alone, Volume plus the input source, the input source alone: \
             {card_texts:?} (must be [\"1 setting\", \"1 setting\", \"0 settings\"])."
        ),
    )
}

/// The "Start at login" box shows whether the login entry EXISTS, read from the file - the
/// Settings page drawn windowless, its hud reporting the value the box was drawn with, while
/// the test creates and removes the entry itself (in the stand-in folder, never the user's
/// autostart).
fn autostart_step(stand: &StandIn) -> Step {
    let mut app = standin_app(stand);
    app.goto(Page::Settings);
    let entry = stand.dir().join("io.github.elienop.SoftKnob.desktop");
    let ctx = egui::Context::default();
    ui::apply_style(&ctx);
    ctx.set_pixels_per_point(1.0);
    let screen =
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(ui::WIN_DEFAULT[0], ui::WIN_DEFAULT[1]));
    let mut sim_t = 0.0_f64;
    let mut box_shows = |app: &mut App| -> Option<String> {
        let (_o, hud) = run_page_frame(app, &ctx, screen, &mut sim_t, vec![]);
        hud.into_iter().find(|h| h.starts_with("autostart "))
    };
    let absent = box_shows(&mut app);
    let wrote = std::fs::write(&entry, "[Desktop Entry]\nType=Application\n").is_ok();
    let present = box_shows(&mut app);
    let removed = std::fs::remove_file(&entry).is_ok();
    let absent_again = box_shows(&mut app);
    let ok = wrote
        && removed
        && absent.as_deref() == Some("autostart false")
        && present.as_deref() == Some("autostart true")
        && absent_again.as_deref() == Some("autostart false");
    step(
        "autostart",
        ok,
        format!(
            "the Settings page drawn windowless: with no login entry the box showed {absent:?}; \
             after the test wrote the entry itself ({wrote}) the very next frame showed \
             {present:?}; after removing it ({removed}) {absent_again:?}. The app stores no copy \
             of this fact any more, so an entry added or removed outside the app shows as it is."
        ),
    )
}

/// The Screen page drawn windowless, its PAINTED text read back from the frame's shapes. The
/// input control is gone: no painted text names an input (intro line, heading, row, helper or
/// option), no hud line is an input row, and the monitor is never asked for 0x60 (no `getvcp`
/// of 60 and no `setvcp 60` in the stand-in's log - the stand-in still advertises and answers
/// 0x60, as the real panel does). Volume and Screen off are still drawn, and the two groups
/// stand on the Monitor tab's column grid from its left edge: AUDIO in the first column
/// (where the intro line starts), POWER one column (`COL_W + COL_GAP`) to its right, both
/// headings on one line.
fn screen_page_step(stand: &StandIn) -> Step {
    let mut app = standin_app(stand);
    app.detect_now();
    let ready = pump(&mut app, Duration::from_secs(8), |a| {
        a.reading(0x62).is_some() && !a.caps.is_empty()
    });
    app.goto(Page::Screen);
    let ctx = egui::Context::default();
    ui::apply_style(&ctx);
    ctx.set_pixels_per_point(1.0);
    let screen =
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(ui::WIN_DEFAULT[0], ui::WIN_DEFAULT[1]));
    let mut sim_t = 0.0_f64;
    // The second frame is the one read: the first lays the page out from nothing.
    let _ = run_page_frame(&mut app, &ctx, screen, &mut sim_t, vec![]);
    let (out, hud) = run_page_frame(&mut app, &ctx, screen, &mut sim_t, vec![]);
    let texts = painted_texts(&out);
    let at = |word: &str| texts.iter().find(|(t, _)| t == word).map(|(_, p)| *p);

    // Volume and Screen off are still there, drawn and in the hud.
    let drawn: Vec<&str> = ["AUDIO", "POWER", "Volume", "Screen", "Turn off"]
        .into_iter()
        .filter(|w| at(w).is_none())
        .collect();
    let hud_ok = hud.iter().any(|h| h == "Volume 100") && hud.iter().any(|h| h == "screen off");
    // Nothing names an input, anywhere on the page (the intro line included).
    let input_words = ["input", "signal", "hdmi", "displayport", "misreport"];
    let named: Vec<String> = texts
        .iter()
        .filter(|(t, _)| {
            let low = t.to_lowercase();
            input_words.iter().any(|w| low.contains(w))
        })
        .map(|(t, _)| t.clone())
        .collect();
    let input_hud: Vec<&String> = hud.iter().filter(|h| h.starts_with("Input source")).collect();
    // The intro is pinned word for word - the button's own word, "screen".
    const SCREEN_INTRO: &str = "The monitor\u{2019}s speaker volume, and switching the screen off.";
    let intro = texts
        .iter()
        .find(|(t, _)| t.contains("speaker volume"))
        .map(|(t, p)| (t.clone(), *p));
    // The grid: AUDIO in the first column, where the intro line starts; POWER one column on.
    let (audio, power) = (at("AUDIO"), at("POWER"));
    let grid_ok = match (intro.as_ref(), audio, power) {
        (Some((_, i)), Some(a), Some(p)) => {
            (a.x - i.x).abs() < 0.5
                && (p.x - (a.x + ui::COL_W + ui::COL_GAP)).abs() < 0.5
                && (p.y - a.y).abs() < 0.5
        }
        _ => false,
    };
    // The monitor is never asked for 0x60, and never sent it.
    let log = stand.call_log();
    let mut getvcp_lines = 0usize;
    let mut reads_60 = 0usize;
    for line in log.lines().filter(|l| !l.starts_with("#done")) {
        if let Some(i) = line.find("getvcp ") {
            getvcp_lines += 1;
            if line[i + "getvcp ".len()..]
                .split_whitespace()
                .any(|c| c.eq_ignore_ascii_case("60"))
            {
                reads_60 += 1;
            }
        }
    }
    let writes_60 = calls_containing(&log, "setvcp 60 ");
    let ok = ready
        && drawn.is_empty()
        && hud_ok
        && named.is_empty()
        && input_hud.is_empty()
        && intro.as_ref().map(|(t, _)| t.as_str()) == Some(SCREEN_INTRO)
        && grid_ok
        && getvcp_lines > 0
        && reads_60 == 0
        && writes_60 == 0;
    step(
        "screenpage",
        ok,
        format!(
            "the Screen page drawn windowless at {}x{} once Volume was read ({ready}): headings and \
             rows missing from the painted text: {}; the hud holds \"Volume 100\" and \"screen off\": \
             {hud_ok}; painted texts naming an input (input/signal/HDMI/DisplayPort/misreport, any \
             case): {named:?} (must be none); hud lines for an input row: {input_hud:?} (must be \
             none); the intro line drawn: {:?} (must be {SCREEN_INTRO:?}); AUDIO at {audio:?} starts where the intro starts and \
             POWER at {power:?} one column ({} px) to its right on the same line: {grid_ok}; the \
             stand-in log holds {getvcp_lines} getvcp calls, {reads_60} of them asking for 60, and \
             {writes_60} `setvcp 60` lines (both must be 0)",
            ui::WIN_DEFAULT[0],
            ui::WIN_DEFAULT[1],
            if drawn.is_empty() { "none".to_string() } else { drawn.join(", ") },
            intro.as_ref().map(|(t, _)| t.as_str()),
            ui::COL_W + ui::COL_GAP,
        ),
    )
}

/// Every text painted in a frame, with where it was painted (a `Shape::Vec` is walked
/// into, so nested shapes count too).
fn painted_texts(out: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
    fn walk(shape: &egui::epaint::Shape, acc: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::epaint::Shape::Text(t) => acc.push((t.galley.text().to_string(), t.pos)),
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk(s, acc)),
            _ => {}
        }
    }
    let mut acc = Vec::new();
    for cs in &out.shapes {
        walk(&cs.shape, &mut acc);
    }
    acc
}

/// A Set queued behind a picture-mode pick while the engine is busy must not be dropped.
/// This step must go red if the coalescing loop ever swallows a job.
fn queue_step(stand: &StandIn) -> Step {
    let programs = stand.programs.clone();
    let engine = Engine::start(programs.clone());
    // Keep the worker busy with Detect (three program calls) while the two actions
    // below are queued, exactly like a user who picks a mode and then touches a
    // slider while a read or an earlier write is still running.
    engine.send(Job::Detect);
    engine.send(Job::SetPictureMode(45)); // Gamer 1
    engine.send(Job::Set { code: 0x10, value: 42 });
    let mode_ok = matches!(
        wait_event(&engine, Duration::from_millis(6000), |e| {
            matches!(e, Event::Written { code: 0x15, .. })
        }),
        Some(Event::Written {
            value: 45,
            result: Ok(()),
            ..
        })
    );
    let set_ok = matches!(
        wait_event(&engine, Duration::from_millis(6000), |e| {
            matches!(e, Event::Written { code: 0x10, value: 42, .. })
        }),
        Some(Event::Written { result: Ok(()), .. })
    );
    drop(engine);
    let log = stand.call_log();
    let mode_lines = calls_containing(&log, "setvcp 15 45");
    let set_lines = calls_containing(&log, "setvcp 10 42");
    step(
        "queue",
        mode_ok && set_ok && mode_lines == 1 && set_lines == 1,
        format!(
            "a brightness write of 42 queued right behind a mode pick of Gamer 1, while the \
             engine was still working on Detect: the mode went out once ({mode_lines} line, \
             confirmed: {mode_ok}) and the brightness write was NOT dropped - it went out once \
             too ({set_lines} line, confirmed: {set_ok}). A `while let Ok(SetPictureMode)` \
             drain would throw this job away.",
        ),
    )
}

/// Changes take effect in the order the user made them, and the mode-pick barrier is pinned
/// in BOTH directions. Two triples are queued while Detect's reads are paused one second each:
/// a) Set 10=40 -> pick Gamer 1 -> Set 10=50 (a Set-branch merge would fail this: both
///    values would go out before the pick);
/// b) pick Gamer 2 -> Set 10=60 -> pick Calibration 1 - "click a mode, drag Brightness, then
///    click another mode": a mode branch that drains past other jobs drops the first pick and
///    lands the brightness in the second mode.
/// The `pause` toggle goes through `set_toggle` (fails the step loudly if it is not in
/// effect) and the stand-in's `state/` folder exists from create().
fn order_step(stand: &StandIn) -> Step {
    let programs = stand.programs.clone();
    // The toggle file lives in the stand-in's private state folder, which the
    // self-test owns: "every read AND every write waits one second".
    let mut toggle_err = String::new();
    if let Err(e) = set_toggle(stand, "pause") {
        toggle_err = e;
    }
    let engine = Engine::start(programs.clone());
    engine.send(Job::Detect);
    let detected = wait_event(&engine, Duration::from_millis(6000), |e| {
        matches!(e, Event::Values(_))
    })
    .is_some();
    // User actions, in this order, while the engine is still busy:
    engine.send(Job::Set { code: 0x10, value: 40 });
    engine.send(Job::SetPictureMode(45)); // pick A (Gamer 1)
    engine.send(Job::Set { code: 0x10, value: 50 });
    engine.send(Job::SetPictureMode(46)); // pick B (Gamer 2)
    engine.send(Job::Set { code: 0x10, value: 60 });
    engine.send(Job::SetPictureMode(18)); // pick C (Calibration 1)
    let (answered, got) = order_answers(&engine);
    drop(engine);
    let log = stand.call_log();
    let order_ok = toggle_err.is_empty() && order_kept_in_log(&log);
    let once_ok = answered == 6;
    let note = pause_note(&toggle_err);
    step(
        "order",
        detected && order_ok && once_ok,
        format!(
            "queued while the engine's reads and writes were paused one second each ({note}); user \
             order brightness 40 -> pick \
             Gamer 1 -> brightness 50 -> pick Gamer 2 -> brightness 60 -> pick Calibration 1. \
             The stand-in log lines come in EXACTLY that order, each once (a Set-branch \
             merge would put 40 and 50 in one batch before the first pick; a mode branch that drains \
             past other jobs drops pick Gamer 1 or Gamer 2 and lands a brightness in the wrong \
             mode): {order_ok}; all six jobs answered Ok: {once_ok}; \
             events seen: {got:?}"
        ),
    )
}

/// `order`'s answers: how many of the six jobs were answered Ok, and which (in arrival order).
fn order_answers(engine: &Engine) -> (usize, Vec<String>) {
    let mut got: Vec<String> = Vec::new();
    // Drain answers until all six jobs have been answered (each with a generous
    // budget - with `pause` on, one write is ~2 s and one mode switch ~3.5 s).
    let mut answered = 0usize;
    let deadline = Instant::now() + Duration::from_millis(30000);
    while answered < 6 && Instant::now() < deadline {
        match engine.events.recv_timeout(Duration::from_millis(500)) {
            Ok(Event::Written { code, value, result, .. }) if code == 0x10 || code == 0x15 => {
                if result.is_ok() {
                    answered += 1;
                    got.push(match code {
                        0x15 => format!("15 {value}"),
                        _ => format!("10 {value}"),
                    });
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
            _ => {}
        }
    }
    (answered, got)
}

/// `order`'s log check: the six lines in the user's order, each exactly once.
fn order_kept_in_log(log: &str) -> bool {
    let at = |needle: &str| log.lines().position(|l| l.contains(needle) && !l.starts_with("#done"));
    let positions = [
        at("setvcp 10 40"),
        at("setvcp 15 45"),
        at("setvcp 10 50"),
        at("setvcp 15 46"),
        at("setvcp 10 60"),
        at("setvcp 15 18"),
    ];
    // Strictly increasing in the user's order, and each exactly once.
    let mut order_ok = positions.iter().all(|p| p.is_some());
    if order_ok {
        let nums: Vec<usize> = positions.iter().map(|p| p.expect("checked")).collect();
        order_ok = nums.windows(2).all(|w| w[0] < w[1]);
        for n in [
            "setvcp 10 40",
            "setvcp 15 45",
            "setvcp 10 50",
            "setvcp 15 46",
            "setvcp 10 60",
            "setvcp 15 18",
        ] {
            if calls_containing(log, n) != 1 {
                order_ok = false;
            }
        }
    }
    order_ok
}

/// A mode switch is reported as done ONLY when a read confirms it, and the step covers all
/// three ways the confirmation can fail. `15.readfail`: the check-read answers `VCP 15 ERR`.
/// `15.readerr`: the single-code check-read fails as a whole (non-zero exit, no VCP line; real
/// ddcutil does exactly this for this code), the engine's `Err(e)` arm. This scenario is what
/// reaches that arm: reverting it to `Err(_) => {}` would put the SENT value back on the
/// "reading" path with every other step green. `15.refuse`: the write itself exits
/// non-zero. In every case the engine answers Err with NO readback and re-reads everything
/// (`reread: true`); Ok only comes from a confirming read.
fn mode_refuse_step(stand: &StandIn) -> Step {
    let programs = stand.programs.clone();
    let engine = Engine::start(programs.clone());
    engine.send(Job::Detect);
    let (first_read, first_read_note) = mode_refuse_first_read(&engine);
    let mut detail = String::new();

    // Scenario 1: reads of the mode answer ERR (write succeeds).
    if let Err(e) = set_toggle(stand, "15.readfail") {
        detail.push_str(&e);
    }
    engine.send(Job::SetPictureMode(45));
    let refused_1 = matches!(
        wait_event(&engine, Duration::from_millis(4000), |e| {
            matches!(e, Event::Written { code: 0x15, .. })
        }),
        Some(Event::Written { result: Err(_), readback: None, reread: true, .. })
    );
    // The engine re-reads everything after an unconfirmed mode write, so a Values event
    // follows.
    let reread_1 = match wait_event(&engine, Duration::from_millis(4000), |e| {
        matches!(e, Event::Values(_))
    }) {
        Some(Event::Values(v)) => {
            // The mode code answers ERR, so the batch carries NO current number
            // for 0x15: the UI's "mode is known" gate therefore waits for a real
            // reading - the batch replaces it, it does not keep a stale one.
            v.get(&0x15).map(|r| r.current.is_none()) == Some(true)
        }
        _ => false,
    };
    if !(refused_1 && reread_1) {
        detail.push_str("readfail scenario wrong; ");
    }

    // Scenario 2: the whole check-read errors (the engine's Err(e) arm).
    if let Err(e) = clear_toggle(stand, "15.readfail") {
        detail.push_str(&e);
    }
    if let Err(e) = set_toggle(stand, "15.readerr") {
        detail.push_str(&e);
    }
    engine.send(Job::SetPictureMode(30)); // FPS, one of the eleven
    let refused_2 = match wait_event(&engine, Duration::from_millis(4000), |e| {
        matches!(e, Event::Written { code: 0x15, .. })
    }) {
        Some(Event::Written { result: Err(text), readback: None, reread: true, .. }) => {
            // The engine's own words, so a revert that answers Ok with no number
            // at all is visible in the report.
            text.contains("check-back failed")
        }
        _ => false,
    };
    let reread_2 = match wait_event(&engine, Duration::from_millis(4000), |e| {
        matches!(e, Event::Values(_))
    }) {
        Some(Event::Values(v)) => v.get(&0x15).and_then(|r| r.current) == Some(30),
        _ => false,
    };
    if !(refused_2 && reread_2) {
        detail.push_str("readerr (Err-arm) scenario wrong; ");
    }
    if let Err(e) = clear_toggle(stand, "15.readerr") {
        detail.push_str(&e);
    }

    // Scenario 3: the write itself refuses.
    if let Err(e) = set_toggle(stand, "15.refuse") {
        detail.push_str(&e);
    }
    engine.send(Job::SetPictureMode(31)); // Reader, one of the eleven
    let refused_3 = matches!(
        wait_event(&engine, Duration::from_millis(4000), |e| {
            matches!(e, Event::Written { code: 0x15, .. })
        }),
        Some(Event::Written { result: Err(_), readback: None, reread: true, .. })
    );
    let reread_3 = wait_event(&engine, Duration::from_millis(4000), |e| {
        matches!(e, Event::Values(_))
    })
    .is_some();
    if !(refused_3 && reread_3) {
        detail.push_str("refuse scenario wrong; ");
    }

    drop(engine);
    let log = stand.call_log();
    let getvcp_calls = calls_containing(&log, "getvcp");
    step(
        "moderefuse",
        detail.is_empty()
            && first_read
            && refused_1
            && reread_1
            && refused_2
            && reread_2
            && refused_3
            && reread_3
            && getvcp_calls >= 6,
        format!(
            "{first_read_note}the panel first read mode 0x13 ({first_read}); then three unconfirmed switches, \
             each reported REFUSED with no readback number and each followed by a full \
             re-read: the check-read answers VCP 15 ERR ({refused_1}/{reread_1}); the \
             check-read FAILS AS A WHOLE, the engine's Err arm - reverting that arm to answer \
             Ok with no number would make the window store the SENT value as a reading \
             ({refused_2}/{reread_2}, the text says \"check-back failed\"); the write itself \
             exits non-zero, toggle `15.refuse` ({refused_3}/{reread_3}); {getvcp_calls} getvcp \
             calls total; issues: {}",
            if detail.is_empty() { "none" } else { &detail }
        ),
    )
}

/// `moderefuse`'s first read: whether the panel's mode read 0x13, and the line that says what
/// arrived when it did not (empty when it did).
fn mode_refuse_first_read(engine: &Engine) -> (bool, String) {
    // The first read is detect + capabilities + 34 codes, each a child process of the stand-in:
    // a generous bound (this step once went red in fourteen runs with a 3 s bound, cause not
    // confirmed - a slow moment is the only candidate seen), not a pace.
    //
    // When this read misses its deadline the red line must say WHICH events did arrive and
    // after how many ms; a bare bool cannot be diagnosed.
    const FIRST_READ_MS: u64 = 15_000;
    let started = Instant::now();
    let mut seen_first: Vec<String> = Vec::new();
    let mut first_values: Option<Option<u16>> = None;
    while started.elapsed() < Duration::from_millis(FIRST_READ_MS) {
        match engine.events.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Values(v)) => {
                seen_first.push(format!("Values at {} ms", started.elapsed().as_millis()));
                first_values = Some(v.get(&0x15).and_then(|r| r.current));
                break;
            }
            Ok(Event::Detected(r)) => seen_first.push(format!(
                "Detected({}) at {} ms",
                if r.is_ok() { "Ok".to_string() } else { format!("Err {}", r.as_ref().err().cloned().unwrap_or_default()) },
                started.elapsed().as_millis()
            )),
            Ok(Event::Info(t)) => {
                seen_first.push(format!("Info {t:?} at {} ms", started.elapsed().as_millis()))
            }
            Ok(other) => seen_first.push(format!(
                "{} at {} ms",
                format!("{other:?}").chars().take(40).collect::<String>(),
                started.elapsed().as_millis()
            )),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                seen_first.push("engine channel closed".to_string());
                break;
            }
        }
    }
    let first_read = first_values == Some(Some(0x13));
    let first_read_note = if first_read {
        String::new()
    } else {
        format!(
            "FIRST READ MISSED: waited {} ms of {FIRST_READ_MS}; events that arrived: [{}]; \
             mode reading in the Values batch: {first_values:?}. ",
            started.elapsed().as_millis(),
            seen_first.join("; ")
        )
    };
    (first_read, first_read_note)
}

/// Quitting returns to the desktop promptly even while a call is in progress, AND a call
/// already started is never cut off - proven for a WRITE, not just a read, because `pause`
/// slows `setvcp` too and the stand-in logs a DONE line with its own duration. Counting the
/// lines printed at the START of each call would prove a call began, never that it finished.
/// So: the toggle write is checked, the drop lands 300 ms into a one-second `setvcp`, the
/// drop returns in under 200 ms (a Drop that joined the worker would wait out the 500 ms
/// receive cap), and the log's DONE line for that setvcp reports a duration of a second or
/// more: the write outlived the app and completed.
fn shutdown_step(stand: &StandIn) -> Step {
    let programs = stand.programs.clone();
    let mut toggle_err = String::new();
    if let Err(e) = set_toggle(stand, "pause") {
        toggle_err = e;
    }
    let engine = Engine::start(programs.clone());
    engine.send(Job::Detect);
    let detected = wait_event(&engine, Duration::from_millis(6000), |e| {
        matches!(e, Event::Detected(_))
    })
    .is_some();
    // Detect's own batch read (paused, one second) must be DONE before we queue
    // the write - otherwise the drop would end the worker before the setvcp ever
    // started, and "dropped INSIDE a running write" would be untested.
    let read_in = wait_event(&engine, Duration::from_millis(6000), |e| {
        matches!(e, Event::Values(_))
    })
    .is_some();
    // A WRITE that will still be running when we drop: the paused setvcp sleeps
    // a full second; the engine is dropped 300 ms after queueing it.
    engine.send(Job::Set { code: 0x10, value: 77 });
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    drop(engine);
    let quit_ms = started.elapsed().as_millis();
    // The in-flight child finished on its own: give it a moment, then look.
    std::thread::sleep(Duration::from_millis(2500));
    let log = stand.call_log();
    // Started lines vs DONE lines, for both call kinds.
    let started_reads = calls_containing(&log, "getvcp");
    let done_reads = log
        .lines()
        .filter(|l| l.starts_with("#done") && l.contains("getvcp"))
        .count();
    let write_done = log
        .lines()
        .find(|l| l.starts_with("#done") && l.contains("setvcp 10 77"))
        .and_then(|l| l.strip_prefix("#done "))
        .and_then(|l| l.split(" ms").next())
        .and_then(|d| d.parse::<u64>().ok());
    let write_ok = write_done.is_some_and(|ms| ms >= 900);
    let note = pause_note(&toggle_err);
    step(
        "shutdown",
        toggle_err.is_empty()
            && detected
            && read_in
            && quit_ms < 200
            && started_reads >= 1
            && done_reads == started_reads
            && write_ok,
        format!(
            "{note} (a failed toggle fails the \
             step); a write of \
             brightness 77 was dropped 300 ms into its paused (one-second) setvcp: the drop \
             returned after {quit_ms} ms (< 200 ms: Quit does not wait on an in-flight call); the \
             call still \
             FINISHED - its DONE line reports {} ms, >= 900 proves the drop landed while it \
             was still running and it was never cut off halfway; every getvcp that started \
             also ended ({done_reads}/\
             {started_reads}); log: [{}]",
            write_done.map(|d| d.to_string()).unwrap_or_else(|| "no done line".into()),
            log.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | "),
        ),
    )
}

/// How long `nopoll` leaves the app alone in each of its three quiet phases: clearly longer than
/// the 5.3 s beat of the poll this app no longer has, so a read on any timer of that length or
/// lands inside it.
const NOPOLL_QUIET_MS: u64 = 6500;

/// Nothing reads the monitor on a timer. The app's real `App` and its engine on a stand-in
/// (`standin_app`), windowless as in `oneread` (the real `App::update` through
/// `eframe::Frame::_new_kittest`, the root viewport's `focused` set as egui-winit sets it).
/// (1) Start: one detect, and exactly ONE read, the detect's own. (2) No window: no frame
/// runs, as in main's park loop and behind a
/// minimised window whose frame stalls, for `NOPOLL_QUIET_MS`: NO new line in the stand-in's log
/// (no `ddcutil`, no `kscreen-doctor`). (3) The window opens and its first frame has the focus
/// (the reopened window's focus read, ui.rs `update`): exactly ONE read, answered within 1.5 s.
/// (4) The window stays open and focused and nothing happens - one frame every 250 ms, the idle
/// repaint (ui.rs `update`) - for `NOPOLL_QUIET_MS`: NO new line in the log. (5) The window stays
/// open but loses the focus (behind another window, beside another app): the same frames with
/// `focused: false`, again for `NOPOLL_QUIET_MS`: NO new line. The engine's repaint slot is
/// filled as `Window::update` (main.rs) fills it from the first frame on, and cleared as
/// `Window::drop` clears it, so (3) to (5) run in the state of a real open window and (2) in
/// that of a closed one. A timer in the engine that waits for a window turns (4) or (5) red;
/// a timer in the window, focused or not, turns (4) or (5) red; a timer in the engine that
/// ignores the window turns (2) red. Not covered: a timer in `main.rs`'s window shim or park
/// loop, or in the tray thread (neither runs here), and one that first fires later than
/// `NOPOLL_QUIET_MS` after the last job.
fn no_poll_step(stand: &StandIn) -> Step {
    let mut app = standin_app(stand);
    app.detect_now();
    let ready = pump(&mut app, Duration::from_secs(8), |a| a.monitor.is_some() && a.last_update.is_some());
    let reads = |lines: &[&str]| lines.iter().filter(|l| is_call_of(l, "getvcp")).count();
    let calls = |lines: &[&str]| lines.iter().filter(|l| !l.starts_with("#done")).count();
    // (1) The detect's own calls; each ddcutil call writes its `#done` line before it exits, so
    // once the reading is in, everything it started is logged.
    let start_log = stand.call_log();
    let start_lines: Vec<&str> = start_log.lines().collect();
    let reads_start = reads(&start_lines);
    // (2) No window.
    let quiet = Duration::from_millis(NOPOLL_QUIET_MS);
    std::thread::sleep(quiet);
    let closed_log = stand.call_log();
    let closed_new: Vec<&str> = closed_log.lines().skip(start_lines.len()).collect();
    // (3) The window opens: its first frame has the focus.
    let ctx = egui::Context::default();
    ui::apply_style(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 900.0));
    let mut sim_t = 0.0f64;
    let mut run_frame = |app: &mut App, focused: bool| {
        sim_t += 0.25;
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(sim_t),
            focused,
            ..Default::default()
        };
        raw.viewports.entry(egui::ViewportId::ROOT).or_default().focused = Some(focused);
        let _ = ctx.run(raw, |c| eframe::App::update(app, c, &mut frame));
    };
    let closed_mark = closed_log.lines().count();
    let before = app.last_update;
    // The window's first frame installs its context in the engine's repaint slot, as
    // `Window::update` does (main.rs); `Window::drop` empties it (the slot was empty in (2)).
    let slot_empty_closed = app.engine.repaint.lock().unwrap_or_else(|e| e.into_inner()).is_none();
    *app.engine.repaint.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
    let opened = Instant::now();
    run_frame(&mut app, true);
    while app.last_update == before && opened.elapsed() < Duration::from_millis(1500) {
        std::thread::sleep(Duration::from_millis(25));
        run_frame(&mut app, true);
    }
    let open_ms = opened.elapsed().as_millis();
    let answered = app.last_update != before;
    let open_log = stand.call_log();
    let open_new: Vec<&str> = open_log.lines().skip(closed_mark).collect();
    let open_reads = reads(&open_new);
    let open_calls = calls(&open_new);
    // (4) Open, focused, nothing happening.
    let idle_mark = open_log.lines().count();
    let idle_from = Instant::now();
    let mut frames = 0usize;
    while idle_from.elapsed() < quiet {
        std::thread::sleep(Duration::from_millis(250));
        run_frame(&mut app, true);
        frames += 1;
    }
    let idle_ms = idle_from.elapsed().as_millis();
    let idle_log = stand.call_log();
    let idle_new: Vec<&str> = idle_log.lines().skip(idle_mark).collect();
    // (5) Open, NOT focused (behind another window), nothing happening.
    let blur_mark = idle_log.lines().count();
    let blur_from = Instant::now();
    let mut blur_frames = 0usize;
    while blur_from.elapsed() < quiet {
        std::thread::sleep(Duration::from_millis(250));
        run_frame(&mut app, false);
        blur_frames += 1;
    }
    let blur_ms = blur_from.elapsed().as_millis();
    let blur_log = stand.call_log();
    let blur_new: Vec<&str> = blur_log.lines().skip(blur_mark).collect();
    *app.engine.repaint.lock().unwrap_or_else(|e| e.into_inner()) = None;
    drop(app);
    let shown = |lines: &[&str]| if lines.is_empty() { "none".to_string() } else { lines.join(" | ") };
    step(
        "nopoll",
        ready
            && reads_start == 1
            && closed_new.is_empty()
            && answered
            && open_reads == 1
            && open_calls == 1
            && idle_new.is_empty()
            && frames >= 20
            && slot_empty_closed
            && blur_new.is_empty()
            && blur_frames >= 20,
        format!(
            "the app's real App and engine on a stand-in, windowless (eframe::Frame::_new_kittest). (1) start: \
             first reading in: {ready}; {reads_start} read(s) (want 1: the detect's own). (2) no window, no \
             frame for {} ms (the old poll's beat was 5.3 s): new log lines: {} (want none). (3) the \
             window opens with the focus: {open_reads} read(s) and {open_calls} call(s) of any kind (want 1 \
             and 1), answered: {answered}, after {open_ms} ms. (4) open, focused, nothing happening, \
             {frames} idle frames 250 ms apart over {idle_ms} ms: new log lines: {} (want none). (5) open, NOT \
             focused, the engine's repaint slot filled as a real window fills it (it was empty while no \
             window existed: {slot_empty_closed}), {blur_frames} idle frames over {blur_ms} ms: new log \
             lines: {} (want none). Nothing reads the monitor on a timer; every read answers \
             a start, an open, a focus regain, Refresh, a write or a picture-mode switch.",
            NOPOLL_QUIET_MS,
            shown(&closed_new),
            shown(&idle_new),
            shown(&blur_new),
        ),
    )
}

/// The single-instance guard's zbus sequence: the user's real app may own
/// `io.github.elienop.SoftKnob` right now, so the probe runs the same claim (DoNotQueue) on a
/// private name and checks both sides of the verdict. The registration with KDE's own watcher
/// cannot be probed here without putting an icon in the user's panel; that stays a live
/// check. `traylate` and `trayslow` register with a watcher staged under a private name.
fn guard_step() -> Step {
    let name = format!("io.github.elienop.SoftKnob.SelfTest-{}", std::process::id());
    match tray::single_instance_probe(&name) {
        Ok(detail) => step("guard", true, detail),
        Err(e) => step("guard", false, e),
    }
}

/// The scan covers EVERY stand-in log (engine phase, mode, queue, order, moderefuse,
/// shutdown, the window phase and the later steps). What no log scan can decide is WHERE a
/// 0x15 line came from, so the profile-path pin is the `profile` step's permit-flag count in
/// the WINDOW log (exactly one line carries --permit-unknown-feature there: the modeback
/// pick); a stored 0x15 routed into an Apply would add a second one and fail THAT step. Here
/// we prove no FORBIDDEN code ever went out anywhere, in any phase.
fn never_sent_step(log: &str) -> Vec<Step> {
    // An ALLOW list, not a deny list: a deny list let a `setvcp 15 99` line through. It
    // covers EVERY stand-in log in the whole run (engine phase, window phase, gesture-events
    // and mode-kept): every `setvcp XX` must have XX in WRITE_APPROVED, or be 15 WITH the
    // --permit-unknown-feature flag and one of the eleven mode values. Anything else - a
    // forbidden code, an unlisted code, a 0x15 without the flag or with a twelfth value - is
    // reported.
    let modes: Vec<u16> = codes::PICTURE_MODES.iter().map(|m| m.value).collect();
    // The list as it stands, printed from the constant itself so the sentence cannot go
    // stale.
    let approved: Vec<String> = codes::WRITE_APPROVED.iter().map(|c| format!("{c:02X}")).collect();
    let mut bad: Vec<String> = Vec::new();
    let mut seen = 0usize;
    for line in log.lines() {
        if line.starts_with("#done") {
            continue; // the stand-in's end-of-call echo, not a new call
        }
        let Some(idx) = line.find("setvcp ") else {
            continue;
        };
        let after = &line[idx + "setvcp ".len()..];
        let mut it = after.split_whitespace();
        let Some(code_tok) = it.next() else {
            bad.push(format!("malformed setvcp line: {line}"));
            continue;
        };
        let val_tok = it.next().unwrap_or("");
        let Ok(code) = u8::from_str_radix(code_tok, 16) else {
            bad.push(format!("unparseable setvcp code {code_tok:?}"));
            continue;
        };
        let value: u16 = val_tok.parse().unwrap_or(u16::MAX);
        seen += 1;
        if code == 0x15 {
            let permitted = line.contains("--permit-unknown-feature");
            let known = modes.contains(&value);
            if !(permitted && known) {
                bad.push(format!("15 {value} without permit+known flag/value pair"));
            }
        } else if !codes::WRITE_APPROVED.contains(&code) {
            bad.push(format!("{code:02X} {value} outside WRITE_APPROVED"));
        }
    }
    vec![step(
        "never-sent",
        bad.is_empty(),
        format!(
            "ALLOW list over EVERY setvcp call in every stand-in log of the whole run ({} \
             calls, all phases): each code is in WRITE_APPROVED ({}), \
             or is 15 WITH --permit-unknown-feature and one of the eleven mode values: {}",
            seen,
            approved.join(" "),
            if bad.is_empty() {
                "no line breaks the list".to_string()
            } else {
                format!("violations: {}", bad.join(", "))
            }
        ),
    )]
}


/// What the window really drew, plus the App state the driver snapshots at marked
/// points. Every snapshot is taken when the state it is about has ARRIVED (a gate on the
/// App's own state), never at a fixed time: an earlier version fired two Applies at fixed
/// times and snapshotted `modeback` inside `applytwice`'s snapshot, so a busy machine turned
/// three steps red.
#[derive(Clone, Default)]
struct FinalState {
    locked: BTreeMap<u8, u16>,
    notice: Option<String>,
    // After an Apply with nothing readable, no profile may be pending.
    idle_after_empty_apply: Option<bool>,
    notice_after_empty_apply: Option<String>,
    pending_none_at_end: Option<bool>,
    // lockshift probes: the page content's start y per situation.
    top_monitor_free: Option<f32>,
    top_monitor_locked: Option<f32>,
    top_profiles: Option<f32>,
    top_screen: Option<f32>,
    top_settings: Option<f32>,
    // fit probe: the drawn sidebar's bottom.
    sidebar_bottom: Option<f32>,
    // lockpause: the paused drag answered (must NOT lock: the monitor moved).
    locked_after_pause_drag: Option<BTreeMap<u8, u16>>,
    vol_after_pause_drag: Option<u16>,
    // profile: the probe profile's second press came while the first was still
    // being applied; the line on screen when the profile finished.
    probe_pending_at_second: Option<bool>,
    probe_finish_notice: Option<String>,
    // lockrule: the refused Contrast drag answered (must lock at 70); the
    // `setvcp 12 65` lines in the log right before the drag and at its answer.
    locked_after_drag: Option<BTreeMap<u8, u16>>,
    lockrule_lines_before: Option<usize>,
    lockrule_lines_after: Option<usize>,
    // lockrule: the line right after "Try again" cleared the Apply's lock.
    cleared_notice: Option<String>,
    // modeback: the mode read back once the LAST pick was answered.
    mode_after_picks: Option<u16>,
    // applytwice: the second press came while the first write was on the bus
    // and the profile still pending; after a re-read queued behind everything, the
    // write lines in the log, the row, and the last line on screen.
    twice_pending_at_second: Option<bool>,
    twice_outstanding_after_second: Option<usize>,
    twice_lines: Option<usize>,
    twice_notice: Option<String>,
    locked_after_twice: Option<BTreeMap<u8, u16>>,
    vol_after_twice: Option<u16>,
    // The pause toggle for the applytwice probe - its write must succeed.
    pause_toggle_ok: Option<bool>,
}

#[derive(Default)]
struct Sink {
    hud_seen: BTreeSet<String>,
    notices: BTreeSet<String>,
    frames: usize,
    last: Option<FinalState>,
}

/// Phase 1, one stage per entry: the EARLIEST time (ms since the window opened) a stage
/// may run. Times only keep the drags' frames apart; every stage that needs a state
/// waits for it (the gates in `Driver::update`), so a slow machine shifts the run right
/// instead of breaking it. The drags go through the App's gesture API
/// (`drag_begin`/`drag_preview`/`drag_end`), called DIRECTLY; the pointer-to-widget
/// wiring is the windowless `gestures` step's job.
const STAGES_MS: [u64; 32] = [
    300, 340, 620, 800, // empty-apply (+ snapshot), Refresh(=detect), -, top-free (GATED)
    1500, 1520, 1540, 1560, 1580, 1650, // move: begin + 5 previews + release
    2000, 2020, 2040, 2060, // lockpause drag: begin + 4 previews (95,90,85,80)
    2210, 2230, 2250, 2270, 2300, // ... 150 ms STILLNESS (over SETTLE) ... 82,85,83,80, release
    2600, // snapshot: the pause drag's answer arrived (GATED)
    2700, 2710, // Profiles, top_profiles
    2800, 2830, // Apply twice in ONE frame (the second does nothing), -
    3300, 3400, 3420, // Monitor, top-locked (GATED: Apply finished), Try again
    3500, 3530, 3560, 3600, // contrast drag begin (+ log count) + 3 previews, release
    3750, // snapshot: the drag's lock (GATED)
];
/// The preview values of the paused drag: four values before the pause and four after, 20 ms
/// apart within each burst, 150 ms of stillness between the bursts. A drag that wrote live and
/// merged at the pause would split in two (two `setvcp 62 80` lines) and judge the second
/// answer against the first - a false lock. The drag writes NOTHING until release (the pattern
/// LG's program uses), so the log holds exactly one line, judged against the monitor's number
/// from before the drag.
const PAUSE_DRAG_VALUES: [u16; 8] = [95, 90, 85, 80, 82, 85, 83, 80];
/// Phase 2 starts only when phase 1 is through, each stage at least 120 ms after
/// the last.
const STAGES2_MS: [u64; 12] = [
    4000, // 0: Screen
    4010, // 1: top_screen
    4100, // 2: modeback picks: Gamer 1, then back to Calibration 2, same frame
    4200, // 3: modeback snapshot (GATED: the last pick answered)
    4300, // 4: Advanced
    4400, 4410, // 5/6: Settings, top_settings
    4550, // 7: fit snapshot + turn the `pause` toggle ON (write verified)
    4700, // 8: Apply "twice" #1
    4710, // 9: Apply "twice" #2 (GATED: #1's write is on the bus, the profile pending)
    4720, // 10: queue a re-read behind everything (GATED: the profile finished)
    4730, // 11: snapshot (GATED: that re-read answered)
];

struct Driver {
    app: App,
    sink: Arc<Mutex<Sink>>,
    empty_apply_done: bool,
    started: Instant,
    stage: usize,
    stage2: usize,
    stage2_floor: u64,
    /// Like `stage2_floor`, but for phase-1 stages. A 15 ms floor
    /// after every stage lets the window PAINT a frame in between, so a
    /// drag's intermediate numbers ("Brightness 62", "Brightness 60") are
    /// really drawn - the number following the finger is hud evidence, not a
    /// struct claim.
    floor: u64,
    ended: bool,
    /// The stand-in's private folder: stage 2-7 turns its `pause` toggle on,
    /// through the same verified `set_toggle` rule as phase A.
    state_dir: std::path::PathBuf,
    /// The stand-in's call log, read mid-run by the gates that wait for a write to
    /// be ON THE BUS (its line is written when the call starts).
    log_path: std::path::PathBuf,
    /// `App::last_update` when stage 2-10 queued its re-read.
    reread_mark: Option<Option<Instant>>,
}

impl Driver {
    fn snapshot(&mut self, set: impl FnOnce(&mut FinalState)) {
        let mut sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        let last = sink.last.get_or_insert_with(FinalState::default);
        set(last);
    }

    fn log_lines(&self, needle: &str) -> usize {
        calls_containing(&std::fs::read_to_string(&self.log_path).unwrap_or_default(), needle)
    }
}

impl eframe::App for Driver {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let t = self.started.elapsed().as_millis() as u64;
        // ---- stage machine -----------------------------------------------------
        // One stage per frame (the floor), so every intermediate state is painted.
        // The gates below, not wall-clock luck, decide when a stage that needs a
        // state may run.
        while self.stage < STAGES_MS.len() && t >= STAGES_MS[self.stage] && t >= self.floor {
            if !self.run_stage() {
                break;
            }
            self.stage += 1;
            self.floor = t + 15;
        }
        // Phase 2 waits for phase 1: on a slow machine phase 1's gated stages run late, and
        // interleaved phases would mix up page switches. A floor of
        // 120 ms after every phase-2 action keeps each one on its own frames.
        while self.stage >= STAGES_MS.len()
            && self.stage2 < STAGES2_MS.len()
            && t >= STAGES2_MS[self.stage2]
            && t >= self.stage2_floor
        {
            if !self.run_stage2() {
                break;
            }
            self.stage2 += 1;
            self.stage2_floor = t + 120;
        }
        // The window stays up until every stage has really run: each snapshot is
        // gated on the state it asserts, so a slow machine shifts the run right
        // rather than losing evidence. The hard cap only fires when a gate never
        // passed (a genuine failure, which the steps then report red).
        if !self.ended
            && ((self.stage >= STAGES_MS.len() && self.stage2 >= STAGES2_MS.len()) || t >= 90_000)
        {
            self.app.shot_after = Some(self.app.frame() + 2);
            self.ended = true;
        }
        self.app.update(ctx, frame);

        let mut sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        for line in &self.app.hud {
            sink.hud_seen.insert(line.clone());
        }
        if let Some(notice) = &self.app.notice {
            sink.notices.insert(notice.clone());
        }
        sink.frames = self.app.frame();
        let last = sink.last.get_or_insert_with(FinalState::default);
        last.locked = self.app.locked.clone();
        last.notice = self.app.notice.clone();
        last.pending_none_at_end = Some(self.app.pending_profile.is_none());
        // The scripted run repaints continuously (a TEST window only - the real
        // app idles at 250 ms): the floors above then land each stage on its own
        // painted frame.
        ctx.request_repaint();
    }
}

/// The Driver's stages: one method per scene of the scripted run (`STAGES_MS`,
/// `STAGES2_MS`), called from `update` once per stage.
impl Driver {
    /// Runs phase 1's current stage (`self.stage`); `false` while its gate has not passed,
    /// so it runs again on a later frame.
    fn run_stage(&mut self) -> bool {
        match self.stage {
            0..=3 => self.stage_first_read(),
            4..=9 => self.stage_move_drag(),
            10..=19 => self.stage_pause_drag(),
            20..=26 => self.stage_profile_apply(),
            27..=31 => self.stage_lockrule_drag(),
            _ => true,
        }
    }

    /// Phase 1, stages 0-3: the Apply with nothing read, the first read, and the page's
    /// top with nothing locked. `false` while a stage's gate has not passed.
    fn stage_first_read(&mut self) -> bool {
        match self.stage {
            0 => {
                // Race-proof: clear every reading and apply the profile.
                // Every write must be skipped ("a row whose value is unknown
                // cannot write"), so the Apply completes at once with a plain
                // notice and leaves nothing pending - checked in this same
                // frame, before anything else can run.
                self.app.values.clear();
                self.app.desired.clear();
                self.app.apply_profile(0);
                self.empty_apply_done = true;
                let idle = self.app.pending_profile.is_none();
                let notice = self.app.notice.clone();
                self.snapshot(|l| {
                    l.idle_after_empty_apply = Some(idle);
                    l.notice_after_empty_apply = notice;
                });
            }
            // The first read: with no monitor known yet, a Refresh IS a
            // detect (engine.rs), like a failed start being recoverable.
            1 => self.app.engine.send(crate::engine::Job::Refresh),
            2 => {}
            3 => {
                // GATE: the rows are drawn (a reading is in); the last painted
                // frame already used it (`App::update` drains before painting).
                if self.app.values.get(&0x10).and_then(|r| r.current).is_none() {
                    return false;
                }
                let y = self.app.page_top_y;
                self.snapshot(|l| l.top_monitor_free = Some(y));
            }
            _ => {}
        }
        true
    }

    /// Phase 1, stages 4-9: the `move` drag. `false` while its gate has not passed.
    fn stage_move_drag(&mut self) -> bool {
        // move: a drag through the App's gesture API: press, five
        // values 20 ms apart, release 70 ms after the last. One write,
        // with the LAST value (the release write), at drag end.
        if self.stage == 4
            && self.app.values.get(&0x10).and_then(|r| r.current).is_none()
        {
            return false;
        }
        match self.stage {
            4 => {
                self.app.drag_begin(0x10);
                self.app.drag_preview(0x10, 62);
            }
            5 => self.app.drag_preview(0x10, 61),
            6 => self.app.drag_preview(0x10, 60),
            7 => self.app.drag_preview(0x10, 58),
            8 => self.app.drag_preview(0x10, 57),
            _ => self.app.drag_end(0x10),
        }
        true
    }

    /// Phase 1, stages 10-19: the `lockpause` drag and its answer. `false` while a gate has
    /// not passed.
    fn stage_pause_drag(&mut self) -> bool {
        match self.stage {
            // lockpause: one Volume drag with 150 ms of STILLNESS in the middle - longer than
            // the engine's 60 ms settle, so a write-live-then-merge drag would split into TWO
            // writes and judge the second against the first: a false lock. The drag writes
            // once, at release.
            10..=18 => {
                if self.stage == 10
                    && self.app.values.get(&0x62).and_then(|r| r.current).is_none()
                {
                    return false;
                }
                match self.stage {
                    10 => {
                        self.app.drag_begin(0x62);
                        self.app.drag_preview(0x62, PAUSE_DRAG_VALUES[0]);
                    }
                    11..=13 => self.app.drag_preview(0x62, PAUSE_DRAG_VALUES[self.stage - 10]),
                    _ if self.stage == 18 => self.app.drag_end(0x62),
                    _ => self.app.drag_preview(0x62, PAUSE_DRAG_VALUES[self.stage - 10]),
                }
            }
            19 => {
                // GATE: the paused drag must be ANSWERED: its one write's answer
                // ends the gesture and releases the number on screen (accepted or
                // wrongly locked - both end the round trip).
                let answered = !self.app.gestures.contains_key(&0x62)
                    && !self.app.desired.contains_key(&0x62);
                if !answered {
                    return false;
                }
                let locked = self.app.locked.clone();
                let vol = self.app.reading(0x62);
                self.snapshot(|l| {
                    l.locked_after_pause_drag = Some(locked);
                    l.vol_after_pause_drag = vol;
                });
            }
            _ => {}
        }
        true
    }

    /// Phase 1, stages 20-26: the probe profile's Apply (pressed twice in one frame), its
    /// finish on the Monitor page, and "Try again". `false` while a gate has not passed.
    fn stage_profile_apply(&mut self) -> bool {
        match self.stage {
            20 => self.app.goto(Page::Profiles),
            21 => {
                let y = self.app.page_top_y;
                self.snapshot(|l| l.top_profiles = Some(y));
            }
            22 => {
                // Apply pressed twice while the profile is still
                // being applied - here in ONE frame, so "still being applied"
                // does not depend on how fast the machine is. The second press
                // must send nothing (`profile` counts the lines).
                self.app.apply_profile(0);
                let pending = self.app.pending_profile.is_some();
                self.app.apply_profile(0);
                self.snapshot(|l| l.probe_pending_at_second = Some(pending));
            }
            23 => {}
            24 => self.app.goto(Page::Monitor),
            25 => {
                // GATE: the Apply has finished (its finish notice is up) and
                // Contrast is locked by it - the state this snapshot is about.
                if self.app.pending_profile.is_some() || !self.app.locked.contains_key(&0x12) {
                    return false;
                }
                let y = self.app.page_top_y;
                let notice = self.app.notice.clone();
                self.snapshot(|l| {
                    l.top_monitor_locked = Some(y);
                    l.probe_finish_notice = notice;
                });
            }
            // The user presses "Try again" before trying the slider again.
            26 => {
                self.app.clear_locks();
                let text = self.app.notice.clone();
                self.snapshot(|l| l.cleared_notice = text);
            }
            _ => {}
        }
        true
    }

    /// Phase 1, stages 27-31: the `lockrule` drag and its lock. `false` while its gate has
    /// not passed.
    fn stage_lockrule_drag(&mut self) -> bool {
        match self.stage {
            // lockrule: a drag Contrast refuses (69, 67, 65) through the
            // gesture API. "Before" is the monitor's own number captured at
            // drag start (70), so this drag must end Locked.
            27..=30 => {
                match self.stage {
                    27 => {
                        let before = self.log_lines("setvcp 12 65");
                        self.snapshot(|l| l.lockrule_lines_before = Some(before));
                        self.app.drag_begin(0x12);
                        self.app.drag_preview(0x12, 69);
                    }
                    28 => self.app.drag_preview(0x12, 67),
                    29 => self.app.drag_preview(0x12, 65),
                    _ => self.app.drag_end(0x12),
                }
            }
            31 => {
                // GATE: wait for the drag's answer (this is the very state
                // the step asserts; if a drag never locks, this stage never
                // fires and the deadline reports the step red).
                if !self.app.locked.contains_key(&0x12) {
                    return false;
                }
                let locked = self.app.locked.clone();
                let after = self.log_lines("setvcp 12 65");
                self.snapshot(|l| {
                    l.locked_after_drag = Some(locked);
                    l.lockrule_lines_after = Some(after);
                });
            }
            _ => {}
        }
        true
    }

    /// Runs phase 2's current stage (`self.stage2`); `false` while its gate has not passed,
    /// so it runs again on a later frame.
    fn run_stage2(&mut self) -> bool {
        match self.stage2 {
            0 => self.app.goto(Page::Screen),
            1 => {
                let y = self.app.page_top_y;
                self.snapshot(|l| l.top_screen = Some(y));
            }
            // modeback: reading Calibration 2 (0x13), click Gamer 1, then click BACK to
            // Calibration 2 while the first pick is still pending (same frame). Comparing
            // against the reading only would drop the take-back and end the panel in
            // Gamer 1.
            2 => {
                self.app.pick_picture_mode(0x2D);
                self.app.pick_picture_mode(0x13);
            }
            3 => {
                // GATE (modeback gets its own snapshot): the LAST pick has
                // been answered - `desired` keeps 0x15 until the answer for
                // the newest pick arrives.
                if self.app.desired.contains_key(&0x15) {
                    return false;
                }
                let mode = self.app.reading(0x15);
                self.snapshot(|l| l.mode_after_picks = mode);
            }
            4 => self.app.goto(Page::Advanced),
            5 => self.app.goto(Page::Settings),
            6 => {
                let y = self.app.page_top_y;
                self.snapshot(|l| l.top_settings = Some(y));
            }
            7 => {
                let bottom = self.app.sidebar_bottom;
                // Turn the pause on - loudly, through a checked write.
                let ok = std::fs::write(self.state_dir.join("pause"), "").is_ok();
                self.snapshot(|l| {
                    l.sidebar_bottom = Some(bottom);
                    l.pause_toggle_ok = Some(ok);
                });
                if !ok {
                    return false; // keeps the floor honest; the steps report it
                }
            }
            // applytwice: Apply the "twice" profile (Volume 95)
            // and press Apply again while its write is ON THE BUS (the
            // stand-in has logged `setvcp 62 95`; with `pause` it takes a
            // second, and its read-back another). The second press must send
            // nothing. Because #1 has already left the engine's queue, a
            // second write could not be merged into it: if one were sent, the
            // log would hold two lines.
            8 => self.app.apply_profile(1),
            9 => {
                if self.log_lines("setvcp 62 95") == 0 {
                    return false;
                }
                let pending = self.app.pending_profile.is_some();
                self.app.apply_profile(1);
                let outstanding = self.app.gestures.get(&0x62).map(|g| g.outstanding);
                self.snapshot(|l| {
                    l.twice_pending_at_second = Some(pending);
                    l.twice_outstanding_after_second = outstanding;
                });
            }
            10 => {
                // GATE: the profile finished. Then queue a re-read: the engine
                // takes jobs in order, so when ITS values arrive every write
                // queued before it - a second Apply's included - has been
                // written and answered.
                if self.app.pending_profile.is_some() {
                    return false;
                }
                self.reread_mark = Some(self.app.last_update);
                self.app.engine.send(crate::engine::Job::Refresh);
            }
            11 => {
                // GATE: the re-read answered.
                let mark = self.reread_mark.unwrap_or(None);
                if self.app.last_update == mark {
                    return false;
                }
                let lines = self.log_lines("setvcp 62 95");
                let locked = self.app.locked.clone();
                let vol = self.app.reading(0x62);
                let notice = self.app.notice.clone();
                self.snapshot(|l| {
                    l.twice_lines = Some(lines);
                    l.twice_notice = notice;
                    l.locked_after_twice = Some(locked);
                    l.vol_after_twice = vol;
                });
            }
            _ => {}
        }
        true
    }
}

fn window_step(stand: &StandIn) -> Vec<Step> {
    let engine = Engine::start(stand.programs.clone());
    // The check window works on the stand-in folder's store, never the user's
    // real ~/.config/softknob/profiles.json or autostart entry.
    let paths = AppPaths {
        profiles: stand.dir().join("profiles.json"),
        autostart: stand.dir().join("io.github.elienop.SoftKnob.desktop"),
    };
    let mut app = App::new(
        engine,
        Arc::new(Mutex::new(std::collections::VecDeque::<tray::TrayCmd>::new())),
        paths,
    );
    // Profile 0, "probe": an input source (as an older build or a hand edit
    // could), AND a picture-mode entry (the profile path is exactly
    // where 0x15 must never go), brightness, contrast (refused -> the row
    // locks), and Volume 90 (moved from 80 - applied, never "kept").
    // diagnostics=true so the driver can reach the Diagnostics tab.
    // Profile 1, "twice": Volume only, for the applytwice probe below.
    let mut values: BTreeMap<u16, u16> = BTreeMap::new();
    values.insert(0x15, 0x12); // Calibration 1: must never go out
    values.insert(0x60, 0x11); // HDMI-1: must never go out
    values.insert(0x10, 80); // brightness: must go out once
    values.insert(0x12, 65); // contrast: the stand-in keeps 70 -> the row locks
    values.insert(0x62, 90); // volume: the stand-in keeps 90 (like the real Volume) - applied
    let mut values_twice: BTreeMap<u16, u16> = BTreeMap::new();
    values_twice.insert(0x62, 95);
    app.profiles = Store {
        profiles: vec![
            Profile { name: "probe".into(), values },
            Profile { name: "twice".into(), values: values_twice },
        ],
        diagnostics: true,
    };

    let sink = Arc::new(Mutex::new(Sink::default()));
    let driver_sink = Arc::clone(&sink);
    let holder: Arc<Mutex<Option<App>>> = Arc::new(Mutex::new(Some(app)));
    let holder_for_create = Arc::clone(&holder);

    let result = eframe::run_native(
        ui::APP_TITLE,
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title(ui::APP_TITLE)
                .with_app_id(tray::APP_BUS_NAME)
                .with_inner_size(ui::WIN_DEFAULT)
                .with_min_inner_size(ui::WIN_MIN)
                // A check must not get in the way of what the person is doing: the
                // window asks not to take focus (egui still reported it focused in
                // 12 of 12 runs).
                .with_active(false),
            ..Default::default()
        },
        Box::new(move |cc| {
            ui::apply_style(&cc.egui_ctx);
            let inner = holder_for_create
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .ok_or("app already running")?;
            // shot_after is set by the Driver once the scripted run is through.
            Ok(Box::new(Driver {
                app: inner,
                sink: Arc::clone(&driver_sink),
                empty_apply_done: false,
                started: Instant::now(),
                stage: 0,
                stage2: 0,
                stage2_floor: 0,
                floor: 0,
                ended: false,
                state_dir: stand.dir().join("state"),
                log_path: stand.dir().join("calls.log"),
                reread_mark: None,
            }))
        }),
    );

    // The same release pass `main` runs before it parks, so this run's closed
    // window does not linger in the compositor for the `close` step to find.
    crate::release_closed_window();
    // The engine was owned by the App; eframe drops the App when the window
    // session ends, and App's Engine::drop (stop flag, no join) lets the worker
    // leave. Give any final ddcutil child its moment, then read the log.
    std::thread::sleep(Duration::from_millis(800));
    let log = stand.call_log();
    let mut sink = std::mem::take(&mut *sink.lock().unwrap_or_else(|e| e.into_inner()));
    let last = sink.last.take().unwrap_or_default();
    let mut out = window_state_steps(result.is_ok(), &log, &sink, &last);
    out.extend(window_drawn_steps(result.is_ok(), &sink, &last));
    out
}

/// The window steps that judge what the scripted run SENT and what the App holds: `move`,
/// `lockpause`, `lockrule`, `applytwice`, `profile`, `modeback`. `window_ran`: the window session
/// ended without an error.
fn window_state_steps(window_ran: bool, log: &str, sink: &Sink, last: &FinalState) -> Vec<Step> {
    let mut out = Vec::new();

    // move: the drag wrote exactly once, with the LAST value, the number on screen
    // followed the preview (the preview values were DRAWN), and the row shows the
    // monitor's number. Brightness writes in the run: this drag's 57 and the probe
    // profile's 80, nothing else.
    let lines_10_57 = calls_containing(log, "setvcp 10 57");
    let lines_10_80 = calls_containing(log, "setvcp 10 80");
    let lines_10_all = calls_containing(log, "setvcp 10 ");
    let shown_57 = sink.hud_seen.iter().any(|h| h == "Brightness 57");
    let followed_finger = sink.hud_seen.iter().any(|h| h == "Brightness 62")
        && sink.hud_seen.iter().any(|h| h == "Brightness 60");
    out.push(step(
        "move",
        window_ran
            && lines_10_57 == 1
            && lines_10_all == lines_10_57 + lines_10_80
            && shown_57
            && followed_finger,
        format!(
            "the App's gesture API (drag_begin/drag_preview/drag_end, called directly, five \
             values 62-61-60-58-57 fed 20 ms apart, then drag_end): exactly {lines_10_57} \
             `setvcp 10 57` line - the release write - and no brightness write in the run other \
             than that and the probe profile's 80 ({lines_10_all} brightness lines, \
             {lines_10_80} of them `10 80`); the drawn number FOLLOWED the preview (the hud \
             shows \"Brightness 62\" and \"Brightness 60\" mid-drag): {followed_finger}; the \
             row drew the monitor's number: {shown_57}. This step calls the gesture functions \
             directly, so it proves their bookkeeping, not the pointer-to-widget path - the \
             `gestures` step feeds real egui events into `row_slider`."
        ),
    ));

    // lockpause: the paused Volume drag went out ONCE and its
    // single answer was judged against the monitor's number from BEFORE the drag.
    let pause_live = last
        .locked_after_pause_drag
        .as_ref()
        .map(|l| !l.contains_key(&0x62))
        .unwrap_or(false);
    let pause_wrong_words = sink
        .notices
        .iter()
        .any(|n| n.contains("kept Volume") || n.contains("Volume kept"));
    let pause_writes = calls_containing(log, "setvcp 62 80");
    out.push(step(
        "lockpause",
        pause_live
            && !pause_wrong_words
            && last.vol_after_pause_drag == Some(80)
            && pause_writes == 1,
        format!(
            "one drag 95-90-85-80 (pause of 150 ms, LONGER than the 60 ms settle) 82-85-83-80 \
             through the App's gesture API (called directly): exactly {pause_writes} `setvcp 62 \
             80` line in the run - the drag's release write and nothing else (a drag that wrote \
             live would split THIS drag at the pause into two writes and judge the second against \
             the first: a false lock; the Apply writes are `62 90`, the twice write `62 95`); the \
             row stayed LIVE in the App's own state: {pause_live}; no notice says the monitor \
             kept Volume: {}; Volume read 80 once the answer was in: {:?} (the stand-in's Volume \
             keeps what it is sent, as the real one did on 2026-12-18)",
            !pause_wrong_words,
            last.vol_after_pause_drag
        ),
    ));

    // lockrule: the refused drag locked Contrast at the monitor's own 70; the
    // bottom bar states the EVENT ("kept at 70"), the rule sentence lives once,
    // in the status line.
    let contrast_locked = last
        .locked_after_drag
        .as_ref()
        .and_then(|l| l.get(&0x12))
        .copied()
        == Some(70);
    let lock_notice = sink
        .notices
        .iter()
        .any(|n| n.contains("The monitor kept Contrast at 70."));
    let old_rule_words = sink
        .notices
        .iter()
        .any(|n| n.contains("Contrast is locked by"));
    let drag_added = match (last.lockrule_lines_before, last.lockrule_lines_after) {
        (Some(b), Some(a)) => Some(a.saturating_sub(b)),
        _ => None,
    };
    let cleared_ok = last.cleared_notice.as_deref()
        == Some("Lock cleared. Change Contrast again to see what the monitor accepts.");
    out.push(step(
        "lockrule",
        contrast_locked
            && lock_notice
            && !old_rule_words
            && drag_added == Some(1)
            && cleared_ok,
        format!(
            "after Try again cleared the Apply's lock (the line said {:?} - it must name the setting, \
             \"Lock cleared. Change Contrast again to see what the monitor accepts.\": {cleared_ok}), a drag Contrast 69-67-65 through the \
             App's gesture API (called directly; the `gestures` step feeds real events) where \
             the stand-in keeps 70, like Calibration 2 on the real panel, ended LOCKED at 70 in \
             the App's own state: {contrast_locked}; the bar reports the event, not the rule: \
             {lock_notice}, and no notice restates the rule as a second lock sentence: \
             {}; `setvcp 12 65` lines the drag itself added, counted in the log right before \
             the drag and at its answer: {drag_added:?} (must be 1)",
            last.cleared_notice,
            !old_rule_words
        ),
    ));

    // applytwice: the second press while the profile is still being
    // applied sends nothing, and the profile's finish notice is the last line shown.
    let twice_live = last
        .locked_after_twice
        .as_ref()
        .map(|l| !l.contains_key(&0x62))
        .unwrap_or(false);
    let twice_last_line_ok = last.twice_notice.as_deref()
        == Some("Profile \u{2018}twice\u{2019} applied.");
    let toggle_ok = last.pause_toggle_ok == Some(true);
    out.push(step(
        "applytwice",
        toggle_ok
            && last.twice_pending_at_second == Some(true)
            && last.twice_outstanding_after_second == Some(1)
            && last.twice_lines == Some(1)
            && twice_last_line_ok
            && twice_live
            && last.vol_after_twice == Some(95),
        format!(
            "the pause toggle write for this probe succeeded (a failed toggle fails the \
             step): {toggle_ok}; Apply on the Volume-95 profile, then Apply again once its write \
             was on the bus (the stand-in had logged it) and the profile still pending: {:?}; \
             right after the second press the row still had {:?} write outstanding (must be 1: \
             the second press added none); after a re-read queued behind everything, the log \
             holds {:?} `setvcp 62 95` line (must be 1 - the first write had left the queue, \
             so a second one could not have been merged into it); the last line shown is {:?} \
             (must be the profile's own finish notice): {twice_last_line_ok}; the row is live: \
             {twice_live}, Volume reads {:?}",
            last.twice_pending_at_second,
            last.twice_outstanding_after_second,
            last.twice_lines,
            last.twice_notice,
            last.vol_after_twice,
        ),
    ));

    // profile: 0x15 and 0x60 never go out, the second press in the same frame
    // sends nothing, and the finish notice - the last line when the profile ends -
    // names only what the lock rule locked.
    let sent_60 = calls_containing(log, "setvcp 60 ");
    let sent_15_stored = calls_containing(log, "setvcp 15 18");
    let sent_15_all = calls_containing(log, "setvcp 15 ");
    let permit_window = calls_containing(log, "--permit-unknown-feature");
    let finish = last.probe_finish_notice.clone().unwrap_or_default();
    let finish_ok = finish == "Profile \u{2018}probe\u{2019}: Contrast kept by Calibration 2.";
    let volume_kept = sink.notices.iter().any(|n| n.contains("Volume kept"));
    let idle_ok = last.idle_after_empty_apply == Some(true);
    let idle_notice_ok = last
        .notice_after_empty_apply
        .as_deref()
        .unwrap_or("")
        .contains("have not been read. Press \u{27F3} to read them, then try again.");
    let pending_clear_ok = last.pending_none_at_end == Some(true);
    out.push(step(
        "profile",
        sent_60 == 0
            && sent_15_stored == 0
            && permit_window == sent_15_all
            && lines_10_80 == 1
            && last.probe_pending_at_second == Some(true)
            && finish_ok
            && !volume_kept
            && idle_ok
            && idle_notice_ok
            && pending_clear_ok,
        format!(
            "the profile file held 0x15=12, 0x60=11, 0x10=80, 0x12=65, 0x62=90; Apply pressed \
             twice in one frame, the second while the first was pending ({:?}): `setvcp 10 80` \
             lines {lines_10_80} (must be 1 - the second press sends nothing); lines for 60: \
             {sent_60} and for the stored mode `15 18`: {sent_15_stored} (both must be 0); \
             every --permit-unknown-feature line is a mode-list pick ({permit_window} of \
             {sent_15_all} `setvcp 15` lines); the line on screen when the profile finished: \
             {finish:?} - it must name Contrast (kept at its own 70) and only Contrast: \
             {finish_ok}; no notice calls Volume kept: {}; an Apply before anything was read \
             completed at once ({idle_ok}, notice ok: {idle_notice_ok}); nothing pending at the \
             end: {pending_clear_ok}",
            last.probe_pending_at_second,
            !volume_kept
        ),
    ));

    // modeback: the last click wins, even when it returns to the mode the panel
    // still reads while another pick is pending. Whether the engine joins the two
    // picks into one write is not asserted: the LAST mode write and the panel's
    // answer are.
    let last_mode_write = log
        .lines()
        .rfind(|l| !l.starts_with("#done") && l.contains("setvcp 15 "))
        .map(|l| l.split("setvcp 15 ").nth(1).unwrap_or("").trim().to_string());
    let switched_cal2 = sink
        .notices
        .iter()
        .any(|n| n.contains("Picture mode switched to Calibration 2"));
    out.push(step(
        "modeback",
        last_mode_write.as_deref() == Some("19") && last.mode_after_picks == Some(0x13) && switched_cal2,
        format!(
            "reading Calibration 2, a pick of Gamer 1 and then back to Calibration 2 while the \
             first pick is pending (same frame): the LAST mode write in the log is {last_mode_write:?} \
             (must be 19 = 0x13); once the newest pick was answered the panel reads {:?} \
             (must be 0x13 = 19); the notice says the mode switched to Calibration 2: \
             {switched_cal2}. Comparing the click against the READING only would ignore the \
             take-back and end the panel in Gamer 1: this step fails there",
            last.mode_after_picks
        ),
    ));
    out
}

/// The window steps that judge what the scripted run DREW: `hud`, `lockmark`, `lockshift`, `fit`.
/// `window_ran`: the window session ended without an error.
fn window_drawn_steps(window_ran: bool, sink: &Sink, last: &FinalState) -> Vec<Step> {
    let mut out = Vec::new();

    // hud: the window drew the information it should - all eleven modes unmarked (the
    // registers dim nothing), the lock line, the Screen tab, and the Diagnostics NOW cells
    // the measurement says (0x45 = empty list, not "not read", not sixteen options).
    let want = [
        // left column: the grouped mode list, current marked, NO dimming marks
        "mode Gamer 1",
        "mode Gamer 2",
        "mode FPS",
        "mode RTS",
        "mode Vivid",
        "mode Reader",
        "mode HDR Effect",
        "mode sRGB",
        "mode Color Weakness",
        "mode Calibration 1",
        "mode Calibration 2",
        "current Calibration 2",
        // Monitor tab columns (one typeface, values on the track's end)
        "Brightness 100",
        "Contrast 70",
        "Sharpness 50",
        "Colour temperature User 1",
        "VRR On",
        "Black stabilizer 50",
        // the lock sentence line with the mode name, and the button that clears the
        // lock under the name that says what it does
        "lockline Contrast",
        "lockbutton Try again",
        // Screen tab (no input row; `screenpage` pins its absence)
        "Volume 90",
        "screen off",
        // the tab's label, as the tab row drew it
        "tab Sound & power",
        // Diagnostics tab: the list registers decode the MEASURED current field (the
        // stand-in replays the measured replies byte-for-byte) with the table rule of
        // LG's program. The NOW cell prints the count: 4D 2, 4E 3, 4F 6, F4 2; 0x45
        // answers current 0000 - an EMPTY list, shown as "empty".
        "4D 2 options",
        "4E 3 options",
        "4F 6 options",
        "F4 2 options",
        "45 empty",
        // There is NO token for 0x2E and none for 0xF0/0xAA: the real panel refuses all
        // three (a read-only probe answered ERR). 0x2E has no row at all; 0xF0 and 0xAA are
        // not polled. The `lgrefresh` step pins that they stay off the poll; no drawn row
        // asserts them.
    ];
    let joined = sink.hud_seen.iter().cloned().collect::<Vec<_>>().join(" | ");
    let missing: Vec<&str> = want.iter().copied().filter(|w| !joined.contains(*w)).collect();
    out.push(step(
        "hud",
        // No frame-count bar that a busy machine can miss - one painted frame per
        // stage is structural (the floors), so that is the bar.
        window_ran && missing.is_empty() && sink.frames >= STAGES_MS.len() + STAGES2_MS.len(),
        format!(
            "the window drew {} lines over the left mode list, Monitor, Screen and Diagnostics \
             tabs across {} frames; rows still missing: {}",
            sink.hud_seen.len(),
            sink.frames,
            if missing.is_empty() { "none".into() } else { missing.join(", ") },
        ),
    ));

    // lockmark: the padlock must be PAINTED inside the row's value zone - a finite rect,
    // left of the number. A padlock painted at x = -infinity (a right-to-left cursor's
    // min.x, egui layout.rs) would pass any check that does not demand a finite rect; the
    // tooltip and screen-reader name would sit there too. The row_line1/draw_lock pair
    // pushes both rects into the hud; this step parses them and checks containment.
    let rect_of = |prefix: &str| -> Option<(f32, f32, f32, f32)> {
        let line = sink.hud_seen.iter().find(|h| h.starts_with(prefix))?;
        let nums: Vec<f32> = line
            .rsplit_once(' ')?
            .1
            .split(',')
            .filter_map(|t| t.trim().parse::<f32>().ok())
            .collect();
        if nums.len() == 4 {
            Some((nums[0], nums[1], nums[2], nums[3]))
        } else {
            None
        }
    };
    let zone = rect_of("valuezone Contrast ");
    let mark = rect_of("lockmark Contrast ");
    let mark_ok = match (zone, mark) {
        (Some(z), Some(m)) => {
            let finite = [z.0, z.1, z.2, z.3, m.0, m.1, m.2, m.3].iter().all(|v| v.is_finite());
            finite
                && m.0 >= z.0
                && m.2 <= z.2 + 1.0
                && m.1 >= z.1 - 1.0
                && m.3 <= z.3 + 1.0
                && (m.2 - m.0) <= 24.0
                && (m.3 - m.1) <= 24.0
        }
        _ => false,
    };
    out.push(step(
        "lockmark",
        mark_ok,
        format!(
            "with Contrast locked on the Monitor tab, the padlock's ALLOCATED rect is {mark:?} \
             and the row's value zone is {zone:?}: finite and inside the zone: {mark_ok}. This \
             proves the mark is laid out inside the value zone (a paint at x = -infinity \
             fails it); it does NOT prove ink was painted there - that is \
             the `gestures` step, which finds an actual padlock shape in FullOutput.shapes"
        ),
    ));

    // lockshift: a lock appearing moves nothing, and every tab's content
    // starts at one height.
    let same = |a: Option<f32>, b: Option<f32>| match (a, b) {
        (Some(x), Some(y)) => (x - y).abs() < 0.5,
        _ => false,
    };
    let free_locked = same(last.top_monitor_free, last.top_monitor_locked);
    let all_tabs = last.top_monitor_free.is_some()
        && same(last.top_monitor_free, last.top_profiles)
        && same(last.top_monitor_free, last.top_screen)
        && same(last.top_monitor_free, last.top_settings);
    // A slider's rail has ONE geometry, free or locked, and it runs the column's
    // width less the 2 px inset: Contrast's rail (seen free, then locked) and Brightness's
    // (always free) are the same two x values, and those values sit 2 px inside the column the
    // number is right-aligned on (the value zone's right edge, less the column's 336 px).
    let rails_of = |label: &str| -> Vec<(f32, f32, f32, f32)> {
        let prefix = format!("slider-rect {label} ");
        sink.hud_seen
            .iter()
            .filter(|h| h.starts_with(&prefix))
            .filter_map(|h| {
                let n: Vec<f32> = h[prefix.len()..]
                    .split(',')
                    .filter_map(|t| t.trim().parse().ok())
                    .collect();
                (n.len() == 4).then(|| (n[0], n[1], n[2], n[3]))
            })
            .collect()
    };
    let contrast_rails = rails_of("Contrast");
    let bright_rails = rails_of("Brightness");
    let rail_ok = match (contrast_rails.as_slice(), bright_rails.as_slice(), zone) {
        ([c], [b], Some(z)) => {
            let col_right = z.2;
            let col_left = col_right - ui::COL_W;
            (c.0 - b.0).abs() < 0.6
                && (c.2 - b.2).abs() < 0.6
                && (b.0 - (col_left + 2.0)).abs() < 0.6
                && (b.2 - (col_right - 2.0)).abs() < 0.6
        }
        _ => false,
    };
    out.push(step(
        "lockshift",
        free_locked && all_tabs && rail_ok,
        format!(
            "the Monitor page's first row starts at y {:?} with nothing locked and y {:?} while \
             Contrast is locked - identical: {free_locked}; Profiles/Settings/Screen all start \
             at the same y too ({:?} / {:?} / {:?}): {all_tabs}. A page that moves when a lock \
             appears, or differs between tab kinds, fails here; \
             the slider's rail is the same two x values locked or free (Contrast {contrast_rails:?} \
             against Brightness {bright_rails:?}), 2 px inside the column the number ends on \
             ({zone:?}): {rail_ok} - fails if a locked slider is drawn over the full column or the \
             free one is pulled in again",
            last.top_monitor_free,
            last.top_monitor_locked,
            last.top_profiles,
            last.top_screen,
            last.top_settings
        ),
    ));

    // fit: the sidebar's drawn bottom from the layout, inside the minimum window including
    // the frame's top 16 px and the 40 px bottom clearance for the bar.
    let bottom_ok = match last.sidebar_bottom {
        Some(b) => b + 56.0 <= ui::WIN_MIN[1],
        None => false,
    };
    out.push(step(
        "fit",
        bottom_ok,
        format!(
            "the drawn sidebar's content ends at y {:?}; plus the 16 px top margin and the 40 px \
             the bottom bar reserves inside the sidebar's frame, that is {} px, inside the \
             minimum window height of {} px - every mode, including Calibration 2, fits at the \
             minimum.",
            last.sidebar_bottom,
            last.sidebar_bottom
                .map(|b| (b + 56.0).ceil() as i32)
                .unwrap_or(-1),
            ui::WIN_MIN[1] as i32
        ),
    ));
    out
}

/// A WINDOWLESS step that feeds REAL egui pointer and key
/// events into the page exactly as egui delivers them (`egui::Context::run` +
/// `RawInput.events`, context.rs:802) and counts the stand-in's writes. The other drag
/// steps call the gesture API (`drag_begin`/`drag_preview`/`drag_end`) directly, so they
/// never run the wiring in `row_slider` that decides WHEN those are called. This step
/// drives that wiring, so it goes red when: per-frame drag writes come back,
/// a release that arrives WITH a pointer move is not treated as the drag's end,
/// Escape stops cancelling a drag, the padlock loses its shackle or its
/// body, or `.step_by(1.0)` is removed. The presses land inside the
/// slider's own rect (the row publishes it), and the "nothing sent while held" check
/// reads the App's own state instead of waiting on the clock.
fn gesture_events_step(stand: &StandIn) -> Step {
    let engine = Engine::start(stand.programs.clone());
    engine.send(Job::Detect);
    let paths = AppPaths {
        profiles: stand.dir().join("profiles.json"),
        autostart: stand.dir().join("io.github.elienop.SoftKnob.desktop"),
    };
    let mut app = App::new(
        engine,
        Arc::new(Mutex::new(std::collections::VecDeque::<tray::TrayCmd>::new())),
        paths,
    );
    app.goto(Page::Monitor);

    let ctx = egui::Context::default();
    ui::apply_style(&ctx);
    ctx.set_pixels_per_point(1.0);
    let screen =
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(ui::WIN_DEFAULT[0], ui::WIN_DEFAULT[1]));
    let mut rig = GestureRig { app, ctx, screen, sim_t: 0.0_f64, stand };

    // Warm up until the Brightness slider is drawn interactive.
    let (brect, last_hud) = gesture_warm_up(&mut rig);
    // The slider's own egui id, from the same hud line, used to confirm Tab focus.
    let brightness_id = hud_id(&last_hud, "slider-id Brightness");
    let (rx0, ry0, rx1, ry1) = match brect {
        Some(r) => r,
        None => {
            return step(
                "gestures",
                false,
                format!(
                    "no Brightness slider drawn. shown(0x10)={:?} values_has_10={} hud: {}",
                    rig.app.shown(0x10),
                    rig.app.values.contains_key(&0x10),
                    last_hud.join(" | ")
                ),
            );
        }
    };
    let mid_y = (ry0 + ry1) / 2.0;
    // 6 px inside the slider's own right edge (the rect is the slider's, not its
    // column slot's, so the press needs no help from egui's aim radius).
    let x_hi = rx1 - 6.0;
    let x_mid = (rx0 + rx1) / 2.0;

    let DragSeen {
        base,
        held,
        during,
        before_release,
        at_release,
        release_ok,
        colour_ok,
        drag_total,
        released_value_sent,
        drag_ok,
    } = gesture_drag(&mut rig, x_hi, mid_y);
    let click_ok = gesture_track_click(&mut rig, x_mid, mid_y);
    let ArrowsSeen { start, focus_ids, phase, arrow_ok } = gesture_arrows(&mut rig, brightness_id);
    let EscapeSeen { preview_while_held, monitor_before, esc_state, esc_writes, escape_ok } =
        gesture_escape(&mut rig, x_mid, mid_y);
    let PadlockSeen {
        padlock_in_shapes,
        ink_height,
        tooltip_after_release,
        padlock_hovered,
        padlock_tooltip,
    } = gesture_padlock(&mut rig);

    // (4b) the padlock is as tall as the 16 px digits beside it (ink 11.5 px
    // from the shackle's top to the body's bottom; an earlier, taller mark was 14).
    let height_ok = ink_height.is_some_and(|h| (10.5..=12.5).contains(&h));

    let ColumnsSeen { dropdown_word, dropdown_colours, dropdown_ok, mark_b, mark_c, column_ok } =
        gesture_locked_columns(&mut rig);
    let (rule_ok, header_ok) = gesture_diagnostics_header(&mut rig);

    // (7) an open dropdown takes the app's corner, border and fill - egui's
    // fifth widget state, `widgets.open`, is themed like the other four.
    let open_style = rig.ctx.style().visuals.widgets.open;
    let open_ok = open_style.corner_radius == egui::CornerRadius::same(ui::RADIUS)
        && open_style.bg_stroke.color == ui::palette::BORDER
        && open_style.weak_bg_fill == ui::palette::PRESSED;

    let (bar_lines, bar_ok, bar_opacity) = gesture_bar_full_strength(&mut rig);
    let (try_ok, try_frame, try_help) = gesture_try_again(&mut rig);

    let all_ok = drag_ok
        && click_ok
        && try_ok
        && arrow_ok
        && escape_ok
        && padlock_in_shapes
        && colour_ok
        && height_ok
        && !tooltip_after_release
        && column_ok
        && header_ok
        && open_ok
        && bar_ok
        && try_help
        && padlock_hovered
        && !padlock_tooltip
        && dropdown_ok
        && rule_ok;
    step(
        "gestures",
        all_ok,
        format!(
            "drove the real row_slider through egui::Context::run with pointer+key events (not \
             the gesture API), pressing inside the slider's own rect: a held drag had \
             (drag, writes outstanding) = {held:?} (must be (true, 0)) and {} writes in the log \
             vs base {}; the release came WITH a pointer move and left (number on screen, \
             writes outstanding) = {at_release:?} against {before_release:?} before it (one \
             write, of the release position's value, still shown) -> {release_ok}; that value \
             reached the log: {released_value_sent}; {} writes in all at release -> {drag_ok}; \
             track click exactly one -> {click_ok}; five arrow presses gave last writes \
             {phase:?} stepping down by one from {start} (Tab focus ids seen: {focus_ids:?}) -> \
             {arrow_ok}; Escape while dragging (preview {preview_while_held:?}, monitor \
             {monitor_before:?}) left (gesture kept, number pending, number shown) = \
             {esc_state:?} and {esc_writes} writes -> {escape_ok}; a padlock with BOTH its \
             shackle and its body painted inside the locked Contrast row -> \
             {padlock_in_shapes}; the number was bright while held and grey from the \
             release until the answer -> {colour_ok}; the padlock's ink is {ink_height:?} px \
             tall (the digits' own height, 10.5-12.5) -> {height_ok}; three simulated seconds of \
             pointer stillness over the control that just locked opened no tooltip -> {}; \
             with Brightness (100) and Contrast (70) both locked the padlocks' right edges are \
             {:?} / {:?} and the 3-digit row's gap is 8 px + the digits (fixed column) -> \
             {column_ok}; Diagnostics scrolled by wheel kept its tab row and column headings \
             in place while the rows moved up -> {header_ok}; the open-dropdown style has \
             the 6 px corner, the control border and the pressed fill -> {open_ok}; the bottom \
             bar's divider line is painted ({} times over eight simulated frames) in its own \
             (40,40,46) every time, lowest red channel {bar_opacity:?}, which is what no fade-in \
             means -> {bar_ok}; the status line's \"Try again\" has a resting frame (CONTROL fill, \
             BORDER stroke, 24 px tall) around its words -> {try_ok} ({try_frame:?}); three seconds of stillness on \"Try again\" \
             opened its one-line hover text -> {try_help}; three seconds of stillness on \
             the padlock itself (pointer put there: {padlock_hovered}) opened no hover text at all \
             -> {}; a locked dropdown's value ({dropdown_word:?}) is painted in {dropdown_colours:?} \
             - the app's full-strength text colour, as readable as a locked slider's number \
             -> {dropdown_ok}; the Diagnostics header carries its 1 px border-colour rule on its \
             bottom edge -> {rule_ok}. Red if \
             per-frame drag writes return, if the release-with-move frame is not the drag's end, \
             if Escape stops cancelling, if draw_lock stops painting either part of the padlock \
             or draws it taller than the digits, or if `.step_by(1.0)` is removed; and for each \
             other item above when the code that gives it is taken out.",
            during,
            base,
            drag_total,
            !tooltip_after_release,
            mark_b.map(|m| m.2),
            mark_c.map(|m| m.2),
            bar_lines.len(),
            !padlock_tooltip,
        ),
    )
}

/// `gestures`' windowless page: the App, egui's context, the screen and the simulated clock, and
/// the stand-in whose log counts the writes.
struct GestureRig<'a> {
    app: App,
    ctx: egui::Context,
    screen: egui::Rect,
    sim_t: f64,
    stand: &'a StandIn,
}

impl GestureRig<'_> {
    /// One frame: pump answers, feed events, paint the page as `update` does. A method on the
    /// rig, so each call borrows `app` only for that call (a closure holding `&mut app` would
    /// block reading app state between gestures).
    fn frame(&mut self, events: Vec<egui::Event>) -> (egui::FullOutput, Vec<String>) {
        run_page_frame(&mut self.app, &self.ctx, self.screen, &mut self.sim_t, events)
    }

    /// CALL lines of the stand-in's log holding `needle`, now.
    fn count(&self, needle: &str) -> usize {
        calls_containing(&self.stand.call_log(), needle)
    }
}

/// A rect as a page frame publishes it in its hud: min x, min y, max x, max y.
type HudRect = (f32, f32, f32, f32);

/// The rect a page frame published in its hud: the four numbers after `label`.
fn hud_rect(hud: &[String], label: &str) -> Option<HudRect> {
    hud.iter().find_map(|h| {
        let rest = h.strip_prefix(label)?.trim_start();
        let mut it = rest.split(',');
        let a = it.next()?.parse().ok()?;
        let b = it.next()?.parse().ok()?;
        let c = it.next()?.parse().ok()?;
        let d = it.next()?.parse().ok()?;
        Some((a, b, c, d))
    })
}

/// The egui id a page frame published in its hud: the number after `label`.
fn hud_id(hud: &[String], label: &str) -> Option<u64> {
    hud.iter()
        .find_map(|h| h.strip_prefix(label)?.split_whitespace().next()?.parse().ok())
}

/// The event egui gets for a primary-button press at `pos`.
fn primary_press(pos: egui::Pos2) -> egui::Event {
    egui::Event::PointerButton {
        button: egui::PointerButton::Primary,
        pos,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    }
}

/// The event egui gets for a primary-button release at `pos`.
fn primary_release(pos: egui::Pos2) -> egui::Event {
    egui::Event::PointerButton {
        button: egui::PointerButton::Primary,
        pos,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// `gestures`' warm-up: frames until the Brightness slider is drawn interactive. Answers its
/// rect (`None` if it never was) and the last frame's hud.
fn gesture_warm_up(rig: &mut GestureRig) -> (Option<HudRect>, Vec<String>) {
    let mut brect = None;
    let mut last_hud: Vec<String> = Vec::new();
    // The engine runs each ddcutil call as a child process, so give the first
    // detect+read real time (the fake is quick, but it is still an async round trip).
    for _ in 0..300 {
        let (_o, hud) = rig.frame(vec![]);
        last_hud = hud;
        if rig.app.shown(0x10).is_some() {
            brect = hud_rect(&last_hud, "slider-rect Brightness");
            if brect.is_some() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    (brect, last_hud)
}

/// What `gestures` (1) saw: a held drag with a pause, released with a pointer move.
struct DragSeen {
    base: usize,
    held: Option<(bool, usize)>,
    during: usize,
    before_release: Option<u16>,
    at_release: (Option<u16>, Option<usize>),
    release_ok: bool,
    colour_ok: bool,
    drag_total: usize,
    released_value_sent: bool,
    drag_ok: bool,
}

/// `gestures` (1) on the Brightness slider at height `mid_y`, starting `x_hi`.
fn gesture_drag(rig: &mut GestureRig, x_hi: f32, mid_y: f32) -> DragSeen {
    // (1) drag with a pause, released WITH a pointer move: nothing queued while held,
    // exactly one write at release, carrying the release position's value.
    let base = rig.count("setvcp 10 ");
    let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(x_hi, mid_y)), primary_press(egui::pos2(x_hi, mid_y))]);
    for dx in [8.0f32, 20.0, 34.0, 50.0] {
        let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(x_hi - dx, mid_y))]);
    }
    // While held, the App has queued NOTHING for this row (read
    // from the App's own gesture, so no wall-clock pause is needed): the gesture is a
    // drag with no write outstanding. Per-frame writes would make it 1.
    let mut hud_held: Vec<String> = Vec::new();
    for _ in 0..8 {
        let (_o, h) = rig.frame(vec![]);
        hud_held = h;
    }
    let held = rig.app.gestures.get(&0x10).map(|g| (g.dirty, g.outstanding));
    let during = rig.count("setvcp 10 ");
    for dx in [64.0f32, 80.0, 96.0] {
        let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(x_hi - dx, mid_y))]);
    }
    let before_release = rig.app.shown(0x10);
    // The release arrives in the same frame as a last pointer move.
    // egui reports that frame as `drag_stopped` AND `changed` (the slider takes the
    // pointer position on its stop frame, context.rs:1331-1338) - the drag's end, whose
    // one write carries the release position's value and keeps it on screen until the
    // answer. Without `|| slider.drag_stopped()` (pages.rs) that frame is taken for a
    // keyboard change: its write replaces the drag's gesture and `drag_end` then
    // clears the number on screen as one nobody sent.
    let _ = rig.frame(vec![
        egui::Event::PointerMoved(egui::pos2(x_hi - 120.0, mid_y)),
        primary_release(egui::pos2(x_hi - 120.0, mid_y))
    ]);
    let at_release = (rig.app.desired.get(&0x10).copied(), rig.app.gestures.get(&0x10).map(|g| g.outstanding));
    let release_ok = matches!(at_release, (Some(v), Some(1)) if Some(v) != before_release);
    // The number is BRIGHT while the handle is held and
    // GREY from the release until the monitor answers. The held frames' hud says "bright";
    // the frame right after the release says "grey" - unless the engine's answer already
    // landed at that frame's start (nothing pending then: no number to colour, and a busy
    // machine may well get there first, so that case is not held against the step).
    let (_o, hud_after_release) = rig.frame(vec![]);
    let pending_at_frame = rig.app.desired.contains_key(&0x10);
    let held_bright = hud_held.iter().any(|h| h == "numbercolour Brightness bright");
    let released_grey = !pending_at_frame
        || hud_after_release.iter().any(|h| h == "numbercolour Brightness grey");
    let colour_ok = held_bright && released_grey;
    let mut drag_total = during;
    for _ in 0..80 {
        drag_total = rig.count("setvcp 10 ");
        if drag_total > base {
            break;
        }
        let _ = rig.frame(vec![]);
        std::thread::sleep(Duration::from_millis(20));
    }
    let released_value_sent = at_release
        .0
        .is_some_and(|v| calls_containing(&rig.stand.call_log(), &format!("setvcp 10 {v}")) >= 1);
    let drag_ok = held == Some((true, 0))
        && during == base
        && drag_total == base + 1
        && release_ok
        && released_value_sent;
    DragSeen {
        base,
        held,
        during,
        before_release,
        at_release,
        release_ok,
        colour_ok,
        drag_total,
        released_value_sent,
        drag_ok,
    }
}

/// `gestures` (2), a click on the Brightness track at (`x_mid`, `mid_y`): whether it wrote once.
fn gesture_track_click(rig: &mut GestureRig, x_mid: f32, mid_y: f32) -> bool {
    // (2) track click: exactly one write.
    let base2 = rig.count("setvcp 10 ");
    let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(x_mid, mid_y)), primary_press(egui::pos2(x_mid, mid_y))]);
    let _ = rig.frame(vec![primary_release(egui::pos2(x_mid, mid_y))]);
    let mut click_total = base2;
    for _ in 0..80 {
        click_total = rig.count("setvcp 10 ");
        if click_total > base2 {
            break;
        }
        let _ = rig.frame(vec![]);
        std::thread::sleep(Duration::from_millis(20));
    }
    click_total == base2 + 1
}

/// What `gestures` (3) saw: five arrow presses on the focused Brightness slider.
struct ArrowsSeen {
    start: u16,
    focus_ids: Vec<String>,
    phase: Vec<u16>,
    arrow_ok: bool,
}

/// `gestures` (3): Tab to the Brightness slider, five ArrowLeft presses, and the values written.
fn gesture_arrows(rig: &mut GestureRig, brightness_id: Option<u64>) -> ArrowsSeen {
    // (3) five arrow presses on the FOCUSED Brightness slider: five writes, each one
    // lower. egui 0.31 gives a slider keyboard focus only via TAB (a pointer press or
    // drag does not request it), so Tab until egui's focused id equals the Brightness
    // slider's own id (handed out in the hud). A press that cannot move the value - the
    // no-`step_by` case - produces no new write, so the waits stall and `arrow_ok`
    // goes red, which is exactly what removing `.step_by(1.0)` does.
    let base3 = rig.count("setvcp 10 ");
    let start = rig.app.shown(0x10).unwrap_or(u16::MAX);
    let (focused, focus_ids) = gesture_tab_to(rig, brightness_id);
    gesture_five_arrow_presses(rig, base3);
    let arrow_vals = brightness_writes_in(&rig.stand.call_log());
    let n = arrow_vals.len();
    let phase: Vec<u16> = if n >= 5 { arrow_vals[n - 5..].to_vec() } else { arrow_vals.clone() };
    let mut desc_one = phase.len() == 5;
    for w in phase.windows(2) {
        if w[0] as i32 - w[1] as i32 != 1 {
            desc_one = false;
        }
    }
    let arrow_ok = focused && rig.count("setvcp 10 ") == base3 + 5 && desc_one;
    ArrowsSeen { start, focus_ids, phase, arrow_ok }
}

/// `gestures` (3)'s focus: Tab until egui's focused id is the Brightness slider's own. Answers
/// whether it got there and the ids seen on the way.
fn gesture_tab_to(rig: &mut GestureRig, brightness_id: Option<u64>) -> (bool, Vec<String>) {
    let mut focused = false;
    let mut focus_ids: Vec<String> = Vec::new();
    for _ in 0..20 {
        let _ = rig.frame(vec![egui::Event::Key { key: egui::Key::Tab, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
        let _ = rig.frame(vec![egui::Event::Key { key: egui::Key::Tab, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::NONE }]);
        let _ = rig.frame(vec![]);
        let cur = rig.ctx.memory(|m| m.focused().map(|id| id.value()).unwrap_or(0));
        focus_ids.push(cur.to_string());
        if brightness_id == Some(cur) && cur != 0 {
            focused = true;
            break;
        }
    }
    (focused, focus_ids)
}

/// `gestures` (3)'s presses: five ArrowLeft presses on the focused slider, each given time for
/// its write to reach the log (`base3`: the log's brightness lines before the first).
fn gesture_five_arrow_presses(rig: &mut GestureRig, base3: usize) {
    for k in 0..5usize {
        let _ = rig.frame(vec![egui::Event::Key { key: egui::Key::ArrowLeft, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
        let _ = rig.frame(vec![egui::Event::Key { key: egui::Key::ArrowLeft, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::NONE }]);
        for _ in 0..80 {
            if rig.count("setvcp 10 ") > base3 + k {
                break;
            }
            let _ = rig.frame(vec![]);
            std::thread::sleep(Duration::from_millis(20));
        }
        for _ in 0..6 {
            let _ = rig.frame(vec![]);
        }
    }
}

/// The values of every `setvcp 10` CALL line in `log`, in order.
fn brightness_writes_in(log: &str) -> Vec<u16> {
    let mut arrow_vals: Vec<u16> = Vec::new();
    for l in log.lines() {
        if l.starts_with("#done") {
            continue;
        }
        if let Some(rest) = l.split("setvcp 10 ").nth(1) {
            if let Some(v) = rest.split_whitespace().next().and_then(|s| s.parse::<u16>().ok()) {
                arrow_vals.push(v);
            }
        }
    }
    arrow_vals
}

/// What `gestures` (3b) saw: Escape pressed in the middle of a drag.
struct EscapeSeen {
    preview_while_held: Option<u16>,
    monitor_before: Option<u16>,
    esc_state: (bool, Option<u16>, Option<u16>),
    esc_writes: usize,
    escape_ok: bool,
}

/// `gestures` (3b) on the Brightness slider at (`x_mid`, `mid_y`).
fn gesture_escape(rig: &mut GestureRig, x_mid: f32, mid_y: f32) -> EscapeSeen {
    // (3b) Escape during a drag cancels it. Press on
    // the slider, drag, press Escape while still holding, then release: nothing is
    // queued, nothing is sent, and the row shows the monitor's number again. Read from
    // the App's own state (no write was ever queued: no gesture, no preview), then the
    // log after the engine has had a round trip's time.
    for _ in 0..40 {
        if rig.app.gestures.is_empty() && rig.app.desired.is_empty() {
            break;
        }
        let _ = rig.frame(vec![]);
        std::thread::sleep(Duration::from_millis(20));
    }
    let base_esc = rig.count("setvcp 10 ");
    let monitor_before = rig.app.reading(0x10);
    let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(x_mid, mid_y)), primary_press(egui::pos2(x_mid, mid_y))]);
    for dx in [10.0f32, 25.0, 40.0] {
        let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(x_mid - dx, mid_y))]);
    }
    let preview_while_held = rig.app.desired.get(&0x10).copied();
    let _ = rig.frame(vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE
    }]);
    let _ = rig.frame(vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers: egui::Modifiers::NONE
    }]);
    // The finger moves on and lifts after the Escape: nothing may follow it any more.
    let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(x_mid - 60.0, mid_y))]);
    let _ = rig.frame(vec![primary_release(egui::pos2(x_mid - 60.0, mid_y))]);
    let esc_state = (
        rig.app.gestures.contains_key(&0x10),
        rig.app.desired.get(&0x10).copied(),
        rig.app.shown(0x10),
    );
    for _ in 0..15 {
        let _ = rig.frame(vec![]);
        std::thread::sleep(Duration::from_millis(20));
    }
    let esc_writes = rig.count("setvcp 10 ") - base_esc;
    let escape_ok = preview_while_held.is_some()
        && preview_while_held != monitor_before
        && esc_state == (false, None, monitor_before)
        && esc_writes == 0;
    EscapeSeen { preview_while_held, monitor_before, esc_state, esc_writes, escape_ok }
}

/// What `gestures` (4) saw: the padlock painted in the locked Contrast row, and what the pointer
/// resting near it opened.
struct PadlockSeen {
    padlock_in_shapes: bool,
    ink_height: Option<f32>,
    tooltip_after_release: bool,
    padlock_hovered: bool,
    padlock_tooltip: bool,
}

/// `gestures` (4) on the Contrast row.
fn gesture_padlock(rig: &mut GestureRig) -> PadlockSeen {
    // (4) the padlock is in the PAINTED shapes of a locked Contrast row.
    let mut ink_height: Option<f32> = None;
    let mut tooltip_after_release = false;
    let mut padlock_tooltip = false;
    let mut padlock_hovered = false;
    let mut crect = None;
    for _ in 0..10 {
        let (_o, hud) = rig.frame(vec![]);
        crect = hud_rect(&hud, "slider-rect Contrast");
        if crect.is_some() {
            break;
        }
    }
    let padlock_in_shapes = if let Some((_cx0, cy0, cx1, cy1)) = crect {
        let cy = (cy0 + cy1) / 2.0;
        let (found, ink) = gesture_drag_until_padlock(rig, cx1, cy);
        ink_height = ink;
        // The pointer is still resting on the control that just
        // locked (the release left it there). Three simulated seconds of stillness - egui
        // opens a tooltip after 0.5 s of it (style.rs:1276) - must open nothing: the lock is
        // said by the status line and the bar, not a third time over the next row.
        if found {
            tooltip_after_release = gesture_tooltip_after_lock(rig);
            (padlock_hovered, padlock_tooltip) = gesture_padlock_hover(rig);
        }
        found
    } else {
        false
    };
    PadlockSeen { padlock_in_shapes, ink_height, tooltip_after_release, padlock_hovered, padlock_tooltip }
}

/// `gestures` (4)'s drag: a real drag on the Contrast slider at `cy` from `cx1`, then frames
/// until the row is locked and its padlock painted. Answers whether it was, and its ink height.
fn gesture_drag_until_padlock(rig: &mut GestureRig, cx1: f32, cy: f32) -> (bool, Option<f32>) {
    let mut ink_height: Option<f32> = None;
    // A real DRAG (press, three moves, release), not a click: egui hides a tooltip for as
    // long as the last CLICK is more recent than the last pointer movement
    // (response.rs:693-700), so a click-and-rest could never show the lock tooltip even with
    // the fix taken out. A drag is what a user does on the real panel.
    let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(cx1 - 6.0, cy)), primary_press(egui::pos2(cx1 - 6.0, cy))]);
    for dx in [20.0f32, 40.0, 60.0] {
        let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(cx1 - dx, cy))]);
    }
    let _ = rig.frame(vec![primary_release(egui::pos2(cx1 - 60.0, cy))]);
    let mut found = false;
    for _ in 0..120 {
        let (out, hud) = rig.frame(vec![]);
        if rig.app.locked.contains_key(&0x12) {
            if let Some(lr) = hud_rect(&hud, "lockmark Contrast") {
                if painted_shape_in(&out, lr) {
                    found = true;
                    ink_height = padlock_ink_height(&out, lr);
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    (found, ink_height)
}

/// `gestures` (4)'s tooltip check: three simulated seconds of stillness on the control that just locked.
/// Answers whether any frame showed the lock's tooltip.
fn gesture_tooltip_after_lock(rig: &mut GestureRig) -> bool {
    let mut tooltip_after_release = false;
    for _ in 0..180 {
        let (out, _h) = rig.frame(vec![]);
        if any_text_contains(&out, "keeps this locked") {
            tooltip_after_release = true;
        }
    }
    tooltip_after_release
}

/// `gestures` (4)'s padlock hover check: the pointer on the padlock itself for three simulated seconds. Answers
/// (the pointer was put there, a hover text opened).
fn gesture_padlock_hover(rig: &mut GestureRig) -> (bool, bool) {
    let mut padlock_tooltip = false;
    let mut padlock_hovered = false;
    // The same three seconds of stillness with the pointer ON THE PADLOCK
    // itself. The padlock has no hover text: the lock sentence shows once, in the
    // status line, and the padlock's tooltip once opened over the next column's row.
    let lock_rect = {
        let (_o, hud) = rig.frame(vec![]);
        hud_rect(&hud, "lockmark Contrast")
    };
    if let Some((lx0, ly0, lx1, ly1)) = lock_rect {
        let on_lock = egui::pos2((lx0 + lx1) / 2.0, (ly0 + ly1) / 2.0);
        let _ = rig.frame(vec![egui::Event::PointerMoved(on_lock)]);
        padlock_hovered = true;
        for _ in 0..180 {
            let (out, _h) = rig.frame(vec![]);
            if any_text_contains(&out, "Locked by") || any_text_contains(&out, "kept its own") {
                padlock_tooltip = true;
            }
        }
    }
    (padlock_hovered, padlock_tooltip)
}

/// What `gestures` (5) saw: two locked sliders' padlocks and a locked dropdown's value.
struct ColumnsSeen {
    dropdown_word: String,
    dropdown_colours: Vec<egui::Color32>,
    dropdown_ok: bool,
    mark_b: Option<HudRect>,
    mark_c: Option<HudRect>,
    column_ok: bool,
}

/// `gestures` (5): Brightness, Contrast and Colour temperature locked in the App's own state.
fn gesture_locked_columns(rig: &mut GestureRig) -> ColumnsSeen {
    // (5) the padlocks of locked SLIDERS stand on one vertical line whatever
    // the number's width, 8 px from where a three-digit number begins. Contrast is locked
    // (70, two digits); Brightness is locked here too with a three-digit 100 put into the
    // App's own state (a test of the layout, not of the engine).
    if let Some(r) = rig.app.values.get_mut(&0x10) {
        r.current = Some(100);
    }
    rig.app.desired.remove(&0x10);
    rig.app.locked.insert(0x10, 100);
    rig.app.locked.insert(0x12, 70);
    // A locked DROPDOWN too - Colour temperature, read as "User 1" - to see
    // what its value is painted in.
    rig.app.locked.insert(0x14, 0x0B);
    let mut hud_locks: Vec<String> = Vec::new();
    let mut out_locks: Option<egui::FullOutput> = None;
    for _ in 0..4 {
        let (o, h) = rig.frame(vec![]);
        hud_locks = h;
        out_locks = Some(o);
    }
    let dropdown_word = rig.app.value_word(0x14, 0x0B);
    // EVERY text shape carrying the word must be in the full-strength colour: a dim copy left
    // under the bright one would show through the glyph edges.
    let dropdown_colours: Vec<egui::Color32> = out_locks
        .as_ref()
        .map(|o| {
            o.shapes
                .iter()
                .filter_map(|cs| match &cs.shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == dropdown_word => {
                        effective_text_colour(t)
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let dropdown_ok = hud_locks.iter().any(|h| h == "lockedvalue Colour temperature")
        && !dropdown_colours.is_empty()
        && dropdown_colours.iter().all(|c| *c == ui::palette::TEXT);
    let mark_b = hud_rect(&hud_locks, "lockmark Brightness");
    let mark_c = hud_rect(&hud_locks, "lockmark Contrast");
    let zone_b = hud_rect(&hud_locks, "valuezone Brightness");
    // "100" at 16 px is 27.06 px wide (digits are 564/1000 em): 8 px + that = 35.06
    let column_ok = match (mark_b, mark_c, zone_b) {
        (Some(b), Some(c), Some(z)) => {
            (b.2 - c.2).abs() < 0.6 && (35.0 - 0.7..=35.0 + 1.2).contains(&(z.2 - b.2))
        }
        _ => false,
    };
    ColumnsSeen { dropdown_word, dropdown_colours, dropdown_ok, mark_b, mark_c, column_ok }
}

/// `gestures` (6) on the Diagnostics page: (the header's rule is painted, the tab row and the
/// header stay put while the rows scroll).
fn gesture_diagnostics_header(rig: &mut GestureRig) -> (bool, bool) {
    // (6) on Diagnostics the tab row and the column headings stay where they
    // are when the rows scroll. The page is scrolled with the mouse wheel; the rows' top
    // (`page_top_y`, read inside the scroll area) must have moved up while the tab row and
    // the header did not.
    rig.app.profiles.diagnostics = true;
    rig.app.goto(Page::Advanced);
    let mut hud_diag: Vec<String> = Vec::new();
    let mut out_diag: Option<egui::FullOutput> = None;
    for _ in 0..4 {
        let (o, h) = rig.frame(vec![]);
        hud_diag = h;
        out_diag = Some(o);
    }
    // A 1 px rule in the border colour on the header's bottom edge.
    let header_y = hud_diag
        .iter()
        .find_map(|h| h.strip_prefix("diagnostics-header ")?.trim().parse::<f32>().ok());
    let rule_ok = match (&out_diag, header_y) {
        (Some(o), Some(y)) => o.shapes.iter().any(|cs| match &cs.shape {
            egui::epaint::Shape::LineSegment { points, stroke } => {
                stroke.color == ui::palette::BORDER
                    && (stroke.width - 1.0).abs() < 0.01
                    && (points[0].y - points[1].y).abs() < 0.01
                    && (points[0].y - (y + 35.5)).abs() <= 1.0
                    && (points[1].x - points[0].x).abs() >= ui::CONTENT_W - 1.0
            }
            _ => false,
        }),
        _ => false,
    };
    let rows_top_before = rig.app.page_top_y;
    let _ = rig.frame(vec![egui::Event::PointerMoved(egui::pos2(900.0, 500.0))]);
    for _ in 0..6 {
        let _ = rig.frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -150.0),
            modifiers: egui::Modifiers::NONE,
        }]);
    }
    let mut hud_scrolled: Vec<String> = Vec::new();
    for _ in 0..4 {
        let (_o, h) = rig.frame(vec![]);
        hud_scrolled = h;
    }
    let find = |hud: &[String], p: &str| hud.iter().find(|h| h.starts_with(p)).cloned();
    let fixed_header = find(&hud_diag, "tabrow ").is_some()
        && find(&hud_diag, "tabrow ") == find(&hud_scrolled, "tabrow ")
        && find(&hud_diag, "diagnostics-header ").is_some()
        && find(&hud_diag, "diagnostics-header ") == find(&hud_scrolled, "diagnostics-header ");
    let rows_scrolled = rig.app.page_top_y < rows_top_before - 100.0;
    let header_ok = fixed_header && rows_scrolled;
    (rule_ok, header_ok)
}

/// `gestures` (8): the bottom bar's divider colour over eight simulated frames of a fresh
/// context. Answers (the colours seen, all at full strength, the lowest red channel).
fn gesture_bar_full_strength(rig: &mut GestureRig) -> (Vec<egui::Color32>, bool, Option<u8>) {
    // (8) the bottom bar is at full strength from the first frame it is painted.
    // An `egui::Area` fades in for 1/12 s after it first shows (containers/area.rs:147,
    // :558-566) unless `fade_in(false)` (area.rs:338); the fade multiplies every colour the
    // Area paints, so the bar's divider line (a plain (40,40,46) stroke) comes out darker.
    // A fresh Context, so no earlier frame has shown the bar; frames are SIMULATED time
    // steps, so nothing here depends on how fast the machine draws.
    let bar_ctx = egui::Context::default();
    ui::apply_style(&bar_ctx);
    let mut bar_lines: Vec<egui::Color32> = Vec::new();
    for k in 0..8 {
        let bar_out = bar_ctx.run(
            egui::RawInput {
                screen_rect: Some(rig.screen),
                time: Some(k as f64 / 60.0),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            },
            |c| ui::bottom_bar(&mut rig.app, c),
        );
        for cs in &bar_out.shapes {
            if let egui::epaint::Shape::LineSegment { stroke, .. } = &cs.shape {
                bar_lines.push(stroke.color);
            }
        }
    }
    let bar_ok = !bar_lines.is_empty()
        && bar_lines.iter().all(|c| *c == egui::Color32::from_rgb(40, 40, 46));
    let bar_opacity = bar_lines.iter().map(|c| c.r()).min();
    (bar_lines, bar_ok, bar_opacity)
}

/// `gestures` (9): "Try again" at rest, and its hover text. Answers (a framed button with its
/// words, its frame, the hover text opened).
fn gesture_try_again(rig: &mut GestureRig) -> (bool, Option<egui::Rect>, bool) {
    // (9) "Try again" is a button AT REST. The hud line only says the control
    // exists; this reads what was PAINTED: a rect filled with the app's control fill and
    // framed with its border colour (the look of Save and the refresh button), 24 px
    // tall, with the words "Try again" painted inside it. Locks are still up from (5).
    let (try_out, try_hud) = rig.frame(vec![]);
    let try_text = try_out.shapes.iter().find_map(|cs| match &cs.shape {
        egui::epaint::Shape::Text(t) if t.galley.text() == "Try again" => {
            Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
        }
        _ => None,
    });
    let try_frame = try_out.shapes.iter().find_map(|cs| match &cs.shape {
        egui::epaint::Shape::Rect(r)
            if r.fill == ui::palette::CONTROL
                && r.stroke.color == ui::palette::BORDER
                && r.stroke.width >= 1.0
                && (r.rect.height() - 24.0).abs() < 0.6
                && r.rect.width() > 40.0
                && r.rect.width() < 140.0
                && try_text.is_some_and(|t| r.rect.contains_rect(t)) =>
        {
            Some(r.rect)
        }
        _ => None,
    });
    let try_ok = try_hud.iter().any(|h| h == "lockbutton Try again") && try_frame.is_some();
    // Resting the pointer on "Try again" says what it does, in one line, and
    // the line has no "row" in it.
    let mut try_help = false;
    if let Some(r) = try_frame {
        let _ = rig.frame(vec![egui::Event::PointerMoved(r.center())]);
        for _ in 0..180 {
            let (out, _h) = rig.frame(vec![]);
            if any_text_contains(&out, "Clears the lock. The monitor decides again on your next change.") {
                try_help = true;
            }
        }
    }
    (try_ok, try_frame, try_help)
}

/// How long one call to the check's KWin may take: zbus sets
/// no reply timeout unless asked (zbus-5.19.0 src/connection/builder.rs:660), so a KWin that
/// stopped answering would stall a step forever; with this the call fails and the step says
/// so. KWin answers these in milliseconds.
const KWIN_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// The session bus the check runs on (a private bus and a private, hidden KWin),
/// with zbus's own reply timeout on every method call (`Builder::method_timeout`,
/// builder.rs:479-486, applied in connection/mod.rs:269-273). The connection handshake itself
/// has no timeout in zbus 5.19; the private bus answers it at once.
async fn kwin_bus() -> Result<zbus::Connection, String> {
    zbus::connection::Builder::session()
        .map_err(|e| format!("session bus: {e}"))?
        .method_timeout(KWIN_CALL_TIMEOUT)
        .build()
        .await
        .map_err(|e| format!("session bus: {e}"))
}

/// KWin's own list of windows whose caption matches `query`, through the session bus the
/// check runs on (a private bus and a private, hidden KWin): the window
/// runner `org.kde.KWin /WindowsRunner org.kde.krunner1.Match`, then
/// `org.kde.KWin /KWin getWindowInfo(uuid)` for each hit. Each entry maps a few of
/// KWin's keys (caption, resourceClass, desktopFile) to text.
fn kwin_windows(query: &str) -> Result<Vec<BTreeMap<String, String>>, String> {
    async_io::block_on(async {
        let conn = kwin_bus().await?;
        let reply = conn
            .call_method(
                Some("org.kde.KWin"),
                "/WindowsRunner",
                Some("org.kde.krunner1"),
                "Match",
                &(query,),
            )
            .await
            .map_err(|e| format!("KWin window runner: {e}"))?;
        type Hit = (String, String, String, i32, f64, HashMap<String, zvariant::OwnedValue>);
        let hits: Vec<Hit> = reply
            .body()
            .deserialize()
            .map_err(|e| format!("window runner reply: {e}"))?;
        let mut out = Vec::new();
        for (id, text, ..) in hits {
            let mut info = BTreeMap::new();
            info.insert("text".to_string(), text);
            // The runner's id is "<n>_<uuid>"; getWindowInfo takes the uuid.
            let uuid = id.split_once('_').map(|(_, u)| u.to_string()).unwrap_or(id);
            if let Ok(r) = conn
                .call_method(
                    Some("org.kde.KWin"),
                    "/KWin",
                    Some("org.kde.KWin"),
                    "getWindowInfo",
                    &(uuid.as_str(),),
                )
                .await
            {
                if let Ok(map) = r.body().deserialize::<HashMap<String, zvariant::OwnedValue>>() {
                    window_info_text(&map, &mut info);
                }
            }
            out.push(info);
        }
        Ok(out)
    })
}

/// Copies a few of KWin's `getWindowInfo` keys for one window into `info` as text: caption,
/// resourceClass, desktopFile, and whether KWin holds it minimised.
fn window_info_text(
    map: &HashMap<String, zvariant::OwnedValue>,
    info: &mut BTreeMap<String, String>,
) {
    for key in ["caption", "resourceClass", "desktopFile"] {
        if let Some(v) = map.get(key) {
            let text: Result<&str, _> = v.downcast_ref();
            info.insert(key.to_string(), text.map(str::to_string).unwrap_or_default());
        }
    }
    // Whether KWin really holds the window minimised, so the
    // `quit` step can tell a minimise that happened from one that matched no
    // window.
    if let Some(v) = map.get("minimized") {
        let flag: Result<bool, _> = v.downcast_ref();
        info.insert("minimized".to_string(), flag.map(|b| b.to_string()).unwrap_or_default());
    }
}

/// Run a one-off KWin script on the check's private KWin (`org.kde.kwin.Scripting`), the
/// way the compositor itself acts on a window: `closeWindow()` is the X button's
/// request, `minimized` the title bar's minimise. The file lives in `dir` (the stand-in
/// folder) and the script is unloaded again after it ran.
fn kwin_script(dir: &std::path::Path, tag: &str, js: &str) -> Result<(), String> {
    let path = dir.join(format!("{tag}.js"));
    std::fs::write(&path, js).map_err(|e| format!("{}: {e}", path.display()))?;
    let path_text = path.to_string_lossy().to_string();
    async_io::block_on(async {
        let conn = kwin_bus().await?;
        let reply = conn
            .call_method(
                Some("org.kde.KWin"),
                "/Scripting",
                Some("org.kde.kwin.Scripting"),
                "loadScript",
                &(path_text.as_str(), tag),
            )
            .await
            .map_err(|e| format!("loadScript: {e}"))?;
        let id: i32 = reply.body().deserialize().map_err(|e| e.to_string())?;
        if id < 0 {
            return Err(format!("KWin refused the script ({id})"));
        }
        conn.call_method(
            Some("org.kde.KWin"),
            format!("/Scripting/Script{id}").as_str(),
            Some("org.kde.kwin.Script"),
            "run",
            &(),
        )
        .await
        .map_err(|e| format!("run script {id}: {e}"))?;
        let _ = conn
            .call_method(
                Some("org.kde.KWin"),
                "/Scripting",
                Some("org.kde.kwin.Scripting"),
                "unloadScript",
                &(tag,),
            )
            .await;
        Ok(())
    })
}

/// The KWin script text that runs `action` (a statement using `w`) on the windows of THIS
/// process only: `pid` is the key. Matching on the caption alone would let the same step,
/// run on a real desktop, close or minimise the user's own "SoftKnob" window.
/// `Window.pid` is KWin's own window
/// property (libkwin.so.6 carries the string `pid`; MEASURED on the check's hidden KWin
/// 6.8.4: a script keyed on this process's id closes this window, one keyed on another
/// id closes nothing - the `close` step's decoy).
fn own_window_script(pid: u32, action: &str) -> String {
    format!(
        "for (const w of workspace.windowList()) {{ if (w.pid === {pid} && w.caption === {:?}) {{ {action} }} }}",
        ui::APP_TITLE
    )
}

/// A minimal window for the `close` step: counts its painted frames and stays alive
/// until the compositor closes it (or a deadline the step sets passes).
struct CloseProbe {
    frames: Arc<AtomicUsize>,
    give_up: Arc<AtomicBool>,
}

impl eframe::App for CloseProbe {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frames.fetch_add(1, Ordering::SeqCst);
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("close check");
        });
        if self.give_up.load(Ordering::SeqCst) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(30));
    }
}

/// What one open/close cycle of the `close` step saw.
#[derive(Default, Debug)]
struct CloseCycle {
    listed_open: bool,
    info_open: Option<BTreeMap<String, String>>,
    frames: usize,
    close_sent: bool,
    /// A close request keyed on ANOTHER process id (the decoy) left the window open and
    /// painting.
    decoy_kept: bool,
    /// From the compositor's close request to the window gone from its list.
    gone_ms: Option<u128>,
    /// From `run_native` returning to the end of the release pass.
    release_ms: u128,
    note: String,
}

/// One window session the way `main` runs it: open, wait until KWin lists it and it
/// paints, have KWin close it (the X), then `crate::release_closed_window` - the call
/// `main` makes before it parks - and time how long KWin keeps listing it.
fn close_cycle(dir: &std::path::Path, tag: &str) -> CloseCycle {
    let frames = Arc::new(AtomicUsize::new(0));
    let give_up = Arc::new(AtomicBool::new(false));
    let report: Arc<Mutex<CloseCycle>> = Arc::new(Mutex::new(CloseCycle::default()));
    let sent_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));

    // The watcher: waits for the window to be listed and painting, then closes it the
    // way the title bar's X does - a request FROM the compositor.
    let w_frames = Arc::clone(&frames);
    let w_give_up = Arc::clone(&give_up);
    let w_report = Arc::clone(&report);
    let w_sent = Arc::clone(&sent_at);
    let w_dir = dir.to_path_buf();
    let w_tag = tag.to_string();
    let watcher = std::thread::spawn(move || {
        if !close_wait_listed_painting(&w_frames, &w_give_up, &w_report) {
            return;
        }
        // First a close request for a window of ANOTHER process (this id + 1).
        // The window must stay open and keep painting; only then is the real request sent.
        // This proves the scripts below act on this run's own window, not on any window
        // that carries the caption.
        let decoy = own_window_script(std::process::id().wrapping_add(1), "w.closeWindow();");
        let before_frames = w_frames.load(Ordering::SeqCst);
        let decoy_sent = kwin_script(&w_dir, &format!("{w_tag}_decoy"), &decoy).is_ok();
        std::thread::sleep(Duration::from_millis(500));
        let still_listed = kwin_windows(ui::APP_TITLE).map(|l| !l.is_empty()).unwrap_or(false);
        let kept = decoy_sent && still_listed && w_frames.load(Ordering::SeqCst) > before_frames;
        w_report.lock().unwrap_or_else(|e| e.into_inner()).decoy_kept = kept;
        *w_sent.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        let js = own_window_script(std::process::id(), "w.closeWindow();");
        match kwin_script(&w_dir, &w_tag, &js) {
            Ok(()) => w_report.lock().unwrap_or_else(|e| e.into_inner()).close_sent = true,
            Err(e) => {
                w_report.lock().unwrap_or_else(|e| e.into_inner()).note = e;
                w_give_up.store(true, Ordering::SeqCst);
            }
        }
        // A close request that never arrives must not hang the run.
        std::thread::sleep(Duration::from_secs(10));
        w_give_up.store(true, Ordering::SeqCst);
    });

    let p_frames = Arc::clone(&frames);
    let p_give_up = Arc::clone(&give_up);
    let _ = eframe::run_native(
        ui::APP_TITLE,
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title(ui::APP_TITLE)
                .with_app_id(tray::APP_BUS_NAME)
                .with_inner_size([640.0, 400.0])
                .with_active(false),
            ..Default::default()
        },
        Box::new(move |_cc| {
            Ok(Box::new(CloseProbe { frames: p_frames, give_up: p_give_up }))
        }),
    );
    let returned = Instant::now();
    crate::release_closed_window();
    let released = Instant::now();
    let mut gone_ms = None;
    let poll_until = released + Duration::from_millis(1500);
    while Instant::now() < poll_until {
        if kwin_windows(ui::APP_TITLE).map(|l| l.is_empty()).unwrap_or(false) {
            let from = sent_at.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(returned);
            gone_ms = Some(from.elapsed().as_millis());
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // The watcher may still be in its safety sleep; it only flips `give_up`, which
    // nothing reads any more.
    drop(watcher);
    let mut r = std::mem::take(&mut *report.lock().unwrap_or_else(|e| e.into_inner()));
    r.frames = frames.load(Ordering::SeqCst);
    r.gone_ms = gone_ms;
    r.release_ms = released.duration_since(returned).as_millis();
    r
}

/// The `close` watcher's first wait: until KWin lists the window and it has painted 5 frames,
/// which goes in `report`. After 20 s it says so in `report`, sets `give_up` (the window then
/// closes itself) and answers false.
fn close_wait_listed_painting(
    frames: &AtomicUsize,
    give_up: &AtomicBool,
    report: &Mutex<CloseCycle>,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if Instant::now() > deadline {
            report.lock().unwrap_or_else(|e| e.into_inner()).note =
                "the window was never listed by KWin, or never painted".into();
            give_up.store(true, Ordering::SeqCst);
            return false;
        }
        let listed = kwin_windows(ui::APP_TITLE).unwrap_or_default();
        if let Some(info) = listed.first() {
            if frames.load(Ordering::SeqCst) >= 5 {
                let mut r = report.lock().unwrap_or_else(|e| e.into_inner());
                r.listed_open = true;
                r.info_open = Some(info.clone());
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// After the window's X the window must be off the
/// screen within a second, and a window opened again must paint. Runs on the check's
/// hidden KWin: the step asks KWin itself (its window runner and window info, over the
/// private session bus) instead of trusting the app's own state, and closes each window
/// through KWin (`closeWindow()`, the request the title bar's X sends). What it cannot
/// cover: the tray (the check's session has none), so "the tray icon stays and a tray
/// click brings the window back" is checked by hand on the desktop; the reopen
/// here is the same `run_native` call the tray's Open makes, started directly.
fn close_step() -> Step {
    let dir = match StandIn::create() {
        Ok(s) => s,
        Err(e) => return step("close", false, e),
    };
    // Nothing of ours may be listed before the step starts: `window_step` ran the same
    // release pass after its own window, so a window left from it fails here.
    let before = kwin_windows(ui::APP_TITLE);
    let first = close_cycle(dir.dir(), "sk_close_a");
    let second = close_cycle(dir.dir(), "sk_close_b");
    let after = kwin_windows(ui::APP_TITLE);
    let before_ok = matches!(&before, Ok(l) if l.is_empty());
    let after_ok = matches!(&after, Ok(l) if l.is_empty());
    let cycle_ok = |c: &CloseCycle| {
        c.listed_open
            && c.decoy_kept
            && c.close_sent
            && c.frames >= 5
            && c.gone_ms.is_some_and(|ms| ms <= 1000)
    };
    let passed = before_ok && cycle_ok(&first) && cycle_ok(&second) && after_ok;
    step(
        "close",
        passed,
        format!(
            "on the check's hidden KWin: before the step KWin listed {before:?} windows titled \
             'SoftKnob' (must be none: the window step's closed window was released). \
             Window 1 listed by KWin while open: {} ({:?}), painted {} frames; a close \
             request for ANOTHER process id (this one + 1) left it open and painting: {}; \
             KWin's closeWindow() (the X) for this process id sent: {}; the app's run returned and the release pass took \
             {} ms; KWin's list lost the window {:?} ms after the close request (must be \
             <= 1000). Window 2 (opened again, the path the tray's Open takes): listed {}, \
             painted {} frames, decoy kept it {}, closed {}, gone after {:?} ms, release {} ms. After the step \
             KWin listed {after:?}. {}{}Not covered here: the tray icon itself and a real \
             tray click (this session has no tray) - those are checked by hand on the desktop.",
            first.listed_open,
            first.info_open,
            first.frames,
            first.decoy_kept,
            first.close_sent,
            first.release_ms,
            first.gone_ms,
            second.listed_open,
            second.frames,
            second.decoy_kept,
            second.close_sent,
            second.gone_ms,
            second.release_ms,
            if first.note.is_empty() { String::new() } else { format!("Window 1: {}. ", first.note) },
            if second.note.is_empty() { String::new() } else { format!("Window 2: {}. ", second.note) },
        ),
    )
}

/// What one `quit_step` session does once KWin lists the window: it is handed the
/// tray's Quit delivery and answers a note (empty = nothing went wrong).
type QuitAct = Box<dyn FnOnce(&dyn Fn()) -> String + Send>;

/// How fast a tray Quit ends the window, measured on the check's hidden
/// KWin with the app's REAL window (`crate::run_window`, the `ui::App` inside main's
/// window shim) and the tray's own delivery (`crate::deliver_tray_cmd`: queue + wake).
/// Two of the three cases run here: the window open, and the window minimised
/// by KWin. The third, closed to the tray, is main's park loop (a channel wake), which
/// a check cannot start; it is covered by reading the code. The tray's watchdog
/// (which ends the process) is not started here - it would end the check; `quitmin` and
/// `quitsweep` run it in child processes.
fn quit_step(stand: &StandIn) -> Step {
    let holder: Arc<Mutex<Option<App>>> = Arc::new(Mutex::new(Some(standin_app(stand))));
    let (queue, repaint) = {
        let guard = holder.lock().unwrap_or_else(|e| e.into_inner());
        let app = guard.as_ref().expect("just built");
        (Arc::clone(&app.tray_queue), Arc::clone(&app.engine.repaint))
    };
    let (wake_tx, _wake_rx) = std::sync::mpsc::channel::<()>();

    // One window session: open the real window, let `act` run on a helper thread once
    // KWin lists it, and answer (ms from the Quit's delivery to the session's end,
    // what `act` reported).
    let session = |act: QuitAct| -> (Option<u128>, String) {
        let delivered: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let note: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let (d2, n2, q2, r2, w2) = (
            Arc::clone(&delivered),
            Arc::clone(&note),
            Arc::clone(&queue),
            Arc::clone(&repaint),
            wake_tx.clone(),
        );
        let helper = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while kwin_windows(ui::APP_TITLE).map(|l| l.is_empty()).unwrap_or(true) {
                if Instant::now() > deadline {
                    *n2.lock().unwrap_or_else(|e| e.into_inner()) = "never listed by KWin".into();
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            std::thread::sleep(Duration::from_millis(300)); // a few painted frames
            let quit = || {
                *d2.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                crate::deliver_tray_cmd(tray::TrayCmd::Quit, &q2, &w2, &r2);
            };
            let text = act(&quit);
            *n2.lock().unwrap_or_else(|e| e.into_inner()) = text;
        });
        let _ = crate::run_window(&holder, true, Some((900.0, 600.0)));
        let ended = Instant::now();
        crate::release_closed_window();
        let _ = helper.join();
        if let Some(app) = holder.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            app.quitting = false; // the next session starts from a running app
        }
        let from = *delivered.lock().unwrap_or_else(|e| e.into_inner());
        let ms = from.map(|t| ended.saturating_duration_since(t).as_millis());
        let text = note.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (ms, text)
    };

    // (1) Window open: Quit through the tray's delivery.
    let (open_ms, open_note) = session(Box::new(|quit: &dyn Fn()| {
        quit();
        String::new()
    }));

    // (2) Window minimised by KWin: Quit while minimised; for two seconds watch whether
    // the window loop ends by itself; then restore the window so the check can go on.
    let dir = stand.dir().to_path_buf();
    let returned_early = Arc::new(AtomicBool::new(false));
    let early = Arc::clone(&returned_early);
    let probe_holder = Arc::clone(&holder);
    let (min_ms, min_note) = session(Box::new(move |quit: &dyn Fn()| {
        quit_while_minimised(&dir, &early, &probe_holder, quit)
    }));
    let saw_quit_minimised = returned_early.load(Ordering::SeqCst);
    let open_ok = open_ms.is_some_and(|ms| ms <= 1000) && open_note.is_empty();
    let min_ok = min_note.is_empty() && min_ms.is_some();
    step(
        "quit",
        open_ok && min_ok,
        format!(
            "the app's real window (run_window) and the tray's own Quit delivery (queue + \
             wake), on the check's hidden KWin. Window OPEN: the session ended {open_ms:?} ms \
             after the Quit (must be <= 1000){}. Window MINIMISED by KWin, Quit delivered \
             while minimised: the window loop {} within 2 s - {} - and after KWin restored \
             it the session ended {min_ms:?} ms after the Quit{}. The tray's watchdog ends \
             the process {} ms after every tray Quit unless it has ended by then \
             (QUIT_WATCHDOG_MS); `quitmin` and `quitsweep` check that in child processes. \
             Closed to the tray (main's park loop) is not run here: it is a channel wake, by \
             reading the code.",
            if open_note.is_empty() { String::new() } else { format!(" ({open_note})") },
            if saw_quit_minimised { "DID end" } else { "did NOT end" },
            if saw_quit_minimised {
                "so a minimised window still painted here"
            } else {
                "a minimised window's frame stalls, so only the watchdog can end it"
            },
            if min_note.is_empty() { String::new() } else { format!(" ({min_note})") },
            crate::QUIT_WATCHDOG_MS
        ),
    )
}

/// `quit`'s case (2), once KWin lists the window: KWin minimises it (keyed on this process
/// id), `quit` delivers the tray's Quit, `early` records whether the window loop had ended by
/// itself two seconds later (the App back in `holder`), then KWin restores the window. Answers
/// the note (empty = nothing went wrong).
fn quit_while_minimised(
    dir: &std::path::Path,
    early: &AtomicBool,
    holder: &Mutex<Option<App>>,
    quit: &dyn Fn(),
) -> String {
    let minimise = own_window_script(std::process::id(), "w.minimized = true;");
    if let Err(e) = kwin_script(dir, "sk_quit_min", &minimise) {
        return format!("minimise failed: {e}");
    }
    std::thread::sleep(Duration::from_millis(500));
    // The minimise must have reached THIS window (keyed on this process id).
    let minimised = kwin_windows(ui::APP_TITLE)
        .map(|l| l.iter().any(|w| w.get("minimized").map(String::as_str) == Some("true")))
        .unwrap_or(false);
    // Not a reason to stop: the Quit below still ends the session, so the check cannot hang.
    let not_minimised = if minimised {
        String::new()
    } else {
        "KWin does not hold the window minimised after the pid-keyed minimise; ".to_string()
    };
    quit();
    std::thread::sleep(Duration::from_millis(2000));
    // The session has ended only when the App is back in the holder.
    early.store(
        holder.lock().unwrap_or_else(|e| e.into_inner()).is_some(),
        Ordering::SeqCst,
    );
    let restore = own_window_script(std::process::id(), "w.minimized = false;");
    match kwin_script(dir, "sk_quit_restore", &restore) {
        Ok(()) => not_minimised,
        Err(e) => format!("{not_minimised}restore failed: {e}"),
    }
}

/// One call the check's stand-in for the tray host (plasmashell) makes on the app's tray
/// objects.
enum HostCall<'a> {
    /// `ProvideXdgActivationToken(token)` on the item.
    Token(&'a str),
    /// `Activate(0, 0)` on the item: a left click on the icon.
    Activate,
    /// `Event(id, "clicked", 0, 0)` on the menu: a menu item clicked.
    MenuClick(i32),
    /// Nothing is sent for this long (the host is slow between its token and its click).
    Wait(Duration),
}

/// Plays the tray host on the check's private bus: sends `calls` to the app's item and menu
/// (served by `tray::serve_items` on the connection whose unique name is `dest`) back to back,
/// without waiting for any reply in between - plasmashell does not wait either - and then pings
/// `dest`. The ping is answered only after every call before it was dispatched, because the
/// app's object server reads one message at a time (connection/mod.rs:924-955).
fn host_calls(conn: &zbus::Connection, dest: &str, calls: &[HostCall]) -> Result<(), String> {
    async_io::block_on(async {
        for call in calls {
            let built = match call {
                HostCall::Token(token) => {
                    zbus::Message::method_call("/StatusNotifierItem", "ProvideXdgActivationToken")
                        .and_then(|b| b.destination(dest))
                        .and_then(|b| b.interface("org.kde.StatusNotifierItem"))
                        .and_then(|b| b.build(&(*token,)))
                }
                HostCall::Activate => zbus::Message::method_call("/StatusNotifierItem", "Activate")
                    .and_then(|b| b.destination(dest))
                    .and_then(|b| b.interface("org.kde.StatusNotifierItem"))
                    .and_then(|b| b.build(&(0i32, 0i32))),
                HostCall::Wait(d) => {
                    async_io::Timer::after(*d).await;
                    continue;
                }
                HostCall::MenuClick(id) => zbus::Message::method_call("/Menu", "Event")
                    .and_then(|b| b.destination(dest))
                    .and_then(|b| b.interface("com.canonical.dbusmenu"))
                    .and_then(|b| b.build(&(*id, "clicked", zvariant::Value::I32(0), 0u32))),
            };
            let msg = built.map_err(|e| format!("building the call: {e}"))?;
            conn.send(&msg).await.map_err(|e| format!("sending the call: {e}"))?;
        }
        conn.call_method(Some(dest), "/StatusNotifierItem", Some("org.freedesktop.DBus.Peer"), "Ping", &())
            .await
            .map(|_| ())
            .map_err(|e| format!("ping after the calls: {e}"))
    })
}

/// KWin's `minimized` for the app's window: `None` unless KWin lists exactly one.
fn kwin_minimised() -> Option<bool> {
    let list = kwin_windows(ui::APP_TITLE).ok()?;
    if list.len() != 1 {
        return None;
    }
    list[0].get("minimized").map(|v| v == "true")
}

/// The frame counter of the window registered in `repaint` (egui's own pass count).
fn passes_of(repaint: &crate::engine::Repaint) -> Option<u64> {
    repaint
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|ctx| ctx.cumulative_pass_nr())
}

/// The check's bar for a raise (in front within about half a second).
const RAISE_BAR_MS: u128 = 500;

/// One case of `raise` (and of `relaunch`): KWin minimises the app's window
/// (pid-keyed); the window's frame must then stall - no pass for 600 ms, where an open window
/// repaints every 250 ms (ui.rs, idle repaint) - or the case proves nothing and is red. Then
/// `act`: the tray host's calls (`raise`), or a second start of this program (`relaunch`; `act`
/// returns once that process has ended, so the restore is looked for from then on, and a time
/// is still counted from the moment `act` began). `act_name` names that moment in the detail.
/// With `expect = Some((token length, surface id))` KWin must report the window restored within
/// `bar_ms` of the start of `act`, the activation module must have sent EXACTLY ONE request in
/// this case, with that token length for that surface, from a thread that is not main's, and
/// frames must run again; with `None` the window must still be minimised a second after `act`
/// returned and nothing may have been sent (neither `last` nor the module's running total moved).
fn raise_case(
    dir: &std::path::Path,
    name: &str,
    act: &mut dyn FnMut() -> Result<(), String>,
    act_name: &str,
    bar_ms: u128,
    expect: Option<(usize, u32)>,
    repaint: &crate::engine::Repaint,
) -> (bool, String) {
    let st0 = crate::activate::ACTIVATOR.status();
    let before = st0.last.map(|l| l.at);
    let total_before = st0.sent_total;
    let tag = format!("sk_raise_{}", name.chars().filter(char::is_ascii_alphanumeric).collect::<String>());
    if let Err(e) = kwin_script(dir, &tag, &own_window_script(std::process::id(), "w.minimized = true;")) {
        return (false, format!("{name}: the minimise failed: {e}"));
    }
    std::thread::sleep(Duration::from_millis(500));
    let held = kwin_minimised() == Some(true);
    let f1 = passes_of(repaint);
    std::thread::sleep(Duration::from_millis(600));
    let f2 = passes_of(repaint);
    let stalled = f1.is_some() && f1 == f2;
    if !held || !stalled {
        return (
            false,
            format!(
                "{name}: KWin held the window minimised: {held}; its frame stalled (pass {f1:?} -> \
                 {f2:?} in 600 ms): {stalled} - with the main thread not stuck in its swap this case \
                 proves nothing"
            ),
        );
    }
    let clicked = Instant::now();
    if let Err(e) = act() {
        return (false, format!("{name}: {e}"));
    }
    match expect {
        Some((len, surface)) => {
            let restored_ms = kwin_restored_after(clicked);
            let pass_at_restore = passes_of(repaint);
            let status = crate::activate::ACTIVATOR.status();
            let sent_n = status.sent_total - total_before;
            let fresh = status.last.filter(|l| Some(l.at) != before && l.at >= clicked);
            let sent_ok = sent_n == 1
                && fresh.as_ref().is_some_and(|l| {
                    l.token_len == len && l.surface_id == surface && !l.from_pending && l.thread.as_deref() != Some("main")
                });
            let resumed = frames_resumed_after(repaint, f2);
            let ok = restored_ms.is_some_and(|ms| ms <= bar_ms) && sent_ok && resumed;
            (
                ok,
                format!(
                    "{}{name}: frame stalled at pass {f2:?}; KWin reported the window restored {} \
                     (bar {bar_ms} ms); request sent: {} ({sent_n} request(s) in this case, want exactly 1, a \
                     token of {len} bytes for surface {surface}, not from main); the frame counter read {pass_at_restore:?} \
                     at the restore and frames ran again within 1 s: {resumed}",
                    if ok { "" } else { "RED " },
                    restored_ms.map(|ms| format!("{ms} ms after {act_name}")).unwrap_or_else(|| "NEVER (2 s)".into()),
                    fresh
                        .map(|l| format!(
                            "{} ms after {act_name}, token {} bytes, surface {}, thread {:?}",
                            l.at.saturating_duration_since(clicked).as_millis(),
                            l.token_len,
                            l.surface_id,
                            l.thread
                        ))
                        .unwrap_or_else(|| "NONE".into()),
                ),
            )
        }
        None => {
            std::thread::sleep(Duration::from_millis(1000));
            let still = kwin_minimised() == Some(true);
            let st1 = crate::activate::ACTIVATOR.status();
            let nothing_sent = st1.last.map(|l| l.at) == before && st1.sent_total == total_before;
            let ok = still && nothing_sent;
            (
                ok,
                format!(
                    "{}{name}: frame stalled at pass {f2:?}; 1 s after {act_name} was over KWin still \
                     held it minimised: {still}; nothing was sent to the compositor: {nothing_sent}",
                    if ok { "" } else { "RED " },
                ),
            )
        }
    }
}

/// How long after `clicked` KWin first reports the app's window restored (polled every 5 ms);
/// `None` if not within 2 s of `clicked`.
fn kwin_restored_after(clicked: Instant) -> Option<u128> {
    let mut restored_ms = None;
    while clicked.elapsed() < Duration::from_millis(2000) {
        if kwin_minimised() == Some(false) {
            restored_ms = Some(clicked.elapsed().as_millis());
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    restored_ms
}

/// Whether the window's frame counter (`repaint`) runs past `stalled_at` within 1 s from now
/// (polled every 10 ms).
fn frames_resumed_after(repaint: &crate::engine::Repaint, stalled_at: Option<u64>) -> bool {
    let resume_by = Instant::now() + Duration::from_millis(1000);
    let mut resumed = false;
    while Instant::now() < resume_by {
        if passes_of(repaint) > stalled_at {
            resumed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    resumed
}

/// What the served tray item answers to `Properties.Get` for `Title` and `ToolTip`, read over
/// the bus the way a tray host reads them: `(title, tooltip title, tooltip description)`. The
/// hover text on a Plasma panel is the tooltip's title, so it must be the app's name.
fn read_tooltip(client: &zbus::Connection, dest: &str) -> Result<(String, String, String), String> {
    async_io::block_on(async {
        let get = |name: &'static str| async move {
            let reply = client
                .call_method(
                    Some(dest),
                    "/StatusNotifierItem",
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.kde.StatusNotifierItem", name),
                )
                .await
                .map_err(|e| format!("Get {name}: {e}"))?;
            reply
                .body()
                .deserialize::<zvariant::OwnedValue>()
                .map_err(|e| format!("Get {name}: {e}"))
        };
        let title = get("Title").await?;
        let title = String::try_from(title).map_err(|e| format!("Title is not a string: {e}"))?;
        let tip = get("ToolTip").await?;
        let zvariant::Value::Structure(fields) = &*tip else {
            return Err(format!("ToolTip is not a struct: {:?}", *tip));
        };
        let text = |i: usize| match fields.fields().get(i) {
            Some(zvariant::Value::Str(s)) => Ok(s.to_string()),
            other => Err(format!("ToolTip field {i} is not a string: {other:?}")),
        };
        Ok((title, text(2)?, text(3)?))
    })
}

/// `raise` and `raisetray`, on the check's hidden KWin with
/// the app's REAL window (`crate::run_window`) and the app's REAL tray objects
/// (`tray::serve_items`: the same item and menu `tray::run` serves) on the check's private bus,
/// handing to `crate::tray_open_or_quit` as main's tray handler does. The check plays
/// plasmashell: `ProvideXdgActivationToken` and then the click, back to back.
///
/// `raise`, the window MINIMISED with its frame stalled (each case checks the stall first):
/// (A) token + left click, then a second click with no token: KWin must restore the window
/// within `RAISE_BAR_MS`, exactly ONE request must have been sent (a token is used once), and it
/// must name this window's surface and come from the tray side, not from main; (D) token + the
/// menu's "Open SoftKnob": restored as in (A); (C) a 300-byte token + click: refused by
/// `Token::from_bus`, so nothing is sent and the window stays minimised; (B) a click with no
/// token: the plain click (nothing is sent, the window stays minimised while its frame is
/// stalled); (F) a valid token, then a refused one, then a click: the refused one cleared the
/// slot, so nothing is sent; (G) a token and a click only after `TOKEN_TTL` (real wait, about
/// 5.3 s): nothing is sent. Plus `Token::from_bus`'s bounds and its `Debug`, which must not
/// print the token. The handler is main's own (`crate::tray_notify`).
///
/// `raisetray`, the window CLOSED TO THE TRAY: after the session ended (the activation path
/// must have let go of the window), token + click must keep the token for the next window and
/// queue an Open; main's park loop (drain the queue, reopen on anything but Quit) is played
/// here, and the new window must send the waiting token with its own surface from its first
/// frame, on the main thread.
///
/// What the check's KWin cannot show: in this session nothing else is ever active, and KWin
/// lets any token activate a window when no window is active (kwin v6.8.4 activation.cpp:
/// 576-578) and puts a new window in front at map under KDE's default focus-stealing
/// prevention whatever the token (activation.cpp:635-650, workspace.cpp:978-994). So "KWin
/// takes KDE's real token over another active window" and "a window behind another one comes
/// to the front" are checked by hand on the desktop.
fn raise_steps(stand: &StandIn) -> Vec<Step> {
    let holder: Arc<Mutex<Option<App>>> = Arc::new(Mutex::new(Some(standin_app(stand))));
    let (queue, repaint, engine_tx) = {
        let guard = holder.lock().unwrap_or_else(|e| e.into_inner());
        let app = guard.as_ref().expect("just built");
        (Arc::clone(&app.tray_queue), Arc::clone(&app.engine.repaint), app.engine.sender())
    };
    let (wake_tx, _wake_rx) = std::sync::mpsc::channel::<()>();

    // Main's own tray handler: the very function `main` builds its
    // handler with, so a token not handed on there turns `raise` red. `raise` sends no Quit and
    // no Screen off through it, so it starts no watchdog and sends nothing to the engine.
    let notify: tray::Notify =
        crate::tray_notify(engine_tx, Arc::clone(&queue), wake_tx.clone(), Arc::clone(&repaint));
    let server = async_io::block_on(async {
        let conn = zbus::connection::Builder::session()
            .map_err(|e| format!("session bus: {e}"))?
            .build()
            .await
            .map_err(|e| format!("session bus: {e}"))?;
        tray::serve_items(&conn, notify).await.map_err(|e| format!("serving the tray objects: {e}"))?;
        Ok::<_, String>(conn)
    });
    let client = async_io::block_on(kwin_bus());
    let (server, client) = match (server, client) {
        (Ok(s), Ok(c)) => (s, c),
        (Err(e), _) | (_, Err(e)) => {
            return vec![step("raise", false, e.clone()), step("raisetray", false, e)];
        }
    };
    let dest = server.unique_name().map(|n| n.to_string()).unwrap_or_default();

    // `Token::from_bus`'s bounds, and its Debug.
    let long_ok = "a".repeat(crate::activate::TOKEN_MAX_LEN);
    let too_long = "a".repeat(crate::activate::TOKEN_MAX_LEN + 1);
    let bounds: [(&str, bool); 8] = [
        ("", false),
        ("kwin-17", true),
        (&long_ok, true),
        (&too_long, false),
        ("a b", false),
        ("a\nb", false),
        ("a\u{e9}", false),
        ("a\u{0}b", false),
    ];
    let wrong_bounds: Vec<String> = bounds
        .iter()
        .filter(|(raw, want)| crate::activate::Token::from_bus(raw).is_some() != *want)
        .map(|(raw, want)| format!("{} bytes {}", raw.len(), if *want { "refused" } else { "accepted" }))
        .collect();
    let debug_text = crate::activate::Token::from_bus("selftest-secret-token").map(|t| format!("{t:?}"));
    let debug_ok = debug_text.as_deref().is_some_and(|d| !d.contains("secret"));
    // The item and the menu run their calls inline, in the order
    // they arrive (`spawn = false`), read back through zbus's own switch. With spawning the order
    // is not promised, and zbus's one executor thread happens to keep it, so no played click can
    // tell the difference; this line can.
    let spawning = tray::method_spawning();
    let items_spawning: Vec<String> = spawning
        .iter()
        .filter(|(path, spawns)| *path != "/App" && *spawns)
        .map(|(path, _)| path.to_string())
        .collect();
    let items_inline = items_spawning.is_empty() && spawning.iter().filter(|(path, _)| *path != "/App").count() == 2;

    // ---- raise: the window open, then minimised ----
    let dir = stand.dir().to_path_buf();
    let (q1, r1, w1, d1, c1) =
        (Arc::clone(&queue), Arc::clone(&repaint), wake_tx.clone(), dest.clone(), client.clone());
    let helper = std::thread::spawn(move || raise_session(&dir, &c1, &d1, &q1, &w1, &r1));
    let _ = crate::run_window(&holder, true, Some((900.0, 600.0)));
    crate::release_closed_window();
    let (cases_ok, lines) = helper.join().unwrap_or_else(|_| (false, vec!["RED the helper thread panicked".into()]));
    if let Some(app) = holder.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        app.quitting = false; // the next session starts from a running app
    }
    let tooltip = read_tooltip(&client, &dest);
    let tooltip_ok = matches!(&tooltip, Ok((title, tip, extra))
        if !tip.is_empty() && tip == crate::ui::APP_TITLE && tip == title && extra.is_empty());
    let raise_ok = cases_ok && wrong_bounds.is_empty() && debug_ok && items_inline && tooltip_ok;
    let raise = step(
        "raise",
        raise_ok,
        format!(
            "the app's real window and real tray item/menu on the check's private bus; the check \
             plays plasmashell (`ProvideXdgActivationToken`, then the click, back to back). {}. \
             Token::from_bus bounds (empty, 7, {max}, {over} bytes, a space, a newline, non-ASCII, \
             a NUL): {}; Debug of a token prints {debug_text:?} (must not hold the token). The item \
             and the menu run each call inline, in arrival order (zbus's \
             Interface::spawn_tasks_for_methods false for both): {}. The item's \
             `ToolTip`, read over the bus as a tray host reads it (title, tooltip title, description): \
             {tooltip:?} (the tooltip title is what a Plasma panel shows on hover: it must be the \
             app's name, the same as `Title`, with an empty description: {tooltip_ok}). Not \
             provable here: KWin lets any token through when no window is active (kwin \
             activation.cpp:576-578), so KDE's real token over another active window, and a \
             window behind another one, are checked by hand on the desktop.",
            lines.join("; "),
            if wrong_bounds.is_empty() { "all as expected".to_string() } else { format!("WRONG: {}", wrong_bounds.join(", ")) },
            if items_inline { "yes".to_string() } else { format!("RED, spawning: {items_spawning:?} (read back: {spawning:?})") },
            max = crate::activate::TOKEN_MAX_LEN,
            over = crate::activate::TOKEN_MAX_LEN + 1,
        ),
    );

    // ---- raisetray: closed to the tray, then a click ----
    let status = crate::activate::ACTIVATOR.status();
    let let_go = status.published.is_none();
    let before = status.last.map(|l| l.at);
    let tray_token = "selftest-raise-tray";
    let clicked = Instant::now();
    let call = host_calls(&client, &dest, &[HostCall::Token(tray_token), HostCall::Activate]);
    let waiting = crate::activate::ACTIVATOR.status().pending;
    // main's park loop: drain what the tray asked for; anything but a Quit opens the window.
    let cmds: Vec<tray::TrayCmd> = queue.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
    let queued = cmds.contains(&tray::TrayCmd::OpenActivated);
    let reopen = !cmds.is_empty() && !cmds.contains(&tray::TrayCmd::Quit);
    let mut tray_line = String::from("the window was not opened again");
    let mut tray_ok = false;
    if reopen {
        let (q2, r2, w2) = (Arc::clone(&queue), Arc::clone(&repaint), wake_tx.clone());
        let helper =
            std::thread::spawn(move || raisetray_session(clicked, before, tray_token, &q2, &w2, &r2));
        let _ = crate::run_window(&holder, true, Some((900.0, 600.0)));
        crate::release_closed_window();
        let (ok, line) = helper.join().unwrap_or_else(|_| (false, "the helper thread panicked".into()));
        tray_ok = ok;
        tray_line = line;
        if let Some(app) = holder.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            app.quitting = false;
        }
    }
    let end = crate::activate::ACTIVATOR.status();
    let clean = end.published.is_none() && !end.pending;
    let raisetray_ok = let_go && call.is_ok() && waiting && queued && reopen && tray_ok && clean;
    let raisetray = step(
        "raisetray",
        raisetray_ok,
        format!(
            "the window CLOSED TO THE TRAY: after its session ended the activation path held no \
             window: {let_go}; token + left click ({}) kept the token for the next window: \
             {waiting}, and queued {cmds:?} (an Open that was activated: {queued}); main's park \
             loop played here opened the window again: {reopen}; {tray_line}; afterwards nothing \
             was held or waiting: {clean}. Not provable here: KWin keeps a token for a window \
             that has not painted yet and decides at its first map (kwin xdgactivationv1.cpp: \
             122-125, workspace.cpp:978-994), but in this session it puts a new window in front \
             with or without one (no other window is active, and KDE's default focus-stealing \
             prevention is Low) - whether a stricter setting honours it is the desktop's.",
            match &call {
                Ok(()) => "delivered".to_string(),
                Err(e) => format!("FAILED: {e}"),
            },
        ),
    );
    drop(server);
    vec![raise, raisetray]
}

/// Waits up to 20 s (polled every 100 ms) until KWin lists the app's window and the activation
/// path has published its surface. Answers the surface, or `None`.
fn wait_listed_and_published() -> Option<u32> {
    let listed_by = Instant::now() + Duration::from_secs(20);
    let mut surface = None;
    while Instant::now() < listed_by {
        if kwin_minimised().is_some() {
            if let Some(id) = crate::activate::ACTIVATOR.status().published {
                surface = Some(id);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    surface
}

/// `raise`'s helper thread, while main's thread runs the window: waits until KWin lists the
/// window and the activation path has published its surface, runs `raise_cases`, then ends
/// the session. Answers (all green, one line per check).
fn raise_session(
    dir: &std::path::Path,
    client: &zbus::Connection,
    dest: &str,
    queue: &Mutex<std::collections::VecDeque<tray::TrayCmd>>,
    wake: &std::sync::mpsc::Sender<()>,
    repaint: &crate::engine::Repaint,
) -> (bool, Vec<String>) {
    let mut lines = Vec::new();
    let surface = wait_listed_and_published();
    let unavailable = crate::activate::ACTIVATOR.status().unavailable;
    let mut ok = surface.is_some() && unavailable.is_none();
    if let Some(why) = unavailable {
        lines.push(format!("RED the activation path says it cannot work here: {why}"));
    }
    if let Some(surface) = surface {
        lines.push(format!("the window was listed by KWin and published (surface {surface})"));
        std::thread::sleep(Duration::from_millis(300)); // a few painted frames
        let (cases_ok, case_lines) = raise_cases(dir, client, dest, surface, repaint);
        ok &= cases_ok;
        lines.extend(case_lines);
    } else {
        lines.push("RED the window was never listed by KWin and published within 20 s".into());
    }
    // End the session whatever happened: restore the window (a minimised one never runs
    // the Close), then the Quit through the tray's delivery - not the watchdog.
    let restore = own_window_script(std::process::id(), "w.minimized = false;");
    if let Err(e) = kwin_script(dir, "sk_raise_restore", &restore) {
        ok = false;
        lines.push(format!("RED restore failed: {e}"));
    }
    std::thread::sleep(Duration::from_millis(300));
    crate::deliver_tray_cmd(tray::TrayCmd::Quit, queue, wake, repaint);
    (ok, lines)
}

/// `raise`'s six cases on the window published as `surface`, each through `raise_case`, in
/// the order below. Answers (all green, one line per case).
fn raise_cases(
    dir: &std::path::Path,
    client: &zbus::Connection,
    dest: &str,
    surface: u32,
    repaint: &crate::engine::Repaint,
) -> (bool, Vec<String>) {
    let mut ok = true;
    let mut lines = Vec::new();
    let a_token = "selftest-raise-a";
    let d_token = "selftest-raise-menu";
    let e_token = "selftest-raise-kept";
    let f_token = "selftest-raise-stale";
    let long = "x".repeat(300);
    // A case's name, what the tray host sends, and what must follow (`raise_case`).
    // Each case sets up its own slot with its own tokens, and is judged by what it sent
    // (`sent_total`), so none can be hidden by another one's leftovers. A sends a second
    // click straight after the first (a token is used once), which catches a `take` that only
    // peeked; F a valid token, then a refused one, then the click (a refused token clears the
    // slot), which catches a `put` that kept the old token; G a token the click finds past
    // `TOKEN_TTL`, which catches a missing age limit.
    type RaiseCase<'a> = (&'a str, Vec<HostCall<'a>>, Option<(usize, u32)>);
    let cases: [RaiseCase; 6] = [
        (
            "A token + left click, then a second click without a token",
            vec![HostCall::Token(a_token), HostCall::Activate, HostCall::Activate],
            Some((a_token.len(), surface)),
        ),
        ("D token + menu Open", vec![HostCall::Token(d_token), HostCall::MenuClick(1)], Some((d_token.len(), surface))),
        ("C 300-byte token + left click", vec![HostCall::Token(&long), HostCall::Activate], None),
        ("B left click, no token", vec![HostCall::Activate], None),
        (
            "F valid token, then a refused one, then a left click",
            vec![HostCall::Token(e_token), HostCall::Token(&long), HostCall::Activate],
            None,
        ),
        (
            "G token, a left click after its age limit",
            vec![
                HostCall::Token(f_token),
                HostCall::Wait(crate::activate::TOKEN_TTL + Duration::from_millis(300)),
                HostCall::Activate,
            ],
            None,
        ),
    ];
    for (name, calls, expect) in cases {
        let (case_ok, line) = raise_case(
            dir,
            name,
            &mut || host_calls(client, dest, &calls),
            "the click",
            RAISE_BAR_MS,
            expect,
            repaint,
        );
        ok &= case_ok;
        lines.push(line);
    }
    (ok, lines)
}

/// `raisetray`'s helper thread, while main's thread runs the reopened window: waits until
/// KWin lists it and it has published its surface, reads what the activation path sent for
/// it since `clicked` (`before`: the last send before the click), then ends the session.
/// Answers (green, the line).
fn raisetray_session(
    clicked: Instant,
    before: Option<Instant>,
    tray_token: &str,
    queue: &Mutex<std::collections::VecDeque<tray::TrayCmd>>,
    wake: &std::sync::mpsc::Sender<()>,
    repaint: &crate::engine::Repaint,
) -> (bool, String) {
    let listed_by = Instant::now() + Duration::from_secs(20);
    let mut seen = None;
    while Instant::now() < listed_by {
        if kwin_minimised().is_some() {
            let st = crate::activate::ACTIVATOR.status();
            if let Some(id) = st.published {
                seen = Some((clicked.elapsed().as_millis(), id, st.last));
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let result = match seen {
        Some((listed_ms, surface, last)) => {
            let fresh = last.filter(|l| Some(l.at) != before && l.at >= clicked);
            let ok = fresh.as_ref().is_some_and(|l| {
                l.from_pending && l.surface_id == surface && l.token_len == tray_token.len() && l.thread.as_deref() == Some("main")
            }) && listed_ms <= 2000;
            (
                ok,
                format!(
                    "the new window was listed by KWin and published (surface {surface}) \
                     {listed_ms} ms after the click (bar 2000 ms here; the desktop's is \
                     checked by hand); the waiting token was sent: {}",
                    fresh
                        .map(|l| format!(
                            "{} ms after the click, for surface {}, {} bytes, from the waiting \
                             slot: {}, thread {:?}",
                            l.at.saturating_duration_since(clicked).as_millis(),
                            l.surface_id,
                            l.token_len,
                            l.from_pending,
                            l.thread
                        ))
                        .unwrap_or_else(|| "NONE".into())
                ),
            )
        }
        None => (false, "the new window was never listed by KWin and published within 20 s".into()),
    };
    std::thread::sleep(Duration::from_millis(300));
    crate::deliver_tray_cmd(tray::TrayCmd::Quit, queue, wake, repaint);
    result
}

/// The private bus names the relaunch child may ring (`relaunch_child`
/// refuses any other), so neither the step nor a hand-typed child can reach the real app's
/// `io.github.elienop.SoftKnob` - on the check's private bus or on the user's.
pub(crate) const RELAUNCH_NAME_PREFIX: &str = "io.github.elienop.SoftKnob.SelfTest.Relaunch";

/// The token the step's "launcher" leaves in the relaunch child's environment. Any token passes
/// in the check's KWin (`raise` says why); this one only has to pass `Token::from_bus`.
const RELAUNCH_TOKEN: &str = "selftest-relaunch-launcher-token";

/// From the start of the second process to KWin's report of the restored window. Wider than a
/// tray click's `RAISE_BAR_MS` because it includes starting a process and its bus connection;
/// what is measured is printed.
const RELAUNCH_BAR_MS: u128 = 1500;

/// A first copy as built by an older version of this app - its `AppIface`, with the same
/// interface name, object path and one method (`Show`, no argument, zbus's default spawning),
/// with a counter where it called main's handler. zbus dispatches it as it dispatched the real
/// one; the step points a second start of THIS build at it.
struct OldAppIface {
    shows: Arc<AtomicUsize>,
}

#[zbus::interface(name = "io.github.elienop.SoftKnob")]
impl OldAppIface {
    fn show(&mut self) {
        self.shows.fetch_add(1, Ordering::SeqCst);
    }
}

/// What one relaunch child did.
struct RelaunchRun {
    status: Option<std::process::ExitStatus>,
    /// From the spawn to the moment the end was seen (polled every 2 ms).
    took_ms: Option<u128>,
    stdout: String,
    stderr: String,
    note: String,
}

impl RelaunchRun {
    fn never_started() -> Self {
        RelaunchRun {
            status: None,
            took_ms: None,
            stdout: String::new(),
            stderr: String::new(),
            note: "never started".into(),
        }
    }

    fn exit_ok(&self) -> bool {
        self.status.is_some_and(|s| s.code() == Some(0))
    }

    fn text(&self) -> String {
        format!(
            "{}, {}, stdout {:?}, stderr {:?}{}",
            self.took_ms.map(|ms| format!("ended {ms} ms after its spawn")).unwrap_or_else(|| "end not seen".into()),
            self.status.map(|s| s.to_string()).unwrap_or_else(|| "exit unknown".into()),
            self.stdout.trim(),
            self.stderr.trim(),
            if self.note.is_empty() { String::new() } else { format!(", note: {}", self.note) },
        )
    }
}

/// Starts this program as `--self-test <name> --relaunch-child` - a second start against the
/// first copy that holds `name` - with `launcher_token` in its environment as KDE's launcher
/// leaves it (`None`: both launcher variables removed, as a start from a terminal), and waits
/// for its end: 5 s, then a kill; 2 s for its output afterwards.
fn run_relaunch_child(name: &str, launcher_token: Option<&str>) -> RelaunchRun {
    let mut run = RelaunchRun { note: String::new(), ..RelaunchRun::never_started() };
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            run.note = format!("current_exe: {e}");
            return run;
        }
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--self-test").arg(name).arg("--relaunch-child");
    match launcher_token {
        Some(token) => cmd.env(LAUNCH_TOKEN_VAR, token).env(LAUNCH_ID_VAR, "selftest-relaunch-startup-id"),
        None => cmd.env_remove(LAUNCH_TOKEN_VAR).env_remove(LAUNCH_ID_VAR),
    };
    let spawned = Instant::now();
    let mut child = match cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            run.note = format!("the child did not start: {e}");
            return run;
        }
    };
    let out_reader = drain_pipe(child.stdout.take());
    let err_reader = drain_pipe(child.stderr.take());
    let end_by = Instant::now() + Duration::from_secs(5);
    while run.status.is_none() && Instant::now() < end_by {
        match child.try_wait() {
            Ok(Some(st)) => {
                run.status = Some(st);
                run.took_ms = Some(spawned.elapsed().as_millis());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(e) => {
                run.note = format!("try_wait: {e}");
                break;
            }
        }
    }
    if run.status.is_none() {
        run.note.push_str("still running after 5 s, killed; ");
        let _ = child.kill();
        run.status = child.wait().ok();
    }
    let read_by = Instant::now() + Duration::from_secs(2);
    run.stdout = reader_text(out_reader, read_by).unwrap_or_else(|| {
        run.note.push_str("stdout still open 2 s after the end; ");
        String::new()
    });
    run.stderr = reader_text(err_reader, read_by).unwrap_or_else(|| {
        run.note.push_str("stderr still open 2 s after the end; ");
        String::new()
    });
    run
}

/// `--self-test <name> --relaunch-child`: a second start of this program,
/// and nothing else. It refuses any name outside `RELAUNCH_NAME_PREFIX`, and a name nobody
/// holds (then the real tray thread would make THIS process the first copy and register an
/// item with the session's tray). Otherwise it runs the tray thread's real path
/// (`tray::spawn`: serve the objects, claim the name, find it taken, read the launcher's token
/// from the environment, ring the doorbell) - no engine, no window, no stand-in - and prints
/// main's own line for a second copy (`tray::second_copy_line`). Answers the exit code: 0 as
/// main's second copy; 1 or 2 when it was not a second copy.
pub fn relaunch_child(name: &str) -> i32 {
    if !name.starts_with(RELAUNCH_NAME_PREFIX) {
        eprintln!("relaunch child: {name:?} is not a self-test name (it rings only names under {RELAUNCH_NAME_PREFIX})");
        return 2;
    }
    let held = async_io::block_on(async {
        let conn = zbus::Connection::session().await.map_err(|e| format!("session bus: {e}"))?;
        let bus = zbus::names::BusName::try_from(name).map_err(|e| format!("{name:?}: {e}"))?;
        zbus::fdo::DBusProxy::new(&conn)
            .await
            .map_err(|e| e.to_string())?
            .name_has_owner(bus)
            .await
            .map_err(|e| e.to_string())
    });
    match held {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("relaunch child: nobody holds {name}, so this would be a first copy; it stops here");
            return 1;
        }
        Err(e) => {
            eprintln!("relaunch child: {e}");
            return 1;
        }
    }
    let notify: tray::Notify = Arc::new(|_, _| {});
    // A watcher name nobody owns, so even a child that became the first copy after
    // all (the holder gone between the check above and its claim) registers no icon anywhere.
    let rx = match tray::spawn(ui::APP_TITLE, notify, name, NO_WATCHER) {
        Ok(rx) => rx,
        Err(e) => {
            eprintln!("relaunch child: the tray thread did not start: {e}");
            return 1;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(tray::TrayMsg::Start(tray::TrayStart::SecondInstance(bell))) => {
                println!("{}", tray::second_copy_line(&bell));
                return 0;
            }
            Ok(tray::TrayMsg::Start(other)) => {
                eprintln!("relaunch child: the tray thread did not turn this start away as a second copy: {other:?}");
                return 1;
            }
            Ok(tray::TrayMsg::Note(_)) => {}
            Err(_) => {
                eprintln!("relaunch child: no verdict from the tray thread within 10 s");
                return 1;
            }
        }
    }
}

/// A second start brings the running copy's window forward with the
/// launcher's activation token. On the check's hidden KWin with the app's REAL window
/// (`crate::run_window`), the REAL doorbell object (`tray::serve_app`, the one `tray::run`
/// serves at `/App`) on a private bus name, and main's own tray handler (`crate::tray_notify`).
/// The second start is a real second process - this program as `--relaunch-child` - running
/// the tray thread's real second-copy path, with its token in its ENVIRONMENT as KDE's launcher
/// leaves it. With the window MINIMISED and its frame stalled (`raise_case` checks the stall):
/// (R1) a start with a token: KWin must report the window restored within `RELAUNCH_BAR_MS` of
/// the start, exactly one activation request must have left for this window's surface with that
/// token's length, not from main, and the child's line must say "sent: yes" without the token in
/// it; (R2) a start with no token: the window stays minimised, nothing is sent, the
/// first copy queued a plain Open (re-read and ask for attention), and the
/// line says "no (this start was given none)". (R3) the same start with a token
/// against a first copy as built by an older version (`OldAppIface`): its `Show` must still run,
/// once, and the line still says "sent: yes" (sent is all a second copy can know). (R4)
/// a start whose token is one byte over the bounds: nothing is sent for it,
/// the window stays minimised, the first copy queued one more plain Open, and the line says
/// "refused" - not "given none" - without the token in it. The
/// doorbell runs its calls inline, read back through zbus's own switch
/// (`tray::method_spawning`). Every child must exit 0 with nothing on stderr (a second copy
/// never runs `ddcutil` - this child has no engine at all, and main's second-copy arm queues
/// nothing, by reading). Not provable here: that KDE's launcher puts a token in the environment,
/// and that KWin honours that token over another active window - in this session nothing else
/// is active (see `raise`).
fn relaunch_step(stand: &StandIn) -> Step {
    // The token call and the `Show` behind it run in arrival order
    // only if the doorbell does not spawn a task per call; zbus's single executor thread happens
    // to keep the order either way, so no second start can tell the difference.
    let doorbell_spawns: Vec<bool> =
        tray::method_spawning().iter().filter(|(path, _)| *path == "/App").map(|(_, spawns)| *spawns).collect();
    let doorbell_inline = doorbell_spawns == [false];
    let holder: Arc<Mutex<Option<App>>> = Arc::new(Mutex::new(Some(standin_app(stand))));
    let (queue, repaint, engine_tx) = {
        let guard = holder.lock().unwrap_or_else(|e| e.into_inner());
        let app = guard.as_ref().expect("just built");
        (Arc::clone(&app.tray_queue), Arc::clone(&app.engine.repaint), app.engine.sender())
    };
    let (wake_tx, _wake_rx) = std::sync::mpsc::channel::<()>();
    let notify: tray::Notify =
        crate::tray_notify(engine_tx, Arc::clone(&queue), wake_tx.clone(), Arc::clone(&repaint));
    let first_name = format!("{RELAUNCH_NAME_PREFIX}.First{}", std::process::id());
    let old_name = format!("{RELAUNCH_NAME_PREFIX}.Old{}", std::process::id());
    let old_shows = Arc::new(AtomicUsize::new(0));
    let served = async_io::block_on(async {
        let claim = |conn: zbus::Connection, name: String| async move {
            match conn.request_name_with_flags(name.as_str(), zbus::fdo::RequestNameFlags::DoNotQueue.into()).await {
                Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => Ok(conn),
                other => Err(format!("{name} was not ours: {other:?}")),
            }
        };
        let first = zbus::connection::Builder::session()
            .map_err(|e| format!("session bus: {e}"))?
            .build()
            .await
            .map_err(|e| format!("session bus: {e}"))?;
        tray::serve_app(&first, notify).await.map_err(|e| format!("serving the doorbell: {e}"))?;
        let first = claim(first, first_name.clone()).await?;
        let old = zbus::connection::Builder::session()
            .map_err(|e| format!("session bus: {e}"))?
            .build()
            .await
            .map_err(|e| format!("session bus: {e}"))?;
        old.object_server()
            .at("/App", OldAppIface { shows: Arc::clone(&old_shows) })
            .await
            .map_err(|e| format!("serving the old doorbell: {e}"))?;
        let old = claim(old, old_name.clone()).await?;
        Ok::<_, String>((first, old))
    });
    let (first_conn, old_conn) = match served {
        Ok(pair) => pair,
        Err(e) => return step("relaunch", false, e),
    };

    let dir = stand.dir().to_path_buf();
    let (q1, r1, w1) = (Arc::clone(&queue), Arc::clone(&repaint), wake_tx.clone());
    let (n1, n_old, shows) = (first_name.clone(), old_name.clone(), Arc::clone(&old_shows));
    let helper = std::thread::spawn(move || -> (bool, Vec<String>) {
        let mut lines = Vec::new();
        let surface = wait_listed_and_published();
        let mut ok = surface.is_some();
        match surface {
            None => lines.push("RED the window was never listed by KWin and published within 20 s".into()),
            Some(surface) => {
                lines.push(format!("the window was listed by KWin and published (surface {surface})"));
                std::thread::sleep(Duration::from_millis(300)); // a few painted frames
                let yes = "Activation token sent: yes.";
                let none = "Activation token sent: no (this start was given none).";
                let refused = "Activation token sent: no (the one this start was given was refused by its bounds).";

                // (R1) a second start WITH the launcher's token.
                let (case_ok, line) = relaunch_with_token(&dir, &n1, surface, &r1, yes);
                ok &= case_ok;
                lines.push(line);

                // (R2) a second start with NO token (a terminal).
                let (case_ok, line) = relaunch_without_token(&dir, &n1, &q1, &r1, none);
                ok &= case_ok;
                lines.push(line);

                // (R3) a second start of THIS build against a first copy built by an older version.
                let (case_ok, line) = relaunch_against_old_copy(&n_old, &shows, yes);
                ok &= case_ok;
                lines.push(line);

                // (R4) a second start whose token is outside the
                // bounds (one byte too long): refused in the second copy, so only the `Show` goes.
                // The window is still minimised from R2, its frame stalled, so the queue still
                // holds R2's Open: R4 must add exactly one more plain Open.
                let (case_ok, line) = relaunch_token_over_bounds(&dir, &n1, &q1, &r1, refused);
                ok &= case_ok;
                lines.push(line);
            }
        }
        // End the session: restore the window (a minimised one never runs the Close), then the
        // Quit through the tray's delivery - not the watchdog.
        let restore = own_window_script(std::process::id(), "w.minimized = false;");
        if let Err(e) = kwin_script(&dir, "sk_relaunch_restore", &restore) {
            ok = false;
            lines.push(format!("RED restore failed: {e}"));
        }
        std::thread::sleep(Duration::from_millis(300));
        crate::deliver_tray_cmd(tray::TrayCmd::Quit, &q1, &w1, &r1);
        (ok, lines)
    });
    let _ = crate::run_window(&holder, true, Some((900.0, 600.0)));
    crate::release_closed_window();
    let (ok, lines) = helper.join().unwrap_or_else(|_| (false, vec!["RED the helper thread panicked".into()]));
    if let Some(app) = holder.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        app.quitting = false;
    }
    drop(first_conn);
    drop(old_conn);
    step(
        "relaunch",
        ok && doorbell_inline,
        format!(
            "a second start of this program (`--relaunch-child`, the tray thread's real second-copy \
             path) against the app's real window and real doorbell (`/App` on {first_name}) with main's \
             tray handler, on the check's hidden KWin and private bus. The doorbell runs each call \
             inline, in arrival order (zbus's Interface::spawn_tasks_for_methods read back: spawns \
             {doorbell_spawns:?}, want [false]): {doorbell_inline}. {}. Not provable here: that KDE's \
             launcher puts its token in the environment of the program it starts, and that KWin honours \
             that token over another active window (in this session nothing else is active, kwin \
             activation.cpp:576-578) - checked by hand on the desktop.",
            lines.join("; ")
        ),
    )
}

/// `relaunch`'s R1: a second start with the launcher's token, against the first copy that
/// holds `first`, on the window published as `surface`; its line must say `yes`. Answers
/// (green, the line).
fn relaunch_with_token(
    dir: &std::path::Path,
    first: &str,
    surface: u32,
    repaint: &crate::engine::Repaint,
    yes: &str,
) -> (bool, String) {
    let mut r1_run = None;
    let (case_ok, line) = raise_case(
        dir,
        "R1 a second start with the launcher's token in its environment",
        &mut || {
            r1_run = Some(run_relaunch_child(first, Some(RELAUNCH_TOKEN)));
            Ok(())
        },
        "the second start",
        RELAUNCH_BAR_MS,
        Some((RELAUNCH_TOKEN.len(), surface)),
        repaint,
    );
    let child = r1_run.unwrap_or_else(RelaunchRun::never_started);
    let child_ok = child.exit_ok()
        && child.stderr.trim().is_empty()
        && child.note.is_empty()
        && child.stdout.lines().count() == 1
        && child.stdout.contains(yes)
        && !child.stdout.contains(RELAUNCH_TOKEN);
    (
        case_ok && child_ok,
        format!(
            "{line}; the second start: {} (one line, saying \"{yes}\" and not the token: {child_ok})",
            child.text()
        ),
    )
}

/// `relaunch`'s R2: a second start with no token, against the first copy that holds `first`;
/// its line must say `none`, and the first copy must queue a plain Open. Answers (green, the
/// line).
fn relaunch_without_token(
    dir: &std::path::Path,
    first: &str,
    queue: &Mutex<std::collections::VecDeque<tray::TrayCmd>>,
    repaint: &crate::engine::Repaint,
    none: &str,
) -> (bool, String) {
    let mut r2_run = None;
    let (case_ok, line) = raise_case(
        dir,
        "R2 a second start with no token",
        &mut || {
            r2_run = Some(run_relaunch_child(first, None));
            Ok(())
        },
        "the second start",
        RELAUNCH_BAR_MS,
        None,
        repaint,
    );
    // The window is still minimised, so its stalled frame has not drained the queue.
    let queued: Vec<tray::TrayCmd> = queue.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().collect();
    let plain_open = queued.contains(&tray::TrayCmd::Open) && !queued.contains(&tray::TrayCmd::OpenActivated);
    let child = r2_run.unwrap_or_else(RelaunchRun::never_started);
    let child_ok = child.exit_ok()
        && child.stderr.trim().is_empty()
        && child.note.is_empty()
        && child.stdout.lines().count() == 1
        && child.stdout.contains(none);
    (
        case_ok && plain_open && child_ok,
        format!(
            "{line}; the first copy queued {queued:?} (a plain Open, so it re-reads and asks for \
             attention when it next paints: {plain_open}); the second start: {} (one line, saying \
             \"{none}\": {child_ok})",
            child.text()
        ),
    )
}

/// `relaunch`'s R3: a second start with a token against `old`, a first copy as built by an
/// older version, whose `Show` calls `shows` counts; its line must say `yes`. Answers (green, the
/// line).
fn relaunch_against_old_copy(old: &str, shows: &AtomicUsize, yes: &str) -> (bool, String) {
    let total_before = crate::activate::ACTIVATOR.status().sent_total;
    let child = run_relaunch_child(old, Some(RELAUNCH_TOKEN));
    let shown_by = Instant::now() + Duration::from_secs(1);
    while shows.load(Ordering::SeqCst) == 0 && Instant::now() < shown_by {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100)); // a second `Show` would have come by now
    let old_shown = shows.load(Ordering::SeqCst);
    let untouched = crate::activate::ACTIVATOR.status().sent_total == total_before;
    let child_ok = child.exit_ok() && child.stderr.trim().is_empty() && child.note.is_empty() && child.stdout.contains(yes);
    let case_ok = old_shown == 1 && untouched && child_ok;
    (
        case_ok,
        format!(
            "{}R3 the same start (with a token) against a first copy as built by an older version (only \
             `Show`, no argument): its Show ran {old_shown} time(s) (want 1: the window is still \
             asked to show; the token call it does not know is answered with UnknownMethod and runs \
             nothing); this window's activation path sent nothing: {untouched}; the second start: {}",
            if case_ok { "" } else { "RED " },
            child.text()
        ),
    )
}

/// `relaunch`'s R4: a second start whose token is one byte over the bounds, against the first
/// copy that holds `first`; its line must say `refused`, and the first copy must queue one
/// more plain Open. Answers (green, the line).
fn relaunch_token_over_bounds(
    dir: &std::path::Path,
    first: &str,
    queue: &Mutex<std::collections::VecDeque<tray::TrayCmd>>,
    repaint: &crate::engine::Repaint,
    refused: &str,
) -> (bool, String) {
    let over = "r".repeat(crate::activate::TOKEN_MAX_LEN + 1);
    let queued_before: Vec<tray::TrayCmd> = queue.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().collect();
    let mut r4_run = None;
    let (case_ok, line) = raise_case(
        dir,
        "R4 a second start with a token over the bounds",
        &mut || {
            r4_run = Some(run_relaunch_child(first, Some(&over)));
            Ok(())
        },
        "the second start",
        RELAUNCH_BAR_MS,
        None,
        repaint,
    );
    let queued: Vec<tray::TrayCmd> = queue.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().collect();
    let one_more_open = queued.len() == queued_before.len() + 1
        && queued.starts_with(&queued_before)
        && queued.last() == Some(&tray::TrayCmd::Open)
        && !queued.contains(&tray::TrayCmd::OpenActivated);
    let child = r4_run.unwrap_or_else(RelaunchRun::never_started);
    let child_ok = child.exit_ok()
        && child.stderr.trim().is_empty()
        && child.note.is_empty()
        && child.stdout.lines().count() == 1
        && child.stdout.contains(refused)
        && !child.stdout.contains(&over);
    (
        case_ok && one_more_open && child_ok,
        format!(
            "{}{line}; the first copy's queue went {queued_before:?} -> {queued:?} (one more plain Open, \
             nothing activated: {one_more_open}); the second start: {} (one line, saying \
             \"{refused}\" and not the token: {child_ok})",
            if case_ok && !(one_more_open && child_ok) { "RED " } else { "" },
            child.text()
        ),
    )
}

/// The private tray watcher a check stages. With the hidden child's doorbell
/// name (under `RELAUNCH_NAME_PREFIX`, so a relaunch child may ring it) it is keyed on the
/// self-test's own process id, so the step and its child agree on both without a word on the
/// command line.
const WATCHER_NAME_PREFIX: &str = "io.github.elienop.SoftKnob.SelfTest.Watcher";

/// The watcher name a relaunch child is given - one nobody ever owns.
const NO_WATCHER: &str = "io.github.elienop.SoftKnob.SelfTest.Watcher.None";

/// The doorbell name and the watcher name of a hidden child whose parent is `parent`.
fn hidden_names_for(parent: u32) -> (String, String) {
    (format!("{RELAUNCH_NAME_PREFIX}.Hidden{parent}"), format!("{WATCHER_NAME_PREFIX}{parent}"))
}

/// The names `--self-test <folder> --hidden-child` claims and registers with (main.rs
/// `HIDDEN_CHILD_FLAG`): its parent's, never `io.github.elienop.SoftKnob` or KDE's watcher.
pub(crate) fn hidden_child_names() -> (String, String) {
    hidden_names_for(std::os::unix::process::parent_id())
}

/// The check's stand-in for KDE's tray watcher (kded6's
/// `org.kde.StatusNotifierWatcher` object), served on the check's private bus under a private
/// name. It writes down every `RegisterStatusNotifierItem` and answers it only once `hold` is
/// false - at the login of 2026-12-21 KDE's watcher took about 30 s to answer.
struct FakeWatcher {
    calls: Arc<Mutex<Vec<String>>>,
    hold: Arc<AtomicBool>,
    answered: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl FakeWatcher {
    async fn register_status_notifier_item(&self, service: String) {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).push(service);
        while self.hold.load(Ordering::SeqCst) {
            async_io::Timer::after(Duration::from_millis(10)).await;
        }
        self.answered.fetch_add(1, Ordering::SeqCst);
    }
}

/// One staged watcher: its connection (which owns the watcher name) and what it saw.
struct Watcher {
    conn: zbus::Connection,
    name: String,
    calls: Arc<Mutex<Vec<String>>>,
    hold: Arc<AtomicBool>,
    answered: Arc<AtomicUsize>,
}

impl Watcher {
    /// Serves a `FakeWatcher` and claims `name` with `DoNotQueue` (it never takes the name from
    /// anyone), holding every answer while `hold` is set.
    fn start(name: &str, hold: bool) -> Result<Watcher, String> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let hold = Arc::new(AtomicBool::new(hold));
        let answered = Arc::new(AtomicUsize::new(0));
        let object = FakeWatcher { calls: Arc::clone(&calls), hold: Arc::clone(&hold), answered: Arc::clone(&answered) };
        let conn = async_io::block_on(async {
            let conn = kwin_bus().await?;
            conn.object_server()
                .at("/StatusNotifierWatcher", object)
                .await
                .map_err(|e| format!("serving the watcher: {e}"))?;
            match conn.request_name_with_flags(name, zbus::fdo::RequestNameFlags::DoNotQueue.into()).await {
                Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => Ok(conn),
                other => Err(format!("{name} was not ours: {other:?}")),
            }
        })?;
        Ok(Watcher { conn, name: name.to_string(), calls, hold, answered })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn answered(&self) -> usize {
        self.answered.load(Ordering::SeqCst)
    }

    /// From now on every registration is answered, the held ones too.
    fn release(&self) {
        self.hold.store(false, Ordering::SeqCst);
    }

    /// The watcher goes away, as when kded6 ends: held calls are let go, the name is given up
    /// (the bus reports the owner gone), and the connection closes.
    fn stop(self) {
        self.release();
        let _ = async_io::block_on(self.conn.release_name(self.name.as_str()));
        drop(self.conn);
    }
}

/// Whether `name` has an owner on the check's bus.
fn bus_has_owner(name: &str) -> Result<bool, String> {
    async_io::block_on(async {
        let conn = kwin_bus().await?;
        let bus = zbus::names::BusName::try_from(name).map_err(|e| format!("{name:?}: {e}"))?;
        zbus::fdo::DBusProxy::new(&conn)
            .await
            .map_err(|e| e.to_string())?
            .name_has_owner(bus)
            .await
            .map_err(|e| e.to_string())
    })
}

/// Polls `done` every 20 ms until it holds or `within` has passed; answers whether it held.
fn wait_for(within: Duration, mut done: impl FnMut() -> bool) -> bool {
    let by = Instant::now() + within;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= by {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The call lines of a stand-in log (its `#done` echoes left out).
fn call_lines(log: &str) -> Vec<String> {
    log.lines().filter(|l| !l.starts_with("#done")).map(String::from).collect()
}

/// What one start does to the monitor, as a stand-in logs it: the calls `Job::Detect` makes
/// (`detect`, the screen's mode, the capabilities, the first read) and how many of them log a
/// `#done` line when they end. Measured on a fresh stand-in and engine, until the reading is in.
fn start_calls() -> Result<(Vec<String>, usize), String> {
    let stand = StandIn::create()?;
    let engine = Engine::start(stand.programs.clone());
    engine.send(Job::Detect);
    let read = wait_event(&engine, Duration::from_secs(8), |e| matches!(e, Event::Values(_)));
    drop(engine);
    let log = stand.call_log();
    match read {
        Some(_) => Ok((call_lines(&log), log.lines().filter(|l| l.starts_with("#done")).count())),
        None => Err(format!("a start on a fresh stand-in gave no reading within 8 s (log: {log:?})")),
    }
}

/// A hidden child's start is complete: its stand-in log holds exactly the calls of one start,
/// each ended.
fn start_done(log: &str, start: &(Vec<String>, usize)) -> bool {
    call_lines(log) == start.0 && log.lines().filter(|l| l.starts_with("#done")).count() == start.1
}

/// One `--self-test <folder> --hidden-child --hidden` process - main's own start, `--hidden`,
/// on a stand-in inside `folder` and the parent's private names (`hidden_child_names`). Both
/// launcher variables are removed from its environment. Killed and reaped when dropped, if it
/// is still running.
struct HiddenChild {
    child: std::process::Child,
    out: Option<std::thread::JoinHandle<String>>,
    err: Option<std::thread::JoinHandle<String>>,
}

impl HiddenChild {
    fn spawn(folder: &std::path::Path) -> Result<HiddenChild, String> {
        HiddenChild::spawn_with(folder, true)
    }

    /// `with_hidden` false leaves out the real `--hidden`, which main must refuse (exit 2).
    fn spawn_with(folder: &std::path::Path, with_hidden: bool) -> Result<HiddenChild, String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--self-test").arg(folder).arg("--hidden-child");
        if with_hidden {
            // The real flag of a start at login: main decides "hidden" from this word alone.
            cmd.arg("--hidden");
        }
        let mut child = cmd
            .env_remove(LAUNCH_TOKEN_VAR)
            .env_remove(LAUNCH_ID_VAR)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("the hidden child did not start: {e}"))?;
        let out = drain_pipe(child.stdout.take());
        let err = drain_pipe(child.stderr.take());
        Ok(HiddenChild { child, out, err })
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Its end within `within` (polled every 5 ms): the status and the ms it took.
    fn end_within(&mut self, within: Duration) -> Option<(std::process::ExitStatus, u128)> {
        let from = Instant::now();
        while from.elapsed() < within {
            match self.child.try_wait() {
                Ok(Some(st)) => return Some((st, from.elapsed().as_millis())),
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => return None,
            }
        }
        None
    }

    /// Kills it if it is still running, reaps it, and answers its stdout and stderr (each read
    /// within 2 s; `None` if something still held the pipe then).
    fn finish(&mut self) -> (Option<String>, Option<String>) {
        if self.running() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        let by = Instant::now() + Duration::from_secs(2);
        (reader_text(self.out.take(), by), reader_text(self.err.take(), by))
    }
}

impl Drop for HiddenChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What both hidden-child steps check before they start their child - KWin lists no
/// app window (one of an earlier step gets 3 s to go), and nobody owns the doorbell or the
/// watcher name.
fn hidden_child_preflight(app_name: &str, watcher_name: &str) -> Result<(), String> {
    if !wait_for(Duration::from_secs(3), || matches!(kwin_windows(ui::APP_TITLE), Ok(l) if l.is_empty())) {
        return Err(format!("KWin still listed an app window 3 s before the child: {:?}", kwin_windows(ui::APP_TITLE)));
    }
    for name in [app_name, watcher_name] {
        match bus_has_owner(name) {
            Ok(false) => {}
            other => return Err(format!("{name} is not free before the child starts: {other:?}")),
        }
    }
    Ok(())
}

/// The second start of `traylate` and `trayslow` (a start from the application menu, with no
/// launcher token): `relaunch`'s child, pointed at the hidden child's doorbell. Answers whether it
/// was turned away like any second start - exit 0, nothing on stderr, one line saying the running copy was
/// asked to show its window - and its report.
fn second_start(app_name: &str) -> (bool, String) {
    let run = run_relaunch_child(app_name, None);
    let ok = run.exit_ok()
        && run.stderr.trim().is_empty()
        && run.note.is_empty()
        && run.stdout.lines().count() == 1
        && run.stdout.contains("Another copy is already running; it was asked to show its window.")
        && run.stdout.contains("Activation token sent: no (this start was given none).");
    (ok, run.text())
}

/// A start at login, `--hidden`, while the tray is
/// not ready - first no watcher on the bus at all, then one that takes the registration and never
/// answers (KDE's watcher at the login of 2026-12-21, which another app's call timed out on). The
/// child is this program as `--self-test <folder> --hidden-child`: main's own start from the
/// verdict to the park loop (main.rs `HIDDEN_CHILD_FLAG`), on a stand-in and private names, on
/// the check's private bus and hidden KWin. (1) Its start makes exactly the calls one start makes
/// (`start_calls`), each ended, within 10 s. (2) For 1 s with no watcher on the bus it keeps
/// running (an earlier version ended such a start in milliseconds) and
/// reads nothing more. (3) The watcher appears and holds every answer: the child's registration
/// reaches it within 3 s, exactly once, from `org.kde.StatusNotifierItem-<pid>-1`, and 500 ms
/// later nothing more was read or registered. (4) A second start (a relaunch child, no token) is
/// turned away like any second start, exit 0 with its one line, and (5) KWin lists the first copy's window
/// within 10 s: the waiting copy is reachable. (6) KWin closes that window (pid-keyed, the X):
/// no icon is up - the watcher never answered - so the copy quits, exit 0, within 3 s, nothing on
/// stderr. Answers the step and the child's stand-in log as it stood before the close (its folder
/// goes with it).
fn tray_late_step(start: &Result<(Vec<String>, usize), String>) -> (Step, String) {
    let start = match start {
        Ok(s) => s,
        Err(e) => return (step("traylate", false, e.clone()), String::new()),
    };
    let base = match StandIn::create() {
        Ok(s) => s,
        Err(e) => return (step("traylate", false, e), String::new()),
    };
    let (app_name, watcher_name) = hidden_names_for(std::process::id());
    if let Err(e) = hidden_child_preflight(&app_name, &watcher_name) {
        return (step("traylate", false, e), String::new());
    }
    let mut child = match HiddenChild::spawn(base.dir()) {
        Ok(c) => c,
        Err(e) => return (step("traylate", false, e), String::new()),
    };
    let sni = format!("org.kde.StatusNotifierItem-{}-1", child.pid());
    let log = || child_standin_logs(base.dir());
    let mut lines = Vec::new();

    // (1) The start.
    let started = wait_for(Duration::from_secs(10), || start_done(&log(), start));
    lines.push(format!("(1) its start made exactly one start's {} calls, each ended: {started}", start.0.len()));
    // (2) No watcher on the bus: a floor of 1 s, which an earlier version that ended such a
    // start would not survive.
    std::thread::sleep(Duration::from_secs(1));
    let alive_alone = child.running();
    let quiet_alone = start_done(&log(), start);
    lines.push(format!(
        "(2) 1 s with no watcher on the bus: still running {alive_alone}, nothing more read {quiet_alone}"
    ));
    // (3) The watcher appears and never answers.
    let watcher = match Watcher::start(&watcher_name, true) {
        Ok(w) => Some(w),
        Err(e) => {
            lines.push(format!("RED the watcher could not be staged: {e}"));
            None
        }
    };
    let reached = watcher
        .as_ref()
        .is_some_and(|w| wait_for(Duration::from_secs(3), || !w.calls().is_empty()));
    std::thread::sleep(Duration::from_millis(500)); // a second call or a read would have come by now
    let calls = watcher.as_ref().map(Watcher::calls).unwrap_or_default();
    let once = calls == [sni.clone()];
    let quiet_held = start_done(&log(), start);
    let alive_held = child.running();
    lines.push(format!(
        "(3) the watcher appeared and holds every answer: the registration reached it {reached}, calls {calls:?} \
         (want exactly [{sni:?}]: {once}), nothing more read {quiet_held}, still running {alive_held}"
    ));
    // (4) A second start while the first one waits.
    let (bell_ok, bell) = second_start(&app_name);
    lines.push(format!("(4) a second start: turned away like any second start {bell_ok}: {bell}"));
    // (5) The first copy's window.
    let listed = wait_for(Duration::from_secs(10), || matches!(kwin_windows(ui::APP_TITLE), Ok(l) if l.len() == 1));
    lines.push(format!("(5) KWin lists the waiting copy's window: {listed}"));
    // (6) The X with no icon up.
    let final_log = log();
    let closed = kwin_script(base.dir(), "sk_traylate_close", &own_window_script(child.pid(), "w.closeWindow();"));
    let ended = child.end_within(Duration::from_secs(3));
    let (stdout, stderr) = child.finish();
    let end_ok = matches!(ended, Some((st, _)) if st.code() == Some(0));
    let stderr_ok = stderr.as_deref().is_some_and(|t| t.trim().is_empty());
    lines.push(format!(
        "(6) KWin closed it ({closed:?}) with no icon up: {}, stderr {:?} (want empty), stdout {:?}",
        match ended {
            Some((st, ms)) => format!("the copy ended {ms} ms later, {st}"),
            None => "the copy had NOT ended 3 s later and was killed".to_string(),
        },
        stderr.as_deref().unwrap_or("<still open after 2 s>").trim(),
        stdout.as_deref().unwrap_or("<still open after 2 s>").trim(),
    ));
    if let Some(w) = watcher {
        w.stop();
    }
    let ok = started
        && alive_alone
        && quiet_alone
        && reached
        && once
        && quiet_held
        && alive_held
        && bell_ok
        && listed
        && closed.is_ok()
        && end_ok
        && stderr_ok;
    (
        step(
            "traylate",
            ok,
            format!(
                "a start at login (`--hidden`) as a child running main's own start on a stand-in and private \
                 names (`--self-test <folder> --hidden-child`), on the check's private bus and hidden KWin, \
                 while no tray watcher exists and then one that never answers. One start's calls, measured \
                 first: {:?}. {}. Not provable here: KDE's own watcher and plasmashell drawing the icon - checked \
                 by hand at a real login.",
                start.0,
                lines.join("; ")
            ),
        ),
        final_log,
    )
}

/// A start at login, `--hidden`,
/// while the tray watcher is there but slow - the login case: the watcher's name has an owner that
/// does not answer. The same child as `traylate`. (1) The watcher is on the bus before the child
/// starts and holds every answer; the child's registration reaches it within 5 s. (2) While it is
/// still held, the child's whole start is logged (exactly one start's calls, each ended; within
/// 5 s): the verdict, which lets `Detect` go, did not wait for the watcher. (3) A second start is
/// turned away like any second start and KWin lists the copy's window (both during the hold). (4) The watcher
/// answers only `SLOW_WATCHER_HOLD` (27 s) after the call came - longer than main's 15 s verdict
/// deadline (`VERDICT_DEADLINE_MS`, which once covered the watcher too) and the 25 s default
/// reply timeout of libdbus and Qt - and the child is still running
/// then; once it answered, KWin closes the window (the X): the icon is up, so the copy stays -
/// still running 1 s later. That is what pins "waits however slow": a registration that gave up at
/// any shorter patience would leave the icon down, and this X would then quit the copy. (5) The
/// watcher restarts (kded6 ending and coming back): it gives up its name, a new one takes it and
/// answers at once; the child registers with the new one exactly once within 3 s, and
/// nothing more was read. (6) The tray menu's Quit (`Event(4, "clicked")` on the item's own name,
/// as plasmashell sends it) ends it within 2 s, exit 0, nothing on stderr. (7) The icon coming
/// DOWN when the watcher leaves (`icon.set(false)` in `keep_in_tray`): a fresh child registers
/// with a watcher that answers at once; a second start opens its window; the watcher leaves for
/// good; the X then quits the copy within 2 s, exit 0 - a flag that stayed up would park it.
fn tray_slow_step(start: &Result<(Vec<String>, usize), String>) -> (Step, String) {
    let start = match start {
        Ok(s) => s,
        Err(e) => return (step("trayslow", false, e.clone()), String::new()),
    };
    let base = match StandIn::create() {
        Ok(s) => s,
        Err(e) => return (step("trayslow", false, e), String::new()),
    };
    let (app_name, watcher_name) = hidden_names_for(std::process::id());
    if let Err(e) = hidden_child_preflight(&app_name, &watcher_name) {
        return (step("trayslow", false, e), String::new());
    }
    // (1) The watcher first.
    let first = match Watcher::start(&watcher_name, true) {
        Ok(w) => w,
        Err(e) => return (step("trayslow", false, format!("the watcher could not be staged: {e}")), String::new()),
    };
    let mut child = match HiddenChild::spawn(base.dir()) {
        Ok(c) => c,
        Err(e) => {
            first.stop();
            return (step("trayslow", false, e), String::new());
        }
    };
    let sni = format!("org.kde.StatusNotifierItem-{}-1", child.pid());
    let log = || child_standin_logs(base.dir());
    let mut lines = Vec::new();
    let reached = wait_for(Duration::from_secs(5), || !first.calls().is_empty());
    let reached_at = Instant::now();
    lines.push(format!("(1) the watcher was there first and holds every answer; the registration reached it: {reached}"));
    // (2) The start, while the registration is held.
    let started = wait_for(Duration::from_secs(5), || start_done(&log(), start));
    // (3) A second start, and the window - both during the hold, so the long wait below is not
    // spent on nothing.
    let (bell_ok, bell) = second_start(&app_name);
    let listed = wait_for(Duration::from_secs(10), || matches!(kwin_windows(ui::APP_TITLE), Ok(l) if l.len() == 1));
    lines.push(format!("(3) a second start: turned away like any second start {bell_ok}: {bell}; KWin lists the copy's window: {listed}"));
    // (4) The hold, to the end.
    let held_through = first.answered() == 0;
    let floor = reached_at + SLOW_WATCHER_HOLD;
    let now = Instant::now();
    if floor > now {
        std::thread::sleep(floor - now);
    }
    let alive_at_answer = child.running();
    let held_ms = reached_at.elapsed().as_millis();
    first.release();
    let answered = wait_for(Duration::from_secs(2), || first.answered() == 1);
    lines.push(format!(
        "(2) while the watcher still held the registration, the child's whole start was logged: {started}, and \
         the registration was still unanswered then: {held_through}"
    ));
    // The X once the watcher answered: the icon is up, so the copy stays.
    std::thread::sleep(Duration::from_millis(300)); // the answer reaches the child, the flag goes up
    let closed = kwin_script(base.dir(), "sk_trayslow_close", &own_window_script(child.pid(), "w.closeWindow();"));
    let stayed = child.end_within(Duration::from_secs(1)).is_none();
    lines.push(format!(
        "(4) still running when the watcher answered {held_ms} ms after the call: {alive_at_answer}; answered: \
         {answered}; KWin closed the window ({closed:?}) with the icon up: still running 1 s later: {stayed}"
    ));
    // (5) The watcher restarts.
    // The window opened in (3) read the monitor once, as every opened window does (the poll is
    // gone, a raise reads once): what the restart must not add to is the log as it stands now.
    let before_restart = {
        let l = log();
        (call_lines(&l), l.lines().filter(|x| x.starts_with("#done")).count())
    };
    let first_calls = first.calls();
    first.stop();
    let second = match Watcher::start(&watcher_name, false) {
        Ok(w) => Some(w),
        Err(e) => {
            lines.push(format!("RED the new watcher could not be staged: {e}"));
            None
        }
    };
    let again = second
        .as_ref()
        .is_some_and(|w| wait_for(Duration::from_secs(3), || w.answered() >= 1));
    std::thread::sleep(Duration::from_millis(300)); // a second registration would have come by now
    let second_calls = second.as_ref().map(Watcher::calls).unwrap_or_default();
    let re_registered = first_calls == [sni.clone()] && second_calls == [sni.clone()];
    let quiet = start_done(&log(), &before_restart);
    lines.push(format!(
        "(5) the watcher restarted: first {first_calls:?}, the new one {second_calls:?} and answered {again} (want \
         exactly [{sni:?}] each: {re_registered}); nothing more read: {quiet}"
    ));
    // (6) The tray's Quit.
    let final_log = log();
    let clicked = menu_click(&sni, 4);
    let ended = child.end_within(Duration::from_secs(2));
    let (stdout, stderr) = child.finish();
    let end_ok = matches!(ended, Some((st, _)) if st.code() == Some(0));
    let stderr_ok = stderr.as_deref().is_some_and(|t| t.trim().is_empty());
    lines.push(format!(
        "(6) the tray menu's Quit ({clicked:?}): {}, stderr {:?} (want empty), stdout {:?}",
        match ended {
            Some((st, ms)) => format!("the copy ended {ms} ms later, {st}"),
            None => "the copy had NOT ended 2 s later and was killed".to_string(),
        },
        stderr.as_deref().unwrap_or("<still open after 2 s>").trim(),
        stdout.as_deref().unwrap_or("<still open after 2 s>").trim(),
    ));
    if let Some(w) = second {
        w.stop();
    }
    // (7) The icon coming down.
    let (down_ok, down) = tray_down_phase(&app_name, &watcher_name);
    lines.push(format!("(7) {down}"));
    let ok = reached
        && started
        && held_through
        && down_ok
        && alive_at_answer
        && answered
        && again
        && re_registered
        && quiet
        && bell_ok
        && listed
        && closed.is_ok()
        && stayed
        && clicked.is_ok()
        && end_ok
        && stderr_ok;
    (
        step(
            "trayslow",
            ok,
            format!(
                "a start at login (`--hidden`) as `traylate`'s child, with the tray watcher on the bus from the \
                 start but slow to answer, then restarting. {}. Not provable here: KDE's own watcher and \
                 plasmashell drawing the icon - checked by hand at a real login.",
                lines.join("; ")
            ),
        ),
        final_log,
    )
}

/// How long `trayslow`'s watcher holds the registration: longer than every patience a regression
/// is likely to bring back - main's 15 s verdict deadline (`VERDICT_DEADLINE_MS`, which once
/// covered the watcher too), and the 25 s default reply timeout of libdbus and Qt - counted from
/// the call's arrival.
const SLOW_WATCHER_HOLD: Duration = Duration::from_secs(27);

/// `trayslow` (7): the icon goes DOWN when the watcher leaves. A
/// fresh child registers with a watcher that answers at once (the icon is up); a second start
/// opens its window; the watcher gives up its name and does not come back; 500 ms later KWin
/// closes the window (the X). With the icon down the copy quits within 2 s, exit 0, nothing on
/// stderr; a flag that stayed up would park it. First, the same child WITHOUT the real `--hidden`
/// must be refused at once (exit 2): main decides "hidden" from that flag alone.
/// Answers whether it held, and the line for the step.
fn tray_down_phase(app_name: &str, watcher_name: &str) -> (bool, String) {
    let base = match StandIn::create() {
        Ok(s) => s,
        Err(e) => return (false, format!("the second child's stand-in: {e}")),
    };
    // The real flag decides: the same child without `--hidden` is refused, at once (exit 2).
    let refused = match HiddenChild::spawn_with(base.dir(), false) {
        Ok(mut c) => {
            let end = c.end_within(Duration::from_secs(2));
            let (_, err) = c.finish();
            let text = err.unwrap_or_default();
            (matches!(end, Some((st, _)) if st.code() == Some(2)) && text.contains("--hidden-child needs"), text)
        }
        Err(e) => (false, e),
    };
    // (a child that was not refused has just been killed: its names go with it)
    let _ = wait_for(Duration::from_secs(3), || {
        matches!(bus_has_owner(app_name), Ok(false)) && matches!(bus_has_owner(watcher_name), Ok(false))
    });
    if let Err(e) = hidden_child_preflight(app_name, watcher_name) {
        return (false, e);
    }
    let watcher = match Watcher::start(watcher_name, false) {
        Ok(w) => w,
        Err(e) => return (false, format!("the watcher could not be staged: {e}")),
    };
    let mut child = match HiddenChild::spawn(base.dir()) {
        Ok(c) => c,
        Err(e) => {
            watcher.stop();
            return (false, e);
        }
    };
    let registered = wait_for(Duration::from_secs(5), || watcher.answered() >= 1);
    std::thread::sleep(Duration::from_millis(300)); // the answer reaches the child, the flag goes up
    let (bell_ok, _) = second_start(app_name);
    let listed = wait_for(Duration::from_secs(10), || matches!(kwin_windows(ui::APP_TITLE), Ok(l) if l.len() == 1));
    watcher.stop();
    std::thread::sleep(Duration::from_millis(500)); // the bus reports the owner gone, the flag goes down
    let closed = kwin_script(base.dir(), "sk_trayslow_down", &own_window_script(child.pid(), "w.closeWindow();"));
    let ended = child.end_within(Duration::from_secs(2));
    let (_, stderr) = child.finish();
    let end_ok = matches!(ended, Some((st, _)) if st.code() == Some(0));
    let stderr_ok = stderr.as_deref().is_some_and(|t| t.trim().is_empty());
    let ok = refused.0 && registered && bell_ok && listed && closed.is_ok() && end_ok && stderr_ok;
    (
        ok,
        format!(
            "without the real `--hidden` the child is refused at once, exit 2: {} ({:?}); a fresh child registered with a watcher that answers at once: {registered}; a second start opened its \
             window (turned away {bell_ok}, KWin lists it {listed}); the watcher left for good and KWin closed the \
             window ({closed:?}): {}, stderr {:?} (want empty)",
            refused.0,
            refused.1.trim(),
            match ended {
                Some((st, ms)) => format!("the copy quit {ms} ms later, {st}"),
                None => "the copy was STILL RUNNING 2 s later (the icon was not taken down) and was killed".to_string(),
            },
            stderr.as_deref().unwrap_or("<still open after 2 s>").trim(),
        ),
    )
}

/// A click on the tray menu's item `id`, as plasmashell sends it: `Event(id, "clicked", 0, 0)` on
/// `/Menu` of the item's bus name `dest`, sent without waiting for the answer (a Quit ends the
/// process that would give it).
fn menu_click(dest: &str, id: i32) -> Result<(), String> {
    async_io::block_on(async {
        let conn = kwin_bus().await?;
        let msg = zbus::Message::method_call("/Menu", "Event")
            .and_then(|b| b.with_flags(zbus::message::Flags::NoReplyExpected))
            .and_then(|b| b.destination(dest))
            .and_then(|b| b.interface("com.canonical.dbusmenu"))
            .and_then(|b| b.build(&(id, "clicked", zvariant::Value::I32(0), 0u32)))
            .map_err(|e| format!("building the click: {e}"))?;
        conn.send(&msg).await.map_err(|e| format!("sending the click: {e}"))
    })
}

/// What the quit child prints when its window session ended by itself, i.e. without the
/// watchdog: the Close ran (two painted frames), or the compositor closed the window.
const QUIT_CHILD_ENDED: &str = "quit child: the window session ended by itself";

/// `--self-test <folder> --quit-child`: the child process of `quitmin`
/// and `quitsweep`. It runs what the desktop ran when a user pressed Quit with the window
/// minimised: the app's real window (`crate::run_window`, the `ui::App` in main's shim) over
/// a fresh stand-in, an engine that detects first, and
/// the tray's Quit, which here arrives as one line on stdin (or stdin closing). The Quit goes
/// through `crate::tray_open_or_quit`, the function main's tray handler calls. Every program it runs is the stand-in it makes inside `folder` (never
/// `/usr/bin/ddcutil`; `quitmin` reads the stand-in's own call log), and the parent removes
/// `folder` afterwards. Returns only if the window session ended by itself.
pub fn quit_child(folder: &std::path::Path) {
    let mut stand = match StandIn::create_in(folder) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("quit child: no stand-in in {}: {e}", folder.display());
            std::process::exit(1);
        }
    };
    // The parent started this child with the two variables KDE's
    // launcher leaves in an app's environment; the programs the engine runs are wrapped so each
    // call writes down what it was given (`childenv.log`; `quitmin` reads it).
    match install_env_probes(&mut stand) {
        Ok(()) => println!(
            "{QUIT_CHILD_LAUNCH} {}",
            if std::env::var_os(LAUNCH_TOKEN_VAR).is_some() && std::env::var_os(LAUNCH_ID_VAR).is_some() {
                "yes"
            } else {
                "no"
            }
        ),
        Err(e) => {
            eprintln!("quit child: {e}");
            std::process::exit(1);
        }
    }
    // As in main: the engine detects first.
    let engine = Engine::start(stand.programs.clone());
    engine.send(Job::Detect);
    let queue = Arc::new(Mutex::new(std::collections::VecDeque::<tray::TrayCmd>::new()));
    let repaint = Arc::clone(&engine.repaint);
    let paths = AppPaths {
        profiles: stand.dir().join("profiles.json"),
        autostart: stand.dir().join("io.github.elienop.SoftKnob.desktop"),
    };
    let app = App::new(engine, Arc::clone(&queue), paths);
    let holder: Arc<Mutex<Option<App>>> = Arc::new(Mutex::new(Some(app)));
    // Main's park loop holds the receiving end; nothing parks here, it only has to exist.
    let (wake_tx, _wake_rx) = std::sync::mpsc::channel::<()>();
    let _tray = std::thread::spawn(move || {
        // For `quitclick`: one line per tray event. `open` is a left click that came
        // with an activation token, as KDE sends it; any other line, or stdin closing, is the
        // Quit (once). Both go through `tray_open_or_quit`, as main's tray handler does.
        use std::io::BufRead;
        let mut quit_sent = false;
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line.trim() == "open" {
                let token = crate::activate::Token::from_bus(QUIT_CHILD_TOKEN);
                crate::tray_open_or_quit(tray::TrayCmd::Open, token, &queue, &wake_tx, &repaint);
                let status = crate::activate::ACTIVATOR.status();
                let what = match (&status.last, status.pending) {
                    (Some(sent), _) if !sent.from_pending => "sent to the compositor",
                    (_, true) => "kept for the next window",
                    _ => "NOT handed on",
                };
                println!("{QUIT_CHILD_OPEN} {what}");
            } else if !quit_sent {
                quit_sent = true;
                crate::tray_open_or_quit(tray::TrayCmd::Quit, None, &queue, &wake_tx, &repaint);
            }
        }
        if !quit_sent {
            crate::tray_open_or_quit(tray::TrayCmd::Quit, None, &queue, &wake_tx, &repaint);
        }
    });
    crate::report_window_error(crate::run_window(&holder, true, Some((900.0, 600.0))));
    println!("{QUIT_CHILD_ENDED}");
}

/// The two variables a launcher is expected to put in an app's environment (not confirmed for
/// KDE's launcher), which winit and eframe never read or clear (winit-0.30.13
/// src/platform/startup_notify.rs:10-11,59-69,88-91; eframe re-exports nothing that clears them,
/// eframe-0.31.1 src/epi.rs:26). They must not reach `ddcutil` or `kscreen-doctor`.
const LAUNCH_TOKEN_VAR: &str = "XDG_ACTIVATION_TOKEN";
const LAUNCH_ID_VAR: &str = "DESKTOP_STARTUP_ID";

/// What the quit child prints first: whether it was started with those two variables set, so
/// that a child that never had them cannot make `quitmin` green by default.
const QUIT_CHILD_LAUNCH: &str = "quit child: launcher variables in my own environment:";

/// Wraps both stand-in programs of `stand` (inside its folder) so each call first appends what
/// it was given for the two launcher variables to `childenv.log`, then runs the stand-in itself
/// (which finds its state by its own folder, `$0`). The engine gets the wrappers' paths.
fn install_env_probes(stand: &mut StandIn) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = stand.dir().to_path_buf();
    for (wrapper, real) in [("ddcutil-probe", "ddcutil"), ("kscreen-doctor-probe", "kscreen-doctor")] {
        let text = format!(
            "#!/bin/sh\nD=$(dirname \"$0\")\nprintf '{real} {LAUNCH_TOKEN_VAR}=%s {LAUNCH_ID_VAR}=%s\\n' \
             \"${{{LAUNCH_TOKEN_VAR}-unset}}\" \"${{{LAUNCH_ID_VAR}-unset}}\" >> \"$D/childenv.log\"\n\
             exec \"$D/{real}\" \"$@\"\n"
        );
        let path = dir.join(wrapper);
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        if real == "ddcutil" {
            stand.programs.ddcutil = path;
        } else {
            stand.programs.kscreen = path;
        }
    }
    Ok(())
}

/// The `childenv.log` of every stand-in the quit children made inside `base` (as
/// `child_standin_logs`, for the probes of `install_env_probes`).
fn child_env_logs(base: &std::path::Path) -> String {
    let mut text = String::new();
    if let Ok(entries) = std::fs::read_dir(base) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("softknob-standin-") {
                text.push_str(&std::fs::read_to_string(entry.path().join("childenv.log")).unwrap_or_default());
            }
        }
    }
    text
}

/// What the quit child prints after an `open` line, followed by where the token went.
const QUIT_CHILD_OPEN: &str = "quit child: the click's token was";

/// The token the quit child's `open` line comes with. Any token passes in the check's KWin
/// (`raise` says why); this one only has to pass `Token::from_bus`.
const QUIT_CHILD_TOKEN: &str = "selftest-quitclick";

/// KWin's answer for the app's windows (`kwin_windows`).
type WindowList = Result<Vec<BTreeMap<String, String>>, String>;

/// One run of the quit child, as `quitmin` and `quitsweep` judge it.
struct QuitRun {
    pid: u32,
    /// KWin's app windows just before the child started (must be none).
    before: WindowList,
    /// KWin listed an app window after the child started - the child's, since `before` is empty.
    listed: bool,
    /// KWin's app windows right after the pid-keyed minimise.
    minimised: Option<WindowList>,
    /// Exactly one app window, and KWin holds it minimised.
    held_minimised: bool,
    /// ms from the minimise to the Quit, as it happened.
    quit_at_ms: Option<u128>,
    /// ms from the Quit to the child's end; `None` if it was killed.
    ended_ms: Option<u128>,
    /// ms from the Quit to the kill, if the child had to be killed.
    killed_ms: Option<u128>,
    status: Option<std::process::ExitStatus>,
    stdout: String,
    stderr: String,
    /// KWin's app windows after the end (reported, not judged).
    after: WindowList,
    /// What went wrong in the run itself (empty = nothing).
    note: String,
}

impl QuitRun {
    /// Ended on its own with exit code 0: not killed, not a signal.
    fn code_ok(&self) -> bool {
        self.killed_ms.is_none() && self.status.is_some_and(|s| s.code() == Some(0))
    }

    /// The window session ended by itself (the child printed `QUIT_CHILD_ENDED`), so the
    /// watchdog did not end this process.
    fn ended_by_itself(&self) -> bool {
        self.stdout.contains(QUIT_CHILD_ENDED)
    }

    /// "the child ended N ms later", or how it did not.
    fn ending(&self) -> String {
        match (self.ended_ms, self.killed_ms) {
            (Some(ms), _) => format!("the child ended {ms} ms later"),
            (None, Some(ms)) => format!("the child had NOT ended {ms} ms later and was KILLED"),
            (None, None) => "the child's end was not seen".to_string(),
        }
    }

    /// The exit status as std prints it ("exit status: 0", "signal: 9 (SIGKILL)").
    fn status_text(&self) -> String {
        self.status.map(|s| s.to_string()).unwrap_or_else(|| "exit status unknown".into())
    }
}

/// A child's pipe, read to its end on a thread of its own, so a chatty child can never block on
/// it; `reader_text` collects the text. One helper for the quit and the relaunch children.
fn drain_pipe<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> Option<std::thread::JoinHandle<String>> {
    pipe.map(|mut p| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = p.read_to_string(&mut text);
            text
        })
    })
}

/// A pipe reader's text, waiting for its thread until `by`.
/// `None` if it was still reading then: something that inherited the pipe still holds it.
fn reader_text(reader: Option<std::thread::JoinHandle<String>>, by: Instant) -> Option<String> {
    let Some(handle) = reader else {
        return Some(String::new());
    };
    while !handle.is_finished() && Instant::now() < by {
        std::thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        Some(handle.join().unwrap_or_default())
    } else {
        None
    }
}

/// Starts the quit child (`--self-test <base> --quit-child`) and plays the compositor and the
/// tray around it (one runner for `quitmin` and `quitsweep`). (0) KWin must list
/// no app window before the child starts; one of an earlier step gets 3 s
/// to go, and one still listed then is a red reason, so the window KWin lists next can only
/// be the child's. (1) KWin lists the child's window, it paints 300 ms, KWin minimises it by
/// the child's process id (`own_window_script` with `tag`) and must then hold exactly one app
/// window, minimised. (2) `quit_after` after the minimise, the child's tray gets its Quit (one
/// line on stdin). (3) The child's end is polled every 2 ms; a child still alive `kill_after`
/// after the Quit is killed and reaped within 2 s. (4) Its stdout and stderr, read within 2 s.
/// (5) KWin's list afterwards, given 1.5 s to empty. Every wait has a deadline.
/// `tray` is what the child's tray gets at (2), all at once: `b"quit\n"` for
/// `quitmin` and `quitsweep`; `quitclick` adds an `open` line (a click with a token) before
/// or after it.
fn run_quit_child(
    base: &StandIn,
    tag: &str,
    quit_after: Duration,
    kill_after: Duration,
    tray: &[u8],
) -> QuitRun {
    use std::io::Write;
    let mut before = kwin_windows(ui::APP_TITLE);
    let clear_by = Instant::now() + Duration::from_secs(3);
    while !matches!(&before, Ok(l) if l.is_empty()) && Instant::now() < clear_by {
        std::thread::sleep(Duration::from_millis(50));
        before = kwin_windows(ui::APP_TITLE);
    }
    let mut note = String::new();
    if !matches!(&before, Ok(l) if l.is_empty()) {
        note.push_str("KWin still listed an app window 3 s after the child was due to start; ");
    }
    let mut run = QuitRun {
        pid: 0,
        before,
        listed: false,
        minimised: None,
        held_minimised: false,
        quit_at_ms: None,
        ended_ms: None,
        killed_ms: None,
        status: None,
        stdout: String::new(),
        stderr: String::new(),
        after: Ok(Vec::new()),
        note,
    };
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            run.note.push_str(&format!("current_exe: {e}; "));
            return run;
        }
    };
    let mut child = match std::process::Command::new(&exe)
        .arg("--self-test")
        .arg(base.dir())
        .arg("--quit-child")
        // As KDE's launcher leaves them (`LAUNCH_TOKEN_VAR`): `quitmin` checks the programs the
        // app starts did not get them.
        .env(LAUNCH_TOKEN_VAR, "selftest-launcher-token")
        .env(LAUNCH_ID_VAR, "selftest-launcher-startup-id")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            run.note.push_str(&format!("the child did not start: {e}; "));
            return run;
        }
    };
    run.pid = child.id();
    // Both pipes are drained on their own threads, so a chatty child can never block on them.
    let out_reader = drain_pipe(child.stdout.take());
    let err_reader = drain_pipe(child.stderr.take());

    // (1) The compositor.
    let minimised_at = quit_child_minimise(&mut run, &mut child, base.dir(), tag);
    if let Some(at) = minimised_at {
        let due = at + quit_after;
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
    }

    // (2) The tray: the Quit, as one line on the child's stdin - sent in every case (closing
    // stdin delivers it too), so the child always gets its Quit.
    let sent = Instant::now();
    run.quit_at_ms = minimised_at.map(|at| sent.saturating_duration_since(at).as_millis());
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(tray);
        let _ = stdin.flush();
    }

    // (3) The end.
    quit_child_end(&mut run, &mut child, sent, kill_after);

    // (4) Its output.
    let read_by = Instant::now() + Duration::from_secs(2);
    match reader_text(out_reader, read_by) {
        Some(text) => run.stdout = text,
        None => run.note.push_str("the child's stdout was still open 2 s after its end; "),
    }
    match reader_text(err_reader, read_by) {
        Some(text) => run.stderr = text,
        None => run.note.push_str("the child's stderr was still open 2 s after its end; "),
    }

    // (5) KWin drops a disconnected client's window; give it a moment before reporting.
    run.after = kwin_windows(ui::APP_TITLE);
    let gone_by = Instant::now() + Duration::from_millis(1500);
    while !matches!(&run.after, Ok(l) if l.is_empty()) && Instant::now() < gone_by {
        std::thread::sleep(Duration::from_millis(20));
        run.after = kwin_windows(ui::APP_TITLE);
    }
    run
}

/// `run_quit_child`'s (1): waits up to 20 s for KWin to list the child's window (or the child
/// to end), lets it paint 300 ms, then has KWin minimise it by the child's process id (`tag`
/// names the script in `dir`) and reads KWin's list back into `run`. Answers when the minimise
/// was done.
fn quit_child_minimise(
    run: &mut QuitRun,
    child: &mut std::process::Child,
    dir: &std::path::Path,
    tag: &str,
) -> Option<Instant> {
    let listed_by = Instant::now() + Duration::from_secs(20);
    while Instant::now() < listed_by {
        if kwin_windows(ui::APP_TITLE).map(|l| !l.is_empty()).unwrap_or(false) {
            run.listed = true;
            break;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break; // ended before its window was listed: reported below
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut minimised_at = None;
    if run.listed {
        std::thread::sleep(Duration::from_millis(300)); // a few painted frames
        match kwin_script(dir, tag, &own_window_script(run.pid, "w.minimized = true;")) {
            Ok(()) => {
                minimised_at = Some(Instant::now());
                let list = kwin_windows(ui::APP_TITLE);
                run.held_minimised = matches!(&list, Ok(l) if l.len() == 1
                    && l[0].get("minimized").map(String::as_str) == Some("true"));
                run.minimised = Some(list);
            }
            Err(e) => run.note.push_str(&format!("minimise failed: {e}; ")),
        }
    } else {
        run.note.push_str("KWin never listed the child's window; ");
    }
    minimised_at
}

/// `run_quit_child`'s (3): polls the child's end every 2 ms until `kill_after` after `sent`
/// (the Quit); a child still alive then is killed and given 2 s to be reaped. Its end goes
/// in `run`.
fn quit_child_end(
    run: &mut QuitRun,
    child: &mut std::process::Child,
    sent: Instant,
    kill_after: Duration,
) {
    while sent.elapsed() < kill_after {
        match child.try_wait() {
            Ok(Some(st)) => {
                run.ended_ms = Some(sent.elapsed().as_millis());
                run.status = Some(st);
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(e) => {
                run.note.push_str(&format!("try_wait: {e}; "));
                break;
            }
        }
    }
    if run.status.is_none() {
        run.killed_ms = Some(sent.elapsed().as_millis());
        let _ = child.kill();
        let reap_by = Instant::now() + Duration::from_secs(2);
        while run.status.is_none() && Instant::now() < reap_by {
            match child.try_wait() {
                Ok(Some(st)) => run.status = Some(st),
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
        if run.status.is_none() {
            run.note.push_str("the killed child was not reaped within 2 s; ");
        }
    }
}

/// A tray Quit while the window is MINIMISED
/// ends the process within 700 ms, with exit code 0, no crash and nothing on stderr. That is
/// the watchdog's case (a minimised window's frame stalls, `quit`), and the watchdog ends its
/// process, so it runs in a child: this program again as `--self-test <folder> --quit-child`
/// (`quit_child`), on a stand-in inside this step's own stand-in folder, which this step
/// removes. `run_quit_child` plays the compositor and the tray; the Quit goes 500 ms after
/// the minimise, long after the window's frame has stalled, through `tray_open_or_quit`.
/// Red if the end comes later than 700 ms, by a signal, with a non-zero code, or with
/// anything on stderr; if KWin listed an app window before the child started; if the
/// child's own stand-in log holds no call on the stand-in's bus 99 (a child on any other
/// ddcutil writes no such log); and if the minimise did not take or
/// the window session ended by itself, because then the watchdog was never reached and a
/// green would prove nothing. The child is started with the two
/// variables KDE's launcher leaves (`XDG_ACTIVATION_TOKEN`, `DESKTOP_STARTUP_ID`), and the
/// programs its engine runs are wrapped to record what they were given; red unless the child had
/// both and every `ddcutil` and `kscreen-doctor` call it made got neither (`ddcutil.rs` `run`).
/// Answers the step and the child's stand-in log (for `never-sent`).
fn quit_min_step() -> (Step, String) {
    const BAR_MS: u128 = 700;
    let base = match StandIn::create() {
        Ok(s) => s,
        Err(e) => return (step("quitmin", false, e), String::new()),
    };
    // The Quit 500 ms after the minimise: two idle repaints (250 ms each) later, so the
    // window's frame has stalled and no frame sees the Quit (the case seen on the desktop on 2026-12-19).
    let run = run_quit_child(
        &base,
        "sk_quitmin_min",
        Duration::from_millis(500),
        Duration::from_secs(10),
        b"quit\n",
    );
    let child_log = child_standin_logs(base.dir());
    let standin_calls = calls_containing(&child_log, "--bus 99");
    // Every program the child's engine ran was started WITHOUT the
    // launcher's two variables, though the child itself had them (it says so on stdout).
    let env_log = child_env_logs(base.dir());
    let env_clean = !env_log.is_empty()
        && env_log
            .lines()
            .all(|l| l.ends_with(&format!("{LAUNCH_TOKEN_VAR}=unset {LAUNCH_ID_VAR}=unset")));
    let env_kscreen = env_log.lines().filter(|l| l.starts_with("kscreen-doctor ")).count();
    let env_ddcutil = env_log.lines().filter(|l| l.starts_with("ddcutil ")).count();
    let child_had_vars = run.stdout.contains(&format!("{QUIT_CHILD_LAUNCH} yes"));
    let env_ok = child_had_vars && env_clean && env_ddcutil > 0 && env_kscreen > 0;
    let code_ok = run.code_ok();
    let time_ok = run.ended_ms.is_some_and(|ms| ms <= BAR_MS);
    let stderr_ok = run.stderr.trim().is_empty();
    let reached_watchdog = !run.ended_by_itself();
    let passed = run.listed
        && run.held_minimised
        && run.note.is_empty()
        && code_ok
        && time_ok
        && stderr_ok
        && reached_watchdog
        && standin_calls > 0
        && env_ok;
    let step = step(
        "quitmin",
        passed,
        format!(
            "the app as a child process (`--self-test <folder> --quit-child`, pid {}): its real \
             window over its own stand-in, and the tray's Quit through `tray_open_or_quit`, the \
             function main's tray handler calls. Before: KWin listed {:?} (must be empty). Window \
             listed by KWin: {}; after the pid-keyed minimise KWin listed {:?} (exactly one \
             window, minimised: {}). Quit sent {:?} ms after the minimise; {} (must be <= \
             {BAR_MS} ms; the watchdog waits {} ms), {}; stderr {}; the window session {}. The \
             child's stand-in log holds {standin_calls} call(s) on the stand-in's bus 99 (must \
             be at least 1). The child had {LAUNCH_TOKEN_VAR} and {LAUNCH_ID_VAR} in its own \
             environment: {child_had_vars}; the programs its engine started ({env_ddcutil} \
             ddcutil, {env_kscreen} kscreen-doctor, each at least 1) were given neither: \
             {env_clean} (`ddcutil.rs` `run` removes both; the launcher's token must not ride \
             along into children). After: KWin listed {:?}.{}",
            run.pid,
            run.before,
            run.listed,
            run.minimised,
            run.held_minimised,
            run.quit_at_ms,
            run.ending(),
            crate::QUIT_WATCHDOG_MS,
            run.status_text(),
            if stderr_ok { "empty".to_string() } else { format!("NOT empty: {:?}", run.stderr.trim()) },
            if !reached_watchdog {
                "ENDED BY ITSELF - the watchdog was not reached, so this run proves nothing about it"
            } else if code_ok {
                "did not end by itself (the watchdog ended the process)"
            } else {
                "did not end by itself"
            },
            run.after,
            if run.note.is_empty() { String::new() } else { format!(" Note: {}", run.note) },
        ),
    );
    (step, child_log)
}

/// A tray Quit ends the process within
/// 700 ms WHENEVER it arrives after a minimise, and is never ignored. `quitmin` sends its Quit
/// 500 ms after the minimise, when the window's frame has long stalled, so no frame sees it.
/// Sooner after the minimise a frame can still see the Quit and send the Close, while the
/// frame that would apply the Close never comes; an earlier version let that first frame also
/// stand the watchdog down, and the process stayed (measured: 6 hangs in 6 at 100-200 ms).
/// This step runs the same child as `quitmin` once per delay below, the Quit
/// sent that many ms after the minimise. Red if any child ends later than 700 ms after its
/// Quit, is killed (still alive 2 s after it), ends by a signal or a non-zero code, writes to
/// stderr, or if KWin did not hold its window minimised (that run would prove nothing). A
/// child may end by itself (its Close ran) or by the watchdog; the step says which.
fn quit_sweep_step() -> (Step, String) {
    const BAR_MS: u128 = 700;
    const DELAYS_MS: [u64; 6] = [80, 110, 140, 170, 200, 230];
    let base = match StandIn::create() {
        Ok(s) => s,
        Err(e) => return (step("quitsweep", false, e), String::new()),
    };
    let mut passed = true;
    let mut lines = Vec::new();
    for delay in DELAYS_MS {
        let run = run_quit_child(
            &base,
            "sk_quitsweep_min",
            Duration::from_millis(delay),
            Duration::from_secs(2),
            b"quit\n",
        );
        let stderr_ok = run.stderr.trim().is_empty();
        let ok = run.listed
            && run.held_minimised
            && run.note.is_empty()
            && run.code_ok()
            && run.ended_ms.is_some_and(|ms| ms <= BAR_MS)
            && stderr_ok;
        passed &= ok;
        lines.push(format!(
            "{}{delay} ms (Quit sent {:?} ms after the minimise; held minimised: {}): {}{}, {}{}{}",
            if ok { "" } else { "RED " },
            run.quit_at_ms,
            run.held_minimised,
            run.ending(),
            if run.ended_ms.is_none() {
                ""
            } else if run.ended_by_itself() {
                " by itself"
            } else {
                " by the watchdog"
            },
            run.status_text(),
            if stderr_ok { String::new() } else { format!(", stderr {:?}", run.stderr.trim()) },
            if run.note.is_empty() { String::new() } else { format!(" (note: {})", run.note) },
        ));
    }
    let child_log = child_standin_logs(base.dir());
    let step = step(
        "quitsweep",
        passed,
        format!(
            "the quit child (as in `quitmin`), minimised by KWin and sent the tray's Quit {DELAYS_MS:?} \
             ms after the minimise, one child per delay; each must end within {BAR_MS} ms of its \
             Quit with exit code 0 and nothing on stderr (a child still alive 2 s after its Quit \
             is killed). Red if any does not - the case an earlier version got wrong: a frame saw the Quit \
             and stood the watchdog down, and the Close then stalled. {}",
            lines.join(" | ")
        ),
    );
    (step, child_log)
}

/// A tray click next to a tray Quit never leaves a process. The click is
/// the new path - its activation token goes to the compositor from the tray's thread while the
/// window is minimised and its frame stalled - so a click that waited on the main thread, or a
/// libwayland call that blocked against the stalled swap, would hold up the Quit behind it. The
/// quit child (as in `quitmin`), minimised by KWin; 500 ms later its tray gets two events at
/// once: a click with a token and then the Quit, and in a second child the Quit and then the
/// click. Each child must end within 700 ms of them with exit code 0 and nothing on stderr,
/// its window must have been held minimised, and the click's token must have been sent to the
/// compositor (the child says so on stdout). Either end - by itself (the click restored the
/// window, whose frames then ran the Close) or by the watchdog - is fine; the step says which.
fn quit_click_step() -> (Step, String) {
    const BAR_MS: u128 = 700;
    let base = match StandIn::create() {
        Ok(s) => s,
        Err(e) => return (step("quitclick", false, e), String::new()),
    };
    let mut passed = true;
    let mut lines = Vec::new();
    for (name, tray_lines) in [("click, then Quit", &b"open\nquit\n"[..]), ("Quit, then click", &b"quit\nopen\n"[..])] {
        let run = run_quit_child(
            &base,
            "sk_quitclick_min",
            Duration::from_millis(500),
            Duration::from_secs(2),
            tray_lines,
        );
        let stderr_ok = run.stderr.trim().is_empty();
        let token_sent = run.stdout.contains(&format!("{QUIT_CHILD_OPEN} sent to the compositor"));
        let ok = run.listed
            && run.held_minimised
            && run.note.is_empty()
            && run.code_ok()
            && run.ended_ms.is_some_and(|ms| ms <= BAR_MS)
            && stderr_ok
            && token_sent;
        passed &= ok;
        lines.push(format!(
            "{}{name} (sent {:?} ms after the minimise; held minimised: {}): {}{}, {}; the click's \
             token was sent to the compositor: {token_sent}{}{}",
            if ok { "" } else { "RED " },
            run.quit_at_ms,
            run.held_minimised,
            run.ending(),
            if run.ended_ms.is_none() {
                ""
            } else if run.ended_by_itself() {
                " by itself"
            } else {
                " by the watchdog"
            },
            run.status_text(),
            if stderr_ok { String::new() } else { format!(", stderr {:?}", run.stderr.trim()) },
            if run.note.is_empty() { String::new() } else { format!(" (note: {})", run.note) },
        ));
    }
    let child_log = child_standin_logs(base.dir());
    let step = step(
        "quitclick",
        passed,
        format!(
            "the quit child (as in `quitmin`), minimised by KWin; 500 ms later its tray gets a \
             left click with an activation token (`tray_open_or_quit(Open, token)`, the tray \
             thread's path) and the Quit, in both orders, one child each. Each must end within \
             {BAR_MS} ms with exit code 0 and nothing on stderr, and the click's token must have \
             gone to the compositor (a child still alive 2 s later is killed). {}",
            lines.join(" | ")
        ),
    );
    (step, child_log)
}

/// The `calls.log` of every stand-in the quit children made inside `base` (read only; the
/// folders go when `base` is dropped). A child that ended by itself has removed its own.
fn child_standin_logs(base: &std::path::Path) -> String {
    let mut text = String::new();
    if let Ok(entries) = std::fs::read_dir(base) {
        for entry in entries.flatten() {
            let path = entry.path().join("calls.log");
            if entry.file_name().to_string_lossy().starts_with("softknob-standin-") {
                text.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    text
}

/// The padlock painted inside `rect`: its shackle (a circle) AND its body (a small
/// filled rect), both. Walking `FullOutput.shapes` proves the mark is DRAWN, not just
/// allocated: a paint at x = -infinity and a deleted `draw_lock` both fail
/// this, and so does half a padlock: either part alone is rejected.
fn painted_shape_in(out: &egui::FullOutput, rect: (f32, f32, f32, f32)) -> bool {
    let (x0, y0, x1, y1) = rect;
    let shackle = out.shapes.iter().any(|cs| match &cs.shape {
        egui::epaint::Shape::Circle(c) => {
            let p = c.center;
            p.x >= x0 - 6.0 && p.x <= x1 + 6.0 && p.y >= y0 - 6.0 && p.y <= y1 + 6.0
        }
        _ => false,
    });
    let body = out.shapes.iter().any(|cs| match &cs.shape {
        egui::epaint::Shape::Rect(r) => {
            let rc = r.rect;
            rc.min.x >= x0 - 6.0
                && rc.max.x <= x1 + 6.0
                && rc.min.y >= y0 - 6.0
                && rc.max.y <= y1 + 6.0
                && rc.width() < 24.0
                && rc.height() < 24.0
        }
        _ => false,
    });
    shackle && body
}

/// The colour a painted text really comes out in: the first glyph vertex's colour, or - when
/// that is egui's PLACEHOLDER (the text takes the colour the painter was given) - the shape's
/// override or fallback colour. A faded (disabled) ui tints exactly these (epaint 0.31.1
/// shape_transform.rs:75-98), so this is what the eye sees; the layout job's own section colour
/// is not tinted and would read "full strength" for a dimmed word.
fn effective_text_colour(t: &egui::epaint::TextShape) -> Option<egui::Color32> {
    let vertex = t.galley.rows.first()?.visuals.mesh.vertices.first()?.color;
    Some(match (t.override_text_color, vertex == egui::Color32::PLACEHOLDER) {
        (Some(c), _) => c,
        (None, true) => t.fallback_color,
        (None, false) => vertex,
    })
}

/// Does any text painted this frame contain `needle`? (A tooltip's words are Text shapes.)
fn any_text_contains(out: &egui::FullOutput, needle: &str) -> bool {
    out.shapes.iter().any(|cs| match &cs.shape {
        egui::epaint::Shape::Text(t) => t.galley.text().contains(needle),
        _ => false,
    })
}

/// The painted padlock's ink height: from the shackle ring's outer top to the body's
/// bottom (as tall as the digits). `None` when either part is missing.
fn padlock_ink_height(out: &egui::FullOutput, rect: (f32, f32, f32, f32)) -> Option<f32> {
    let (x0, y0, x1, y1) = rect;
    let top = out.shapes.iter().find_map(|cs| match &cs.shape {
        egui::epaint::Shape::Circle(c)
            if c.center.x >= x0 - 6.0 && c.center.x <= x1 + 6.0 && c.center.y >= y0 - 6.0 && c.center.y <= y1 + 6.0 =>
        {
            Some(c.center.y - c.radius - c.stroke.width / 2.0)
        }
        _ => None,
    })?;
    let bottom = out.shapes.iter().find_map(|cs| match &cs.shape {
        egui::epaint::Shape::Rect(r)
            if r.rect.min.x >= x0 - 6.0
                && r.rect.max.x <= x1 + 6.0
                && r.rect.min.y >= y0 - 6.0
                && r.rect.max.y <= y1 + 6.0
                && r.rect.width() < 24.0
                && r.rect.height() < 24.0 =>
        {
            Some(r.rect.max.y)
        }
        _ => None,
    })?;
    Some(bottom - top)
}

/// One windowless egui frame for the `gestures` step: drain engine answers, advance the
/// simulated clock, feed `events`, and paint the page exactly as `App::update` does
/// (bottom space + central panel -> page_body). Returns the painted shapes and the hud
/// lines the frame drew.
fn run_page_frame(
    app: &mut App,
    ctx: &egui::Context,
    screen: egui::Rect,
    sim_t: &mut f64,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, Vec<String>) {
    app.drain_events();
    *sim_t += 1.0 / 60.0;
    let raw = egui::RawInput {
        screen_rect: Some(screen),
        time: Some(*sim_t),
        predicted_dt: 1.0 / 60.0,
        focused: true,
        events,
        ..Default::default()
    };
    let mut hud: Vec<String> = Vec::new();
    let out = ctx.run(raw, |c| {
        egui::TopBottomPanel::bottom("bottom_space")
            .exact_height(40.0)
            .frame(egui::Frame::new().fill(ui::palette::BASE))
            .show(c, |_ui| {});
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(ui::palette::BASE)
                    .inner_margin(egui::Margin { left: 24, right: 24, top: 24, bottom: 8 }),
            )
            .show(c, |ui| {
                app.page_body(ui, &mut hud);
            });
    });
    (out, hud)
}
