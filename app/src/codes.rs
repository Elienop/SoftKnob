//! The VCP code table: what each code means, which values are proven, and whether the
//! app is allowed to write it.
//!
//! Every entry carries the evidence it was established from, as a text beside the code
//! (`Spec::evidence`). The window does not show it.
//!
//! The rules encoded here (this app's own safety rules, sharpened by what LG's OnScreen
//! Control for Windows and the real panel do):
//! * VCP 04, 05, 06, 08, 0A (resets) and E4..EB (calibration, gamma LUT, colour matrix,
//!   test patterns) are never offered and never written. D6 (power mode) is neither read
//!   nor written: this app switches the picture off through KDE instead.
//! * VCP 15, the picture mode, is written **only** when the user picks one of the
//!   eleven measured mode values in the left picture-mode list (`Job::SetPictureMode`).
//!   Never from a profile, a slider path, diagnostics, or any probe: `check_write(15)`
//!   refuses it, so the generic write path cannot reach it at all.
//! * A manufacturer-specific code (0x15, 0x4D..0x4F, 0xE0..0xFF) is written only when
//!   its meaning is proven *and* its real value range is known (each one's evidence is
//!   in its `Spec` below). A maximum the panel reports as 0xFF for these codes is
//!   LG's placeholder, not a range: F7, F8, FA and F9 all answer `x00 xff` while their
//!   real option counts are 4, 2, 2 and unknown. So 0xF9 stays read-only until its
//!   range is measured. Option lists whose words cannot be tied to numbers stay
//!   read-only.

/// Codes that are never sent, never read and never displayed. `ddcutil` knows 04, 05, 06, 08
/// and 0A as standard write-only features (`ddcutil vcpinfo 04`: "Restore factory defaults")
/// and would send them if asked, so `check_write` refusing them is this app's barrier against
/// a factory reset.
pub const FORBIDDEN_ALWAYS: &[u8] = &[
    0x04, 0x05, 0x06, 0x08, 0x0A, 0xD6, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xEB,
];

/// The codes this app never reads: the one list for "never read". The real panel refuses
/// all three (`getvcp 2E`/`F0`/`AA` -> ERR, ~225 ms each, in a read-only probe on
/// 2026-12-18) and none is in its capability string, so a row for them could never show
/// and each read would cost a quarter of a second per refresh. `0xF0` and `0xAA` keep a
/// spec only to record their documented meaning; `0x2E` has no spec (LG's OnScreen Control
/// for Windows reads it only on two models, 34GP950G and 25GR75FG, and this panel is
/// neither). `read_codes` skips every code here, so a 0x2E row that came back would still
/// never be read; the `lgrefresh` self-test step checks the read list against the probe's
/// own list of refused codes.
pub const NOT_POLLED: &[u8] = &[0x2E, 0xF0, 0xAA];

macro_rules! v {
    ($value:expr, $name:expr) => {
        Value { value: $value, name: $name }
    };
}

/// The eleven picture modes of this monitor, in the order the monitor's own Game Mode
/// menu lists them, with the value each one writes to VCP 0x15. Every pair was mapped
/// live on 2026-12-17 by stepping through the menu while a read-only watcher polled
/// `getvcp 15` once a second; each logged reading matches a photo of the menu to within
/// one second, and both passes through the menu agree.
pub const PICTURE_MODES: &[Value] = &[
    v!(0x2D, "Gamer 1"),
    v!(0x2E, "Gamer 2"),
    v!(0x1E, "FPS"),
    v!(0x1F, "RTS"),
    v!(0x31, "Vivid"),
    v!(0x01, "Reader"),
    v!(0x27, "HDR Effect"),
    v!(0x0F, "sRGB"),
    v!(0x06, "Color Weakness"),
    v!(0x12, "Calibration 1"),
    v!(0x13, "Calibration 2"),
];

/// The same eleven modes as the grouped list in the window's left column, in the
/// monitor's own menu order. LG groups the list the same way for its UltraGear monitors:
/// a screenshot in LG's OnScreen Control help manual shows GAME MODE (Gamer 1, Gamer 2,
/// FPS, RTS), GENERAL MODE (Reader, HDR Effect, Vivid) and ADVANCED MODE (Calibration1,
/// Calibration2). That screenshot's model has no sRGB or Color Weakness, so **where those
/// two belong is an assumption**: they sit in GENERAL here.
pub const PICTURE_MODE_GROUPS: &[(&str, &[Value])] = &[
    (
        "Game",
        &[v!(0x2D, "Gamer 1"), v!(0x2E, "Gamer 2"), v!(0x1E, "FPS"), v!(0x1F, "RTS")],
    ),
    (
        "General",
        &[
            v!(0x31, "Vivid"),
            v!(0x01, "Reader"),
            v!(0x27, "HDR Effect"),
            v!(0x0F, "sRGB"),
            v!(0x06, "Color Weakness"),
        ],
    ),
    ("Advanced", &[v!(0x12, "Calibration 1"), v!(0x13, "Calibration 2")]),
];

/// Only these values may ever be written to 0x15. A reading outside the set is shown as
/// "Mode <n>" and cannot be chosen.
pub fn picture_mode_value_ok(value: u16) -> bool {
    PICTURE_MODES.iter().any(|m| m.value == value)
}

