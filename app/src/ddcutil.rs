//! Everything that talks to the outside world: `ddcutil` for the monitor,
//! `kscreen-doctor` for KDE's display power.
//!
//! Design note (deliberate, not an accident): the app shells out to ddcutil 3.0.2
//! instead of speaking DDC/CI over I2C itself. ddcutil already does discovery by EDID,
//! capability parsing, MCCS semantics, DDC/CI framing, its own retries, dynamic sleep
//! timings and cross-instance bus locking (all confirmed against the ddcutil 3.0.2
//! binary's own `--help` output). Re-implementing that in Rust (for example with the
//! `ddcutil` C library through `-sys` bindings) would add a C dependency, a
//! bigger binary and none of the hard parts. The cost is one process launch per call (a
//! few hundred milliseconds), which is why every call runs on the engine thread, never on
//! the UI thread, and why reads are batched into a single `getvcp`.
//!
//! This module adds **no** retry loop of its own: ddcutil retries what it retries, and the
//! app's one read-back after a write (`engine::write_and_read_back`, and
//! `engine::write_picture_mode` for 0x15) is the only check the user sees.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The monitor this build is for. Matched by EDID, never by bus number: the bus
/// changes between boots.
pub const TARGET_MFG: &str = "GSM";
pub const TARGET_PRODUCT: u32 = 0x9E8C;

/// The programs this app may run, by absolute path. Nothing in a release build can point
/// them somewhere else: there is no PATH lookup and no environment override. The
/// self-test builds its own `Programs` with a private stand-in in it (`standin.rs`).
#[derive(Debug, Clone)]
pub struct Programs {
    pub ddcutil: PathBuf,
    pub kscreen: PathBuf,
}