/// The name of a measured picture mode, if the value is one of the eleven.
pub fn picture_mode_name(value: u16) -> Option<&'static str> {
    PICTURE_MODES.iter().find(|m| m.value == value).map(|m| m.name)
}

/// The panel answers 0xFF for some manufacturer option codes when the current picture
/// mode does not offer the feature at all (measured: F7 and FA read `x00 xff x00 xff`
/// in Calibration 2, where the monitor's menu offers no Response Time or Motion Blur
/// setting). It is not a value of 255.
pub fn reads_as_not_available(code: u8, value: u16) -> bool {
    value == 0xFF && matches!(code, 0xF5 | 0xF6 | 0xF7 | 0xF8 | 0xFA)
}

/// How long the app waits after an ordinary write before reading the code back: the same
/// 100 ms pause LG's OnScreen Control for Windows makes after every write. (A picture-mode
/// write waits longer: `engine::settle_after`.) ddcutil's own dynamic sleep
/// (`--enable-dynamic-sleep`, default, `ddcutil --help`) covers the bus timings; this
/// pause is only so the panel has settled before the one read-back.
pub const SETTLE_AFTER_WRITE_MS: u64 = 100;

// The bus timings of LG's OnScreen Control for Windows, NOT re-implemented here: it tries
// a write 3 times; it tries a read 3 times, pausing 40 ms after a bus error and 200 ms
// after an empty reply; and it repeats a property read up to 10 times. Those are
// bus-level loops inside one process; ddcutil 3.0.2 already has its own equivalents
// (`--maxtries`, `--max-setvcp-and-verify-tries`, dynamic sleep), so this app runs each
// ddcutil call once.

/// The codes that LG's OnScreen Control for Windows reads when it builds its status of the
/// monitor, in the order it reads them. It records what that routine covers; it is NOT the
/// list this app reads (`read_codes` is). The self-test's `lgrefresh` step checks that every
/// code here outside `NOT_POLLED` is read. This is not a poller: LG's program has no
/// periodic refresh, and its window never sends the request that runs this routine in the
/// install that was examined (that last point was read once and not re-checked).
///
/// `0x2E` and `0xF9` are alternatives, not a sequence: LG's program reads `0x2E` when a
/// per-model flag is set and `0xF9` otherwise; both fill the same Black Stabilizer slot.
/// The flag is set only for two models, `34GP950G` and `25GR75FG`, and this panel is
/// neither, so LG's program reads `0xF9` here, which is also what this app reads. The live
/// probe agrees: `getvcp 2E` -> `ERR` "Unsupported feature code" in 224 ms (2026-12-18).
/// The E-codes the same routine touches (`0xE0`/`0xE1` writes, `0xE2`/`0xE3`/`0xE4` reads)
/// sit behind the SAME flag, so they never come up on this monitor. They are **not** on this
/// list; this app never reads them (no `Spec`) and never writes them (`check_write` refuses
/// them, and `0xE4` is also in `FORBIDDEN_ALWAYS`).
pub const LG_REFRESH_CODES: &[u8] = &[
    0x10, 0x12, 0x2E, 0xF9, 0x62, 0xF5, 0x15, 0xF6, 0xF7, 0xF8, 0x8D, 0x87, 0x72, 0x14, 0x69, 0x16,
    0x18, 0x1A, 0xFA,
];

// LG's OnScreen Control for Windows marks a failed read with the number 1001 (0x3e9) and a
// failed read-back after a write with 1002 (0x3ea). This app keeps both cases as `None`
// ("no answer") and never shows a magic number as a value: the reply parser
// (`ddcutil::parse_terse_getvcp`) never turns a failed read into a number, and
// `reads_as_not_available` keys on 0xFF only. Recorded here as documentation; not a value
// this app can ever treat as one.

/// The codes whose 16-bit reply is a list of options packed into bits, not a number.
/// Exactly the codes LG's OnScreen Control for Windows decodes as bit lists
/// (`bitmask_options`, below).
pub fn is_bitmask_list(code: u8) -> bool {
    matches!(code, 0x45 | 0x4D..=0x4F | 0xF4)
}

/// Decode LG's bit-mask list registers into option numbers, following the way LG's
/// OnScreen Control for Windows decodes them. It walks bits 0..15 of the reply in order
/// and emits one option per set bit, taken from a 16-entry table per code. Each
/// of LG's tables is a plain run: `00 01 … 0F`,
/// `10 11 … 1F`, `20 21 … 2F` and `30 31 … 3F`, so each option is the code's table base plus
/// the bit number. `0xF4` has no table; LG's program decodes it directly: bits 0-4 → `0..4`,
/// bit 5 → `0xF1` (LG's F-engine brightness code). Every other code's reply LG passes
/// through unchanged - `None` here means "no list", never "empty list".
pub fn bitmask_options(code: u8, mask: u16) -> Option<Vec<u16>> {
    let base = match code {
        0x4D => 0x0000u16,
        0x4E => 0x0010,
        0x4F => 0x0020,
        0x45 => 0x0030,
        0xF4 => {
            let mut v = Vec::new();
            for bit in 0..5u16 {
                if mask & (1 << bit) != 0 {
                    v.push(bit);
                }
            }
            if mask & (1 << 5) != 0 {
                v.push(0xF1);
            }
            return Some(v);
        }
        _ => return None,
    };
    let mut v = Vec::new();
    for bit in 0..16u16 {
        if mask & (1 << bit) != 0 {
            v.push(base + bit);
        }
    }
    Some(v)
}