impl Programs {
    /// Where the distribution packages install the two programs; this app was written
    /// against ddcutil 3.0.2-1 and libkscreen 6.8.4-1.1.
    pub fn system() -> Programs {
        Programs {
            ddcutil: PathBuf::from("/usr/bin/ddcutil"),
            kscreen: PathBuf::from("/usr/bin/kscreen-doctor"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Monitor {
    pub bus: String,
    pub connector: String,
    pub mfg: String,
    pub model: String,
    pub product: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Reading {
    pub current: Option<u16>,
    pub max: Option<u16>,
    /// What the monitor answered, for the diagnostics table.
    pub raw: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CapEntry {
    pub name: String,
    /// Value name pairs the monitor itself publishes, e.g. 0x05 -> "6500 K".
    pub values: Vec<(u16, String)>,
}

#[derive(Debug)]
pub enum Error {
    /// A program could not be started.
    Exec(String),
    /// A program answered with a non-zero status.
    Exit { code: i32, text: String },
    /// The monitor was not found (unplugged, powered off, different PC).
    NotFound(String),
    /// Output could not be understood.
    Parse(String),
}

impl Error {
    pub fn short(&self) -> String {
        match self {
            Error::Exec(t) => format!("cannot run {t}"),
            Error::Exit { code, text } => {
                let first = text
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim();
                format!("exit {code}: {first}")
            }
            Error::NotFound(t) => t.clone(),
            Error::Parse(t) => format!("unexpected output: {t}"),
        }
    }
}

/// Runs a program and returns stdout, stderr and the exit code, whatever the status.
///
/// * `Command::output()` is used rather than reading the pipes one after the other, so a
///   program that writes a lot to stderr cannot deadlock the worker waiting for stdout.
/// * `LC_ALL=C` keeps the output in English whatever the user's locale is; the parsers
///   below match English keywords.
/// * The two variables a desktop launcher leaves for this app's own window
///   (`XDG_ACTIVATION_TOKEN`, `DESKTOP_STARTUP_ID`) are not passed on to the programs run
///   here; the self-test checks that every `ddcutil` and `kscreen-doctor` call got neither.
fn run(program: &Path, args: &[&str]) -> Result<(String, String, i32), Error> {
    let out = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env_remove("XDG_ACTIVATION_TOKEN")
        .env_remove("DESKTOP_STARTUP_ID")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", program.display()))
        .map_err(Error::Exec)?;
    Ok((
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    ))
}

fn ok(program: &Path, args: &[&str]) -> Result<String, Error> {
    let (out, err, code) = run(program, args)?;
    if code != 0 {
        let text = if err.trim().is_empty() { out } else { err };
        return Err(Error::Exit {
            code,
            text: format!("{}: {}", program_display_hint(program), text),
        });
    }
    Ok(out)
}

/// Error messages name the program, so the user (and the logs) can tell ddcutil from
/// kscreen-doctor.
fn program_display_hint(program: &Path) -> String {
    program
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.display().to_string())
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // ESC [ ... m  (only the colour sequences kscreen-doctor uses appear here)
        if chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if n == 'm' {
                    break;
                }
            }
        }
    }
    out
}

fn key_value(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split_once(':')?;
    Some((k.trim(), v.trim()))
}

/// ddcutil's terse output prints a byte field as `x0f` and a continuous value as plain
/// decimal ("VCP 12 C 70 100"), so both spellings are accepted.
fn parse_number(token: &str) -> Option<u16> {
    let t = token.trim();
    if let Some(hex) = t.strip_prefix("x").or_else(|| t.strip_prefix("0x")) {
        u16::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<u16>().ok()
    }
}

/// `ddcutil detect` - find our monitor by EDID manufacturer + product code.
///
/// A section starts on a `Display N` header. Its fields are the *indented* lines under it.
/// ddcutil also prints `Invalid display` and `Phantom display` headers with indented
/// fields of their own; those close the previous section and are skipped, so they can
/// never overwrite the LG's bus, manufacturer or product code (seen in real `ddcutil
/// detect` output; the output shape is ddcutil's own).
pub fn detect(programs: &Programs) -> Result<Monitor, Error> {
    let text = ok(&programs.ddcutil, &["detect"])?;
    let blocks = detect_sections(&text);
    // Strict rule: EDID manufacturer GSM *and* product code 0x9E8C. Model text is never
    // enough on its own.
    let found = blocks
        .iter()
        .find(|m| m.mfg == TARGET_MFG && m.product == TARGET_PRODUCT && !m.bus.is_empty());
    match found {
        Some(m) => Ok(m.clone()),
        None => Err(Error::NotFound(format!(
            "no monitor with EDID {TARGET_MFG} / 0x{:04x} ({} section(s) seen: {})",
            TARGET_PRODUCT,
            blocks.len(),
            blocks
                .iter()
                .map(|b| format!("{} 0x{:04x}", b.mfg, b.product))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// `detect`'s output cut into its `Display N` sections, one `Monitor` each (pure: no
/// program runs here).
fn detect_sections(text: &str) -> Vec<Monitor> {
    let mut blocks = Vec::<Monitor>::new();
    let mut cur: Option<Monitor> = None;
    let blank = || Monitor {
        bus: String::new(),
        connector: String::new(),
        mfg: String::new(),
        model: String::new(),
        product: 0,
    };
    for line in text.lines() {
        let indented = line.starts_with(' ') || line.starts_with('\t');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Display ") {
            if let Some(m) = cur.take() {
                blocks.push(m);
            }
            cur = Some(blank());
            continue;
        }
        if !indented {
            // Any other header line ("Invalid display", "Phantom display", a warning):
            // close the current section and ignore this one's fields.
            if let Some(m) = cur.take() {
                blocks.push(m);
            }
            continue;
        }
        let Some(m) = cur.as_mut() else { continue };
        let Some((k, v)) = key_value(trimmed) else { continue };
        read_detect_field(m, k, v);
    }
    if let Some(m) = cur.take() {
        blocks.push(m);
    }
    blocks
}

/// One indented `key: value` line of a `Display N` section, into that section's `Monitor`.
fn read_detect_field(m: &mut Monitor, k: &str, v: &str) {
    if k.ends_with("I2C bus") {
        m.bus = v.trim_start_matches("/dev/i2c-").to_string();
    } else if k.starts_with("DRM") {
        m.connector = v.to_string();
    } else if k == "Mfg id" {
        m.mfg = v.split_whitespace().next().unwrap_or("").to_string();
    } else if k == "Model" {
        m.model = v.to_string();
    } else if k == "Product code" {
        // "Product code:         40588  (0x9e8c)"
        m.product = v
            .split_whitespace()
            .find_map(|token| {
                let hex = token.trim_matches(|c| c == '(' || c == ')');
                hex.strip_prefix("0x").and_then(|h| u32::from_str_radix(h, 16).ok())
            })
            .unwrap_or(0);
    }
}

/// `ddcutil capabilities` - which codes exist on this panel and what it calls them.
pub fn capabilities(programs: &Programs, bus: &str) -> Result<BTreeMap<u8, CapEntry>, Error> {
    let text = ok(
        &programs.ddcutil,
        &["--bus", bus, "capabilities"],
    )?;
    let mut map = BTreeMap::new();
    let mut current: Option<u8> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Feature:") {
            read_feature_line(rest, &mut map, &mut current);
            continue;
        }
        let Some(code) = current else { continue };
        if let Some(vals) = trimmed.strip_prefix("Values:") {
            read_values_line(vals, &mut map, code);
        } else if let Some((k, v)) = key_value(trimmed) {
            read_value_name_line(k, v, &mut map, code);
        }
    }
    Ok(map)
}

/// A `Feature:` line of `capabilities`: a new entry for its code, which the lines under it
/// then fill.
fn read_feature_line(rest: &str, map: &mut BTreeMap<u8, CapEntry>, current: &mut Option<u8>) {
    // "14 (Select color preset)"  /  "C0 (Display usage time)"
    let rest = rest.trim_start();
    let mut it = rest.split_whitespace();
    let code = it.next().and_then(|t| u8::from_str_radix(t, 16).ok());
    // The name is everything after the first token: "Display usage time", never
    // "0 (Display usage time)".
    let after = rest.split_once(' ').map(|(_, name)| name.trim()).unwrap_or("");
    let name = after
        .strip_prefix('(')
        .and_then(|n| n.strip_suffix(')'))
        .unwrap_or(after)
        .to_string();
    match code {
        Some(c) => {
            map.insert(c, CapEntry { name, values: Vec::new() });
            *current = Some(c);
        }
        None => *current = None,
    }
}

/// A `Values:` line of `capabilities`: the bare value numbers of the current code.
fn read_values_line(vals: &str, map: &mut BTreeMap<u8, CapEntry>, code: u8) {
    // One-line form: "Values: 01 02 03 04 (interpretation unavailable)".
    let vals = vals.trim();
    let list = vals.split('(').next().unwrap_or("");
    for tok in list.split_whitespace() {
        if let Ok(v) = u16::from_str_radix(tok, 16) {
            if let Some(e) = map.get_mut(&code) {
                e.values.push((v, String::new()));
            }
        }
    }
}

/// A `05: 6500 K` line of `capabilities`: one value of the current code and the monitor's
/// name for it.
fn read_value_name_line(k: &str, v: &str, map: &mut BTreeMap<u8, CapEntry>, code: u8) {
    // Follow-on form: "05: 6500 K".
    if k.len() <= 2 {
        if let Ok(vv) = u16::from_str_radix(k, 16) {
            if let Some(e) = map.get_mut(&code) {
                e.values.push((vv, v.to_string()));
            }
        }
    }
}

/// One batched read. No app-level retry: ddcutil does its own bus retries
/// (`--maxtries`; on the write side `--max-setvcp-and-verify-tries`, `ddcutil --help`:
/// "Max set/verify cycles for setvcp. Default=1."; and its dynamic sleep handles bus
/// timing).
pub fn getvcp(
    programs: &Programs,
    bus: &str,
    codes: &[u8],
) -> Result<BTreeMap<u8, Reading>, Error> {
    let hex: Vec<String> = codes.iter().map(|c| format!("{c:02X}")).collect();
    let mut args = vec![
        "--bus".to_string(),
        bus.to_string(),
        "--terse".to_string(),
        "getvcp".to_string(),
    ];
    args.extend(hex);
    let argrefs: Vec<&str> = args.iter().map(String::as_str).collect();
    // A batch may end non-zero because a few codes refuse a read (this panel answers
    // FD and FF with an error). Anything it did print is still good.
    let (text, err, code) = run(&programs.ddcutil, &argrefs)?;
    if code != 0 && !text.contains("VCP ") {
        return Err(Error::Exit {
            code,
            text: format!(
                "{}: {}",
                program_display_hint(&programs.ddcutil),
                if err.trim().is_empty() { text } else { err }
            ),
        });
    }
    let out = parse_terse_getvcp(&text);
    if out.is_empty() {
        return Err(Error::Parse(text.trim().to_string()));
    }
    Ok(out)
}

/// Parse one batched terse `getvcp` answer (`VCP …` lines) into readings. Pure, so
/// the self-test can assert the parsing rules - including the rule LG's OnScreen
/// Control for Windows applies, "current 0 *and* maximum 0 means the monitor does not
/// know this code" - against crafted replies, with no bus involved.
pub fn parse_terse_getvcp(text: &str) -> BTreeMap<u8, Reading> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut it = trimmed.split_whitespace();
        if it.next() != Some("VCP") {
            continue;
        }
        let Some(code_tok) = it.next() else { continue };
        let Ok(code) = u8::from_str_radix(code_tok, 16) else { continue };
        let Some(kind) = it.next() else { continue };
        if kind == "ERR" {
            out.insert(
                code,
                Reading {
                    error: Some("no answer".into()),
                    ..Default::default()
                },
            );
            continue;
        }
        let tokens: Vec<&str> = it.collect();
        let nums: Vec<u16> = tokens.iter().filter_map(|t| parse_number(t)).collect();
        let mut r = Reading {
            raw: tokens.join(" "),
            ..Default::default()
        };
        match nums.len() {
            0 => r.error = Some("no value".into()),
            1 => r.current = Some(nums[0]),
            2 => {
                // "VCP 12 C 70 100" - current first, then the maximum (measured: contrast
                // reads 70 with a maximum of 100, sharpness 50 with a maximum of 100).
                r.current = Some(nums[0]);
                r.max = Some(nums[1]);
            }
            // Only an exact four-number reply is the max-high/max-low/current-high/
            // current-low form. Anything else (a three-number line, a table reply) is
            // recorded as an unexpected answer, never indexed past the end - a panic
            // here would take the whole tray app down (release builds use
            // panic="abort").
            4 => {
                // "VCP F9 CNC x00 xff x00 x32" - the VCP feature reply fields
                // maximum-high, maximum-low, current-high, current-low: the same order
                // LG's OnScreen Control for Windows reads them out of the reply.
                r.max = Some((nums[0] << 8) | nums[1]);
                r.current = Some((nums[2] << 8) | nums[3]);
            }
            _ => r.error = Some("unexpected reply".into()),
        }
        // A code that answers current 0 *and* maximum 0 is the monitor saying it does not
        // know this code (LG's OnScreen Control for Windows reports it as an unsupported
        // code), not a value of zero.
        if r.current == Some(0) && r.max == Some(0) {
            r.error = Some("not supported".into());
            r.current = None;
            r.max = None;
        }
        out.insert(code, r);
    }
    out
}

/// The exact argument list a write produces (after the program path). `setvcp` builds
/// its arguments with this, so the self-test checks the real command line rather than
/// a copy of it.
///
/// * `--noverify`: ddcutil 3.0.2 verifies by default (`ddcutil --help`:
///   "--verify  Verify the value set by setvcp (default)") and would run its own
///   set/verify cycles on top of the app's single read-back. One check: the one that
///   can show the user the number.
/// * `--permit-unknown-feature`: **only** for 0x15. Measured on the real panel:
///   `ddcutil setvcp 15 …` refuses and sends nothing ("Unrecognized VCP feature
///   code: 0x15") unless this flag is given; with it, the
///   switch worked and a Calibration 2 -> Calibration 1 -> Calibration 2 round trip
///   was lossless. The flag appears on no other write.
pub fn setvcp_args(bus: &str, code: u8, value: u16) -> Vec<String> {
    let mut args = vec!["--noverify".to_string()];
    if code == 0x15 {
        args.push("--permit-unknown-feature".into());
    }
    args.extend([
        "--bus".to_string(),
        bus.to_string(),
        "setvcp".to_string(),
        format!("{code:02X}"),
        value.to_string(),
    ]);
    args
}

/// One write, one attempt.
pub fn setvcp(programs: &Programs, bus: &str, code: u8, value: u16) -> Result<(), Error> {
    let args = setvcp_args(bus, code, value);
    let argrefs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (out, err, code_status) = run(&programs.ddcutil, &argrefs)?;
    if code_status != 0 {
        return Err(Error::Exit {
            code: code_status,
            text: format!(
                "{}: {}",
                program_display_hint(&programs.ddcutil),
                if err.trim().is_empty() { out } else { err }
            ),
        });
    }
    Ok(())
}

/// Reads one code back, once. Used as the single check after a write.
pub fn read_one(programs: &Programs, bus: &str, code: u8) -> Result<Reading, Error> {
    let values = getvcp(programs, bus, &[code])?;
    values
        .get(&code)
        .cloned()
        .ok_or_else(|| Error::Parse(format!("no answer for {code:02X}")))
}

/// KDE display power. Only `off` is used by this app: any key or mouse movement wakes
/// the screen, so there is no "screen on" control to press.
pub fn dpms(programs: &Programs, mode: &str) -> Result<String, Error> {
    ok(&programs.kscreen, &["--dpms", mode])
}

/// kscreen's name for one of ddcutil's connectors: ddcutil prints `card1-HDMI-A-1`,
/// kscreen calls the same output `HDMI-A-1` (seen in both programs' real output).
fn kscreen_output_name(connector: &str) -> &str {
    match connector.split_once('-') {
        Some((_, rest)) => rest,
        None => connector,
    }
}

/// The current mode of one output, from `kscreen-doctor -o` (read-only), as
/// "3440 × 1440 @ 240 Hz". Returns None when that output is not in the list, so the app
/// can never show another screen's mode.
pub fn current_mode(programs: &Programs, connector: &str) -> Option<String> {
    let text = strip_ansi(&ok(&programs.kscreen, &["-o"]).ok()?);
    let name = kscreen_output_name(connector);
    let mut in_output = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("Output:") {
            // "Output: 1 HDMI-A-1 connected 3840x2160+0+0 ( 0 )"
            in_output = t
                .split_whitespace()
                .nth(2)
                .is_some_and(|field| field == name);
            continue;
        }
        if !in_output {
            continue;
        }
        if let Some(modes) = t.strip_prefix("Modes:") {
            // "Modes: … 7:3440x1440@239.99* …" - the star marks the mode in use, and
            // libkscreen may add a `!` after it; a token ending `*!` must still count, or
            // the resolution label is lost.
            for tok in modes.split_whitespace() {
                if let Some(current) = tok.trim_end_matches('!').strip_suffix('*') {
                    let mode_id = current.split(':').next_back().unwrap_or(current);
                    return Some(prettify_mode(mode_id));
                }
            }
            return None;
        }
    }
    None
}

/// "3440x1440@239.99" -> "3440 × 1440 @ 240 Hz"
fn prettify_mode(mode: &str) -> String {
    match mode.split_once('@') {
        Some((size, refresh)) => {
            let size_pretty = size.replace('x', " × ");
            match refresh.parse::<f64>() {
                Ok(r) => {
                    let whole = r.round();
                    if (r - whole).abs() < 0.05 {
                        format!("{size_pretty} @ {whole:.0} Hz")
                    } else {
                        format!("{size_pretty} @ {r:.1} Hz")
                    }
                }
                Err(_) => mode.replace('x', " × "),
            }
        }
        None => mode.replace('x', " × "),
    }
}