/// The 16-bit value a list register carries: **always the current field**. Measured
/// on this panel 2026-12-17 20:15: the mask sits in the current field (`0x4D` answers
/// `xff xff x80 x02` -> current `0x8002`) and the maximum field is LG's `0xFFFF`
/// placeholder, never a mask. A current of 0 is an empty list (`0x45` answers current
/// `0x0000`: nothing in its `30..3F` block). Falling back to the maximum when the
/// current is 0 would decode the placeholder `0xFFFF` as all sixteen options - the
/// measurement rules that out.
pub fn bitmask_current(current: Option<u16>) -> Option<u16> {
    current
}

// What the mode-list registers are on THIS panel, per the 2026-12-17 20:15
// measurement: decoded through the tables above they answer `01 0F` (4D),
// `12 13 1E` (4E), `21 27 28 29 2B 2C` (4F), and nothing (45).
// That is **not** this panel's list of picture modes: of 4F's six
// options only `27` (HDR Effect) is a mode seen on the menu, while Gamer 1
// (`2D`), Gamer 2 (`2E`), RTS (`1F`), Vivid (`31`) and Color Weakness (`06`)
// are proven live by photo and log and are absent from every register. What
// `21 28 29 2B 2C` mean is **unknown** (they may appear only with an HDR
// signal, or the pairing may be wrong - not guessed). The eleven live-mapped
// modes are the mode list; these registers are a Diagnostics readout and mark,
// dim or gate nothing - no monitor reply can add a mode to the eleven, remove
// one, or be required for one to be clickable (ui.rs's mode list reads no
// register; the eleven are a compile-time constant here). LG's names for these
// registers suggest "the monitor's own supported-mode list"; the measurement
// refutes that.

/// The codes this build may write through the ordinary path (sliders, dropdowns other
/// than picture mode, and profiles). Adding a code here requires its evidence first:
/// meaning, value range or value list, and where it was found. `0x60` (input source) is
/// not here: this panel ignores the write.
///
/// `0x87` (sharpness) is here: LG's OnScreen Control for Windows pairs it with its name
/// `eMCCS_OPCODE_IMAGE_SHARPNESS`, and the panel answers a real range (`getvcp 87` ->
/// `C 50 100`). `0xF9` is not: the panel's "max 255" reply is LG's placeholder (F7, F8
/// and FA report the same `x00 xff` maximum with 2-4 real options), so its true range is
/// unproven and it is read-only until that range is measured on the monitor's menu.
pub const WRITE_APPROVED: &[u8] = &[0x10, 0x12, 0x14, 0x16, 0x18, 0x1A, 0x62, 0x87];

/// Reason a write through the ordinary path was refused, checked before anything
/// touches the bus. Picture mode (0x15) deliberately fails this check: it is written
/// only by `Job::SetPictureMode`, after `picture_mode_value_ok`.
/// The refusal's words reach the bottom bar as "<setting> can't be changed here: <why>"
/// (ui.rs `write_gestured`), so each one is a plain sentence tail for the user; the
/// evidence for why a code is not written lives in the `Spec` rows.
pub fn check_write(code: u8) -> Result<(), &'static str> {
    if FORBIDDEN_ALWAYS.contains(&code) {
        return Err("this app never changes factory-reset or calibration settings");
    }
    if code == 0x15 {
        return Err("use the picture mode list on the left");
    }
    if WRITE_APPROVED.contains(&code) {
        return Ok(());
    }
    // A manufacturer-specific code and any other code that is not approved get the same
    // words, so there is one line, not two that say the same thing.
    Err("this app only reads it")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    /// The Monitor tab's three columns, mirroring the BASIC / COLOR / GAME columns of a
    /// screenshot in LG's OnScreen Control help manual.
    Basic,
    Colour,
    Game,
    /// The Screen tab: volume.
    Screen,
    /// Only the Diagnostics (Advanced) table.
    Advanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// A control the user can use.
    Write,
    /// Shown with its current value, no control.
    Read,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A number with a range: drawn as label + value on one line with a slider under it
    /// (no separate [−]/[+] buttons - a one-unit change is a slider click or an arrow key
    /// with `step_by(1.0)`).
    Slider,
    /// A list of named options: drawn as a dropdown.
    Choice,
    /// A raw read-only number, for the Advanced table.
    Raw,
}

/// One documented value of a code.
#[derive(Debug, Clone, Copy)]
pub struct Value {
    pub value: u16,
    /// The name to show. Empty means "LG names this value nowhere we can prove".
    pub name: &'static str,
}

/// One VCP code, as this app understands it.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub code: u8,
    /// Label shown in the window (short, LG's own wording where LG's program uses one).
    pub label: &'static str,
    /// LG's own name for this code, shown in the hover of the code's Diagnostics row.
    pub lg_name: Option<&'static str>,
    pub panel: Panel,
    pub kind: Kind,
    pub access: Access,
    /// Values proven by a live mapping on the monitor or by its own capability string.
    pub values: &'static [Value],
    /// Where this setting lives in the monitor's own on-screen menu, in the menu's own
    /// words (e.g. "Game Adjust \u{203a} VRR"), so the window sends the user to a row the
    /// menu actually has. None when the menu path is not established.
    pub menu_hint: Option<&'static str>,
    /// What this entry rests on: the monitor's capability string, ddcutil's own
    /// description of the code, live reads with their dates, and what LG's OnScreen
    /// Control for Windows does with the code. Kept beside the code for the reader; it is
    /// not shown in the window and no code reads it.
    #[allow(dead_code)]
    pub evidence: &'static str,
}

/// The code table, one `Spec` per code. A row's `lg_name` is shown in full,
/// `eMCCS_OPCODE_` prefix included, in its Diagnostics hover.
pub const SPECS: &[Spec] = &[
    // ---- picture mode first: it governs everything under it ----------------------
    Spec {
        code: 0x15,
        label: "Picture mode",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_PICTURE_MODE_VALUE"),
        // Picture mode is not a row inside a tab. It is the grouped list in the left
        // column (codes::PICTURE_MODE_GROUPS), written only from there. Panel::Advanced
        // keeps it in the Diagnostics table only.
        panel: Panel::Advanced,
        kind: Kind::Choice,
        access: Access::Write,
        values: PICTURE_MODES,
        menu_hint: None,
        evidence: "Code: from LG's OnScreen Control for Windows, which checks for 0x15 in its write path next to a log line naming it 'eMCCS_OPCODE_MANUFACTURER_PICTURE_MODE_VALUE', and reads 0x15 under the same name in its list of game-screen settings. The eleven values: mapped live on 2026-12-17 by walking the monitor's Game Mode menu while a read-only watcher polled getvcp 15 each second, cross-checked against photos of the menu; both passes agree, and no reading outside the eleven appeared. Switching from the PC was measured: ddcutil setvcp 15 is refused as an unknown feature unless --permit-unknown-feature is given; with it, a Calibration 2 -> Calibration 1 -> Calibration 2 round trip was lossless. Note: the capability string's list for 15 (01 06 11 13 14 15 18 19 20 22 23 24 28 29 32 48, 'interpretation unavailable') is NOT the set this monitor actually uses - eight of the eleven measured values (2D 2E 1E 1F 31 27 0F 12) are absent from it.",
    },
    // ---- standard MCCS codes this app writes ------------------------------------
    Spec {
        code: 0x10,
        label: "Brightness",
        lg_name: Some("eMCCS_OPCODE_IMAGE_LUMINANCE"),
        panel: Panel::Basic,
        kind: Kind::Slider,
        access: Access::Write,
        values: &[],
        menu_hint: None,
        evidence: "ddcutil vcpinfo 10 = Brightness, Read Write, Continuous. LG's OnScreen Control for Windows has a Brightness slider with minus and plus buttons; a screenshot in its help manual shows the row '- Brightness (50)'. LG's command-line help gives the range 0~100. Measured writable on this panel (100 -> 80 -> 100 accepted).",
    },
    Spec {
        code: 0x12,
        label: "Contrast",
        lg_name: Some("eMCCS_OPCODE_IMAGE_CONTRAST"),
        panel: Panel::Basic,
        kind: Kind::Slider,
        access: Access::Write,
        values: &[],
        menu_hint: None,
        evidence: "ddcutil vcpinfo 12 = Contrast, Read Write, Continuous. LG's OnScreen Control for Windows has a Contrast slider; the same help-manual screenshot shows a row '- Contrast'. MCCS standard code. In Calibration 2 the panel keeps 70 against a write (DDCRC_VERIFY) - the app shows that as a Locked row, not an error.",
    },
    Spec {
        code: 0x87,
        label: "Sharpness",
        lg_name: Some("eMCCS_OPCODE_IMAGE_SHARPNESS"),
        panel: Panel::Basic,
        kind: Kind::Slider,
        access: Access::Write,
        values: &[],
        menu_hint: None,
        evidence: "From LG's OnScreen Control for Windows: it reads 0x87 immediately before logging 'eMCCS_OPCODE_IMAGE_SHARPNESS', which pairs the name with the number. Measured on this panel: ddcutil --terse getvcp 87 -> 'VCP 87 C 50 100' (current 50, max 100) - the same 50 that OnScreen Control's Sharpness row shows in a screenshot in its help manual. It is NOT in this monitor's capability string, so that list alone would say Sharpness has no target; but LG's own write path writes without checking the code against that list, so it never consults it. Refused in Calibration 2 (kept 50) - shown as Locked.",
    },
    Spec {
        code: 0x62,
        label: "Volume",
        lg_name: Some("eMCCS_OPCODE_AUDIO_SPEAKER_VOLUME"),
        panel: Panel::Screen,
        kind: Kind::Slider,
        access: Access::Write,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: 62 (Audio speaker volume)'; ddcutil vcpinfo 62 = Read Write. LG's OnScreen Control for Windows has a Volume slider with a minus button.",
    },
    Spec {
        code: 0x14,
        label: "Colour temperature",
        lg_name: Some("eMCCS_OPCODE_IMAGE_COLOR_PRESET"),
        panel: Panel::Colour,
        kind: Kind::Choice,
        access: Access::Write,
        values: &[v!(0x05, "6500 K"), v!(0x08, "9300 K"), v!(0x0B, "User 1")],
        menu_hint: None,
        evidence: "This monitor's own capability string: 'Feature: 14 (Select color preset) Values: 05: 6500 K, 08: 9300 K, 0b: User 1' (ddcutil --bus N capabilities). ddcutil vcpinfo 14 = 'Select color preset', Read Write. LG's OnScreen Control for Windows controls this with its Colour Temperature drop-down; 'Colour temperature' is its word for it.",
    },
    Spec {
        code: 0x16,
        label: "Red",
        lg_name: Some("eMCCS_OPCODE_IMAGE_RED_VEDIO_GAIN"),
        panel: Panel::Colour,
        kind: Kind::Slider,
        access: Access::Write,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: 16 (Video gain: Red)'. LG's OnScreen Control for Windows has a Red slider with minus and plus buttons in its Color Adjust popup. LG's command-line help lists '-c redgain -o set [Value]'. Refused in Calibration 2 (kept 50) - shown as Locked.",
    },
    Spec {
        code: 0x18,
        label: "Green",
        lg_name: Some("eMCCS_OPCODE_IMAGE_GREEN_VEDIO_GAIN"),
        panel: Panel::Colour,
        kind: Kind::Slider,
        access: Access::Write,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: 18 (Video gain: Green)'. LG's OnScreen Control for Windows has a Green slider. LG's command-line help lists '-c greengain'.",
    },
    Spec {
        code: 0x1A,
        label: "Blue",
        lg_name: Some("eMCCS_OPCODE_IMAGE_BLUE_VEDIO_GAIN"),
        panel: Panel::Colour,
        kind: Kind::Slider,
        access: Access::Write,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: 1A (Video gain: Blue)'. LG's OnScreen Control for Windows has a Blue slider. LG's command-line help lists '-c bluegain'.",
    },
    Spec {
        code: 0xFE,
        label: "Gamma",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_IMAGE_GAMMA_PRESET"),
        panel: Panel::Colour,
        kind: Kind::Choice,
        access: Access::Read,
        values: &[],
        menu_hint: Some("Picture Adjust \u{203a} Gamma"),
        evidence: "LG's OnScreen Control for Windows names this code IMAGE_GAMMA_PRESET and shows it as a Gamma drop-down, in its normal and its game layout; its string table lists 'Gamma 0..2.6', and a screenshot in its help manual shows the drop-down reading 'Mode 2'. LG's command-line help lists '-c gamma' with 'Gamma2.2, Gamma1.8, etc.'. This monitor currently reads 0x0d, which matches none of those, and no pairing of a number with any of them was found in LG's program. Gamma is dimmed in the monitor's own menu in Calibration 2 (photographed 2026-12-17).",
    },
    // No 0x60 (input source) row, so it is never read or shown: this panel ignores the
    // write and misreads the read, and LG's OnScreen Control for Windows never touches it.
    // ---- manufacturer codes -----------------------------------------------------
    // The *number* of each one is paired with LG's own name by LG's OnScreen Control
    // for Windows itself: in its own list of code names, and for F7-FA also in a log line
    // beside the read. What is still
    // missing is which *option name* (Faster, On, ...) sits at which number for the
    // remaining option codes: that lives in LG's model database, which ships
    // encrypted. So those codes stay
    // read-only. Picture mode (0x15) is a manufacturer code too, but its eleven values
    // were mapped live on 2026-12-17; it is above, at the head of the table.
    Spec {
        code: 0xF7,
        label: "Response time",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_RESPONSE_TIME"),
        panel: Panel::Game,
        kind: Kind::Choice,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "From LG's OnScreen Control for Windows: it reads 0xF7 and logs it as 'eMCCS_OPCODE_MANUFACTURER_RESPONSE_TIME'. So the code is certain; what is not proven is which number the words 'Faster'/'Fast'/'Fastest' mean. Capability lists values 00 01 02 03; the live read answers 'VCP F7 CNC x00 xff x00 xff'. Mapped live 2026-12-17: Calibration 2 offers no response-time option in the monitor's menu at all (photographed), so 0xFF here means 'not available in this picture mode', not 255. Read-only until a name is paired with a number on this panel. LG's program shows it as a Response Time drop-down.",
    },
    Spec {
        code: 0xF8,
        label: "VRR",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_FREE_SYNC"),
        panel: Panel::Game,
        kind: Kind::Choice,
        access: Access::Read,
        values: &[v!(0x01, "On")],
        menu_hint: Some("Game Adjust \u{203a} VRR"),
        evidence: "From LG's OnScreen Control for Windows: it reads 0xF8 and logs it as 'eMCCS_OPCODE_MANUFACTURER_FREE_SYNC'. Capability lists 00 01; live read 'VCP F8 CNC x00 xff x00 x01'. Mapped live 2026-12-17: the monitor's header showed VRR ON and Game Adjust > VRR = On at that same moment (photographed), so 01 = On is proven; 00 = Off is the obvious pair but was never read, so it is not in the value list. LG's command-line help names 'off, on, basic, extended' for other panels. LG's program shows it as a drop-down; its word for the feature is Adaptive-Sync.",
    },
    Spec {
        code: 0xF9,
        label: "Black stabilizer",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_BLACK_STABILIZER"),
        panel: Panel::Game,
        kind: Kind::Slider,
        access: Access::Read,
        values: &[],
        menu_hint: Some("Game Adjust \u{203a} Black Stabilizer"),
        evidence: "From LG's OnScreen Control for Windows: it reads 0xF9 and logs it as 'eMCCS_OPCODE_MANUFACTURER_BLACK_STABILIZER', in the same list where it pairs 0x87 with sharpness. A plain number, not an option list: LG's program passes values that are not bit masks through unchanged. Read-only: the panel answers max 0xFF, but that is LG's placeholder (F7, F8 and FA answer the same x00 xff with 2-4 real options), the 2026-12-17 walk saw values 0x32-0x46 (50-70) change per picture mode, and a live write of 55 was refused in Calibration 2. Until the real range is read at both ends of the monitor's menu the number is shown, not written. On some LG panels LG's program puts Black Stabilizer at the standard code 0x2E instead of 0xF9 (one slot, two possible codes: it reads 0x2E when a per-model flag is set, else 0xF9; it tests the same flag for other codes too, 0xF7/0xE4 and 0xE2/0xE3). That flag is set only for two model names, 34GP950G and 25GR75FG, so 0x2E is for those models alone - not for this one, whose EDID model text and product code 0x9E8C appear in none of LG's six model-class lists (9E8C and 8C9E both have 0 hits among the strings of LG's native settings manager). 0xF9 is therefore the code LG's program uses on this monitor, established from LG's program and not guessed; the live probe agrees ('getvcp 2E' -> ERR, 'Unsupported feature code', 2026-12-18). LG's program shows it as a Black Stabilizer slider.",
    },
    // There is NO `0x2E` ("Gray scale expansion") row here. LG's OnScreen Control for
    // Windows fills ONE Black Stabilizer slot from `0x2E` (instead of `0xF9`) when a
    // per-model flag is set; that flag is set only for two other models, and the real
    // panel refuses 0x2E as well: a read-only probe on 2026-12-18 answered `getvcp 2E` ->
    // `VCP 2E ERR` ("Unsupported feature code") in 224 ms, and this panel lists neither
    // 2E nor the sibling in its capability string. A row that can never show costs ~0.2 s
    // of every refresh, so there is none, and 0x2E is in `NOT_POLLED`, the one list of
    // codes this app never reads. What the two-code slot means (one Black Stabilizer
    // slot, two possible codes) is recorded in Black Stabilizer's own evidence above.
    Spec {
        code: 0xFA,
        label: "Motion blur",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_MOTION_BLUR"),
        panel: Panel::Game,
        kind: Kind::Choice,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "From LG's OnScreen Control for Windows: it reads 0xFA and logs it as 'eMCCS_OPCODE_MANUFACTURER_MOTION_BLUR'. Live read 'VCP FA CNC x00 xff x00 xff'. Mapped live 2026-12-17: Calibration 2 has no motion-blur option in the monitor's menu (photographed), so this 0xFF means 'not available in this picture mode'. The two names LG's command-line help gives ('off, on') cannot be tied to numbers from LG's program files, so it stays read-only. LG's program shows it as a motion-blur-reduction check box.",
    },
    Spec {
        code: 0x4D,
        // The MEANING column states what this app KNOWS. "Picture mode list", LG's
        // name for the code, would reassert the inference the 2026-12-17 20:15
        // measurement disproved (see the evidence). LG's own name rides in the hover,
        // as it does for every other row.
        label: "List register 4D (meaning unknown)",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_GET_PICTURE_MODE_LIST"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code GET_PICTURE_MODE_LIST. LG's command-line tool asks the monitor for this list ('-c picturemode -o list' in its help), so it is a read-only list register, not a setting. It is a bit mask in the CURRENT reply field: measured on this panel 2026-12-17 20:15 ('VCP 4D CNC xff xff x80 x02' -> mask 0x8002 -> options 01 0F). The maximum field xff xff is LG's placeholder, never a mask. LG's program walks its 16 bits (bit i -> option 00+i). Measured 2026-12-17; the decoded options do NOT match this panel's walked mode list - meaning unknown, Diagnostics readout only.",
    },
    Spec {
        code: 0x4E,
        label: "List register 4E (meaning unknown)",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_GET_PICTURE_MODE_LIST1"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code GET_PICTURE_MODE_LIST1 (read-only list register). Measured 2026-12-17 20:15: 'VCP 4E CNC xff xff x40 x0c' -> current-field mask 0x400C -> options 12 13 1E. It agrees with part of the walked mode list (Calibration 1, Calibration 2, FPS) but is not the whole list; meaning unknown, Diagnostics readout only.",
    },
    Spec {
        code: 0x4F,
        label: "List register 4F (meaning unknown)",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_GET_PICTURE_MODE_LIST2"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code GET_PICTURE_MODE_LIST2 (read-only list register). Measured 2026-12-17 20:15: 'VCP 4F CNC xff xff x1b x82' -> current-field mask 0x1B82 (bit 15 clear) -> options 21 27 28 29 2B 2C. Of these only 27 (HDR Effect) is a mode proven on the menu; Gamer 1/2, RTS, Vivid and Color Weakness are proven but absent here, so this register is NOT the panel's mode list - meaning unknown, Diagnostics readout only.",
    },
    Spec {
        code: 0x45,
        label: "List register 45 (meaning unknown)",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_GET_PICTURE_MODE_LIST3"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code GET_PICTURE_MODE_LIST3. Its feature check reads it right after LIST2, under a test of bit 15 (0x8000) of a value (an inferred pairing rule, not used by this app: the measurement below shows the registers are not the mode list anyway). Measured 2026-12-17 20:15: 'VCP 45 CNC xff xff x00 x00' -> current 0 = an EMPTY list (the maximum field xff xff is LG's placeholder, never a mask). LG's program would decode its block as 30..3F (its table bytes verified). Meaning unknown; Diagnostics readout only.",
    },
    Spec {
        code: 0xF4,
        label: "Aspect ratio list",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_GET_RATIO_LIST"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code GET_RATIO_LIST. Read-only list; LG's command-line tool exposes the same feature as '-c ratio'. Bit mask, decoded as LG's program does: bits 0..4 mean options 0..4, bit 5 means the F-engine brightness code 0xF1. Measured 2026-12-17 20:15: 'VCP F4 CNC xff xff x00 x06' -> current-field mask 0x0006 -> options 1 2 (meaning unknown - never paired with the menu's ratio words).",
    },
    Spec {
        code: 0xF5,
        label: "Aspect ratio",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_RATIO_VALUE"),
        panel: Panel::Advanced,
        kind: Kind::Choice,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code RATIO_VALUE. The monitor's capability string lists values 01 02 03 04 '(interpretation unavailable)'; current read is 0x02. LG's command-line tool names the feature (ratio) but no pairing of a ratio name with a number was found in LG's install, and the monitor's own menu (Input > Aspect Ratio: Full-screen / Default / 4:3 / 16:9 / 16:10) was never paired with reads either. A 0xFF read here means 'not available in this picture mode'.",
    },
    Spec {
        code: 0xF6,
        label: "SES (Smart Resolution)",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_SES"),
        panel: Panel::Advanced,
        kind: Kind::Choice,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code SES. Capability lists values 00 01 02 '(interpretation unavailable)'; current read is 0xff. LG's command-line tool has a 'ses' command. The meaning of the three numbers is not established in LG's program; a 0xFF read means 'not available in this picture mode'.",
    },
    Spec {
        code: 0xFD,
        label: "Power lamp",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_POWER_LAMP_INDICATOR"),
        panel: Panel::Advanced,
        kind: Kind::Choice,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code POWER_LAMP_INDICATOR; the monitor lists 00 01. Reading it returns an error on this panel (ddcutil getvcp FD -> 'VCP FD ERR', rc=1), so the app says the monitor does not report it (no dash). LG's program never polls this code either: its only 0xFD traffic is a write (with the read-back that verifies it), special-cased in its DDC/CI layer with the log 'LAMP Indicator is set/reset'. It has a second use, in the application layer: a 0xFD write there is **'Set Focus View opcode'** - value 0x100 = on, 0 = off - and if the read-back does not match, it re-sends the same value up to 3 times with 150 ms between (verify always on there), giving up when the value comes back as LG's 1002 'no read-back' marker. So the same code carries both the lamp and the Screen Splitter's Focus View; the option words for the lamp are not proven, and this app keeps the row read-only.",
    },
    Spec {
        code: 0x72,
        label: "Gamma (LG code 72)",
        lg_name: Some("eMCCS_OPCODE_IMAGE_GAMMA"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "From LG's OnScreen Control for Windows: it reads 0x72 and the next log line says 'eMCCS_OPCODE_IMAGE_GAMMA'. Live read 'VCP 72 CNC xff xff x78 x00' - a packed 16-bit answer, not a small enum, so it is shown as raw text only. This is the code LG's own '-c gamma' command-line command reaches, not 0xFE ('-c gamma' is in its help; the code comes from the log line above).",
    },
    Spec {
        code: 0x69,
        label: "Colour temperature value",
        lg_name: Some("eMCCS_OPCODE_COLOR_TEMP_VALUE"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "From LG's OnScreen Control for Windows: it reads 0x69 immediately before the log 'eMCCS_OPCODE_COLOR_TEMP_VALUE'. Live read 'VCP 69 CNC xff xff x19 x64'. Read-only: the R/G/B gain sliders (0x16/0x18/0x1A) are the writable colour controls on this panel.",
    },
    Spec {
        code: 0x7A,
        label: "Gamma list",
        lg_name: Some("eMCCS_OPCODE_IMAGE_GET_GAMMA_LIST"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "From LG's OnScreen Control for Windows: it handles 0x7A next to the log 'eMCCS_OPCODE_IMAGE_GAMMA_LIST'. Live read 'VCP 7A C 240 65535'. A list register, never a setting - LG's command-line tool reads it with '-c gamma -o list' (the command is in its help).",
    },
    Spec {
        code: 0xF0,
        label: "Heartbeat (never written)",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_HEARTBEAT"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's monitor SDK has a heartbeat that *writes* this code: it writes 0xFF to 0xF0. Nothing in LG's install calls it, so LG's OnScreen Control for Windows never sends it (read once from LG's program, not re-checked). LG's program never reads 0xF0, and neither does this app: the panel refuses the read (live: 'VCP F0 ERR', 2026-12-18), so the code is in NOT_POLLED and its row never shows. Writing it would be a bus command this app has no evidence for, so it stays read-only, kept only for its documented meaning.",
    },
    Spec {
        code: 0xAA,
        label: "Screen orientation",
        lg_name: Some("eMCCS_OPCODE_IMAGE_SCREEN_ORIENTATION"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "From LG's monitor SDK: its auto-pivot check asks whether 0xAA is supported, which names 0xAA as the pivot/orientation code. That check only searches the list parsed from the monitor's capability string, so LG's program settles auto-pivot support without ever putting 0xAA on the bus. This panel has no 0xAA in its capability string and also refuses reads ('VCP AA ERR'), so LG's auto-pivot feature has no target here.",
    },
    Spec {
        code: 0xEF,
        label: "Display ID",
        lg_name: Some("eMCCS_OPCODE_MANUFACTURER_DISPLAYID"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows names this code MANUFACTURER_DISPLAYID and stores it as a display ID, used to address one of up to 4 monitors. Read-only identifier; reads 0xc020.",
    },
    // ---- read-only status codes (never written by policy) -------------------------
    // D6 (power mode) is in FORBIDDEN_ALWAYS: it is not even read. Waking this panel
    // from a D6 power-off needs the front button.
    Spec {
        code: 0x8D,
        label: "Audio mute",
        lg_name: Some("eMCCS_OPCODE_AUDIO_MUTE"),
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "LG's OnScreen Control for Windows lists 0x8d under two names, eMCCS_OPCODE_AUDIO_MUTE and eMCCS_OPCODE_AUDIO_TREBLE, so even LG's own names are ambiguous here; the monitor gives no value list and currently reads 0x02. LG's program reads 0x8D when it builds its status of the monitor, i.e. LG treats it as a live value, not a counter (that routine is not a periodic refresh; LG's program has none) - but it pairs no word with it, so this app shows the raw number only. Read-only until the meaning is proven.",
    },
    Spec {
        code: 0xC0,
        label: "Usage hours",
        lg_name: None,
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: C0 (Display usage time)' (MCCS standard, read only here).",
    },
    Spec {
        code: 0xC9,
        label: "Firmware level",
        lg_name: None,
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: C9 (Display firmware level)'. Read only: firmware updates are out of scope for this app.",
    },
    Spec {
        code: 0xAC,
        label: "Horizontal frequency",
        lg_name: None,
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: AC (Horizontal frequency)' - read-only status, used as a cross-check for the current mode.",
    },
    Spec {
        code: 0xAE,
        label: "Vertical frequency (refresh)",
        lg_name: None,
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: AE (Vertical frequency)'. Read-only; LG's OnScreen Control for Windows shows no refresh control either.",
    },
    Spec {
        code: 0x52,
        label: "Active control",
        lg_name: None,
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: 52 (Active control)' (MCCS: what the monitor's own OSD last changed).",
    },
    Spec {
        code: 0x02,
        label: "New control value",
        lg_name: None,
        panel: Panel::Advanced,
        kind: Kind::Raw,
        access: Access::Read,
        values: &[],
        menu_hint: None,
        evidence: "Capability 'Feature: 02'; ddcutil vcpinfo 02 = 'New control value' (the monitor signals that its own buttons changed something). Read only: writing it is a save action this app does not need.",
    },
];

/// Look up one code's spec.
pub fn spec(code: u8) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.code == code)
}

/// Codes the app reads, in one ddcutil call. FORBIDDEN_ALWAYS codes are not read either.
///
/// Three codes are NOT read, because this panel refuses every one of them (in a read-only
/// probe on 2026-12-18 each `getvcp` answered `ERR` in ~225 ms, and none is in this
/// panel's capability string), so their rows can never show and each would cost a
/// quarter of a second on every refresh. All three are in `NOT_POLLED`, the one "never
/// read" list:
/// * `0x2E` - no spec at all; listed so the rule is one list, not a missing row plus an
///   exception in a test.
/// * `0xF0` (heartbeat) and `0xAA` (auto-pivot) - the specs stay (their meaning is
///   documented evidence), but their `getvcp` never reaches the bus. LG's OnScreen
///   Control for Windows never reads either: `0xF0` is a heartbeat *write*, and `0xAA` is
///   only looked up in the capability list, with no bus traffic. A refused read tells the
///   user nothing a hidden row does not already, so it is not worth the cost.
///
/// `0xFD` (power lamp) is still read. Its spec's evidence records an `ERR` from an
/// earlier session, but the 2026-12-18 read-only probe did not measure it, so it is not
/// on the probe's refused list; whether it costs a fourth quarter-second per refresh is
/// still to be measured. Its row, like every row, shows only while the capability string
/// lists the code or the code answers a read; this monitor's capability string lists FD, so
/// there the row always shows. The self-test's `lgrefresh` step checks that
/// FORBIDDEN_ALWAYS codes, `NOT_POLLED` codes and duplicates stay off the list.
pub fn read_codes() -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for s in SPECS {
        if FORBIDDEN_ALWAYS.contains(&s.code) || NOT_POLLED.contains(&s.code) {
            continue;
        }
        out.push(s.code);
    }
    out
}
