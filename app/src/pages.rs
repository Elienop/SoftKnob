//! The tabs and rows of the window (the `impl App` half that draws them).
//!
//! Row shape: ONE row pitch for every row kind - 24 px label
//! line, 8 px, 32 px control/helper slot, 16 px to the next row = 80 px on the
//! grid. A slider sits 8 px under its own label and 16 px above the next one, so
//! it binds clearly to its label. Labels of the same row position line up across
//! the three columns because every row block ENDS with `advance_cursor_after_rect`.
//! `allocate_new_ui` on its own SETS the parent cursor to the child's bottom
//! (egui-0.31.1/src/ui.rs:1434-1436 → layout.rs:758-760), which is exactly what
//! makes rows drift when a block is not advanced explicitly; the constants below are what
//! gets drawn, not an intention.
//!
//! The value column: the number or word ends EXACTLY on the
//! column's right edge - the same vertical line as the dropdown's edge, and within 2 px of
//! where the slider's rail ends: the rail runs the column's width
//! less a 2 px inset that keeps the handle's own 1 px ring inside the column - in the
//! SAME typeface as the labels (Ubuntu-Light's digits are already equal width, so
//! nothing jitters while dragging; no monospace in these rows). When a
//! SLIDER row locks, its padlock sits in ONE fixed column: its right
//! edge is 8 px left of where a three-digit number would start, so the padlocks of
//! all locked sliders stand on one vertical line whatever the number's width, and the
//! number stays right-aligned on the column edge. A locked DROPDOWN row has no number,
//! so its padlock stands at the value's own edge. Nothing else moves and no
//! empty slot is kept when nothing is locked.
//!
//! Column rects are placed explicitly:
//! egui's `add_sized` centres its widget (`egui-0.31.1/src/ui.rs:1636`), so every
//! block uses `new_child` / `allocate_new_ui` + `UiBuilder::max_rect` and pays
//! back its height through `advance_cursor_after_rect`. The same holds
//! in reverse for the padlock: in a right-to-left
//! run `cursor().min.x` is `-INFINITY` (layout.rs:409-411), so the lock mark is
//! ALLOCATED (`allocate_exact_size`, ui.rs:1204) inside the run, not painted at a
//! cursor coordinate.

use std::path::Path;

use crate::codes::{self, Access, Kind, Panel, Spec};
use crate::profiles::{self, Profile};
use crate::ui::{card, palette, App, COL_GAP, COL_W, CONTENT_W};

/// One label/value line.
const LINE_H: f32 = 24.0;
/// Slider / dropdown / button height inside a column (one height per context:
/// 32 px for content rows, 24 px for bar and tab rows).
const CTRL_H: f32 = 32.0;
/// The gap from a label line to its OWN control (clearly smaller than
/// the gap to the next row).
const GAP: f32 = 8.0;
/// ONE row pitch for every row kind: label line + gap + control slot + bottom
/// padding = 72 px block, and egui adds its 8 px item spacing after it = 80 px
/// from row top to row top, on the grid. The block is advanced explicitly
/// (`advance_cursor_after_rect`), so these constants are what is drawn.
const ROW_BLOCK: f32 = LINE_H + GAP + CTRL_H + 8.0; // 72
const ROW_PITCH: f32 = ROW_BLOCK + 8.0; // 80
/// The right-hand zone of the label line: the value, and, when the row is locked, its
/// padlock (a slider's in the fixed padlock column, a dropdown's at the value's edge;
/// no reserved right slot).
const VALUE_ZONE: f32 = 150.0;
/// The padlock's width (its ink box) and its gap to the number: the digits' 8 px step.
const LOCK_W: f32 = 12.0;
const LOCK_GAP: f32 = 8.0;
/// A slider's rail runs the column's width less this much at each end.
/// egui centres the handle on the value and keeps its FILL inside the rail
/// (slider.rs:844-851), but the 2 px ring is drawn centred on the fill's edge, so at the
/// maximum the ring reaches 1 px past the rail's end. 2 px keeps that ring on the
/// column's edge (measured: handle at maximum ends on the column's last pixel) and is
/// the same for a free and a locked row.
const RAIL_INSET: f32 = 2.0;
/// Column heading height (13 px capitals + the 8 px below it).
const HEAD_H: f32 = 30.0;

/// Place a child UI at an exact rect with an explicit layout (the non-deprecated
/// form of `allocate_ui_at_rect`: `allocate_new_ui` + `UiBuilder::max_rect`), then
/// advance the parent cursor by EXACTLY that rect, whatever the child drew last
/// (the constants above must be what is drawn). A free function, so
/// the closure can capture `self` while `ui` is borrowed.
fn child_at<R>(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    layout: egui::Layout,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let inner = ui.allocate_new_ui(egui::UiBuilder::new().max_rect(rect).layout(layout), add);
    ui.advance_cursor_after_rect(rect);
    inner
}

impl App {
    // ------------------------------------------------------------- row states

    fn row_state(&self, spec: &Spec) -> RowState {
        if self.locked.contains_key(&spec.code) {
            return RowState::Locked;
        }
        let writable = spec.access == Access::Write
            && spec.code != 0x15
            && codes::check_write(spec.code).is_ok();
        match (self.shown(spec.code).is_some(), writable) {
            (true, true) => {
                if self.desired.contains_key(&spec.code) {
                    RowState::Applying
                } else {
                    RowState::Adjustable
                }
            }
            (true, false) => RowState::OnMonitor,
            (false, _) => RowState::Unknown,
        }
    }

    /// Why a read-only row is what it is. When the user has to
    /// use the monitor's own menu, name the row the menu actually shows (the words
    /// live in codes.rs `menu_hint`, from the monitor's menu structure).
    fn readonly_reason(&self, spec: &Spec) -> &'static str {
        if let Some(v) = self.shown(spec.code) {
            if codes::reads_as_not_available(spec.code, v) {
                // Named by codes.rs only when a menu path exists; the mode name is
                // added around this string by the caller.
                return "not available";
            }
        }
        if self.shown(spec.code).is_none() {
            if self.error_of(spec.code).is_some() {
                return "Not reported by this monitor.";
            }
            return "No reading yet.";
        }
        if spec.menu_hint.is_some() {
            return "on monitor";
        }
        "Change on the monitor."
    }

    // ------------------------------------------------------------ the column

    fn column_height(&self, specs: &[&'static Spec]) -> f32 {
        HEAD_H + ROW_PITCH * specs.len() as f32
    }

    /// The three fixed columns side by side, each under a small group heading
    /// (BASIC / COLOUR / GAME, mirroring LG's UltraGear screen settings -
    /// grouping only).
    fn columns_row(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>, groups: &[(&str, Panel)]) {
        let x0 = ui.cursor().min.x;
        let y0 = ui.cursor().min.y;
        let specs: Vec<Vec<&'static Spec>> = groups.iter().map(|(_, p)| self.specs(*p)).collect();
        let heights: Vec<f32> = specs.iter().map(|s| self.column_height(s)).collect();
        let tallest = heights.iter().cloned().fold(0.0_f32, f32::max);
        ui.allocate_space(egui::vec2(CONTENT_W, tallest));
        for (i, (heading, _)) in groups.iter().enumerate() {
            let cx = x0 + i as f32 * (COL_W + COL_GAP);
            let rect = egui::Rect::from_min_size(egui::pos2(cx, y0), egui::vec2(COL_W, heights[i]));
            child_at(
                ui,
                rect,
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    // Every 13 px capitals heading in the app
                    // goes through the one `heading_text` helper - same size,
                    // colour and +1 px tracking - so two "GAME" headings on one
                    // screen, or the same heading on two tabs, cannot look
                    // different. The words stay LG's own ("GAME MODE", not
                    // bare "GAME"): the right-hand column heading "GAME" already
                    // exists, and a second bare "GAME" for a different kind of
                    // list would read as one label twice.
                    ui.label(crate::ui::heading_text(*heading));
                    ui.add_space(8.0);
                    for spec in &specs[i] {
                        self.column_row(ui, hud, spec);
                    }
                },
            );
        }
    }

    fn column_row(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>, spec: &'static Spec) {
        let writable = spec.access == Access::Write && codes::check_write(spec.code).is_ok();
        match (spec.kind, writable) {
            (Kind::Slider, true) => self.row_slider(ui, hud, spec),
            (Kind::Choice, true) => self.row_choice(ui, hud, spec),
            _ => self.row_readonly(ui, hud, spec),
        }
    }

    /// The label line: label left; the value word right-aligned so its right edge
    /// lands exactly on the column's right edge (no reserved right slot, which would push
    /// every number inside). A locked row draws its padlock to the number's left: in
    /// the fixed padlock column for a slider, on the value's edge for a dropdown.
    /// The padlock's rect is COMPUTED from the value zone (a
    /// right-to-left cursor's `min.x` is `-INFINITY`, egui-0.31.1/src/layout.rs:409-411,
    /// which would put the padlock - and its screen-reader name with
    /// it - at an infinite x), so the drawing and the accessible name both ride on one
    /// finite rect.
    fn row_line1(
        &self,
        ui: &mut egui::Ui,
        hud: &mut Vec<String>,
        row: egui::Rect,
        spec: &Spec,
        state: &RowState,
        value: Option<&str>,
    ) {
        let y = row.min.y;
        let label_rect = egui::Rect::from_min_max(
            row.min,
            egui::pos2(row.min.x + COL_W - VALUE_ZONE, y + LINE_H),
        );
        child_at(
            ui,
            label_rect,
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(spec.label).size(16.0)).truncate(),
                );
            },
        );
        let zone = egui::Rect::from_min_max(
            egui::pos2(row.max.x - VALUE_ZONE, y),
            egui::pos2(row.max.x, y + LINE_H),
        );
        // Self-test evidence: the value zone of the row, and (below) the padlock
        // rect, both recorded so the `lockmark` step can prove the padlock is
        // FINITE and INSIDE this zone. Painting at -inf would pass any assertion
        // that never looks at the geometry.
        if *state == RowState::Locked {
            hud.push(format!(
                "valuezone {} {:.0},{:.0},{:.0},{:.0}",
                spec.label, zone.min.x, zone.min.y, zone.max.x, zone.max.y
            ));
        }
        // One right-to-left child for the value: the number sits on the column's edge.
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(zone)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        if let Some(text) = value {
            // The number is bright while the handle
            // is being dragged - the hand is on the control and the number is the one
            // thing being read - and grey only from the release until the monitor
            // answers ("sent, not yet confirmed"). A held drag is the gesture's
            // `dirty` flag; `desired` holds the number both during and after it.
            let dragging = self.gestures.get(&spec.code).is_some_and(|g| g.dirty);
            let grey = match state {
                RowState::Applying => !dragging,
                RowState::Unknown => true,
                _ => false,
            };
            hud.push(format!(
                "numbercolour {} {}",
                spec.label,
                if grey { "grey" } else { "bright" }
            ));
            let colour = if grey { palette::MUTED } else { palette::TEXT };
            // The SAME body face as the labels - no `.monospace()` in value
            // rows. Ubuntu-Light's digits are all 564/1000 em wide (measured in
            // `epaint_default_fonts-0.31.1/fonts/Ubuntu-Light.ttf`), so dragging a
            // number cannot jitter the line.
            child.add(egui::Label::new(egui::RichText::new(text).size(16.0).color(colour)));
        }
        if *state == RowState::Locked {
            // A SLIDER's padlock stands in a fixed column - its right
            // edge LOCK_GAP left of where a three-digit number begins - so every locked
            // slider row has its padlock on the same x whatever the number's width
            // (digits are equal width, so "100" is the widest a value gets). A locked
            // DROPDOWN has no number: its padlock ends on the value's own edge.
            // The rect is computed from the zone, so it is finite by construction (reading
            // a right-to-left cursor's `min.x` would give -infinity,
            // egui-0.31.1/src/layout.rs:409-411).
            let right = if spec.kind == Kind::Slider {
                let three_digits = ui.fonts(|f| {
                    f.layout_no_wrap("100".to_string(), egui::FontId::proportional(16.0), palette::TEXT)
                        .rect
                        .width()
                });
                zone.max.x - three_digits - LOCK_GAP
            } else {
                zone.max.x
            };
            let lock_rect = egui::Rect::from_min_size(
                egui::pos2(right - LOCK_W, y),
                egui::vec2(LOCK_W, LINE_H),
            );
            self.draw_lock(&mut child, hud, lock_rect, spec);
        }
        drop(child);
        // The label line keeps its exact height whatever the child drew.
        ui.advance_cursor_after_rect(egui::Rect::from_min_max(row.min, egui::pos2(row.max.x, y + LINE_H)));
    }

    /// The lock mark: a small padlock drawn with shapes, as tall as the digits beside it
    /// (ink 11.5 px from the shackle's top to the body's bottom, which
    /// is the 16 px digits' own height; the body's bottom sits on their baseline). Body
    /// 12 x 7, shackle a ring of radius 3.2 centred 1.5 px above the mark's centre. On the
    /// desktop this was built on, the \u{1F512} glyph rendered as a tiny "0" (what an emoji font
    /// answers is not dependable), so this app paints its own. The padlock's OWN rect
    /// is finite and inside the row's value zone, and it carries the
    /// screen-reader name (no hover text).
    fn draw_lock(&self, ui: &mut egui::Ui, hud: &mut Vec<String>, alloc: egui::Rect, spec: &Spec) {
        let center = alloc.center();
        // Self-test evidence: exactly where the mark was placed, this frame.
        hud.push(format!(
            "lockmark {} {:.0},{:.0},{:.0},{:.0}",
            spec.label, alloc.min.x, alloc.min.y, alloc.max.x, alloc.max.y
        ));
        let painter = ui.painter();
        let shackle = egui::epaint::CircleShape {
            center: center + egui::vec2(0.0, -1.5),
            radius: 3.2,
            fill: egui::Color32::TRANSPARENT,
            stroke: egui::Stroke::new(1.6_f32, palette::MUTED),
        };
        let body = egui::Rect::from_center_size(center + egui::vec2(0.0, 2.5), egui::vec2(12.0, 7.0));
        painter.add(shackle);
        painter.rect_filled(body, 1.5, palette::MUTED);
        let response = ui.interact(alloc, ui.id().with(("lockmark", spec.code)), egui::Sense::hover());
        // A bare hover rect is nameless to a screen reader; give it one.
        response.widget_info(|| {
            let mut w = egui::WidgetInfo::new(egui::WidgetType::Image);
            w.label = Some(format!("Locked by {}", self.mode_word()));
            w
        });
        // The padlock has NO hover text. The lock sentence shows once, in the status
        // line; a tooltip on the padlock repeated it and opened over the Red row of the
        // next column. The rect exists for the screen-reader name above, nothing else.
    }

    // ------------------------------------------------------------ slider rows

    fn row_slider(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>, spec: &'static Spec) {
        let code = spec.code;
        let state = self.row_state(spec);
        let shown = self.shown(code);
        let max = self.max_of(code);
        let x0 = ui.cursor().min.x;
        let y = ui.cursor().min.y;
        ui.allocate_space(egui::vec2(COL_W, ROW_BLOCK));
        let row = egui::Rect::from_min_size(egui::pos2(x0, y), egui::vec2(COL_W, ROW_BLOCK));

        let value_text = shown.map(|v| v.to_string());
        self.row_line1(ui, hud, row, spec, &state, value_text.as_deref());

        let ctl = egui::Rect::from_min_max(
            egui::pos2(x0, y + LINE_H + GAP),
            egui::pos2(x0 + COL_W, y + LINE_H + GAP + CTRL_H),
        );
        // ONE track rect for a free and a locked slider.
        let track = egui::Rect::from_min_max(
            egui::pos2(ctl.min.x + RAIL_INSET, ctl.min.y),
            egui::pos2(ctl.max.x - RAIL_INSET, ctl.max.y),
        );
        let interactive = matches!(state, RowState::Adjustable | RowState::Applying);
        // Per-channel tints; kept when locked (a locked R/G/B slider keeps its
        // channel tint).
        let channel_fill = match code {
            0x16 => Some(palette::RED),
            0x18 => Some(palette::GREEN),
            0x1A => Some(palette::BLUE),
            _ => None,
        };
        if interactive && shown.is_some() {
            let mut value = shown.unwrap_or(0) as f32;
            let before_change = shown; // the value as it stood when this frame began
            // The rail spans the column less `RAIL_INSET` at each
            // end, the same on a locked row (below), so locking a row moves nothing. Pulling
            // the track in 8 px to stop a 2 px handle overrun would move
            // every rail 8 px off its label and number; both halves of the invariant -
            // "the rail ends on the column's edges" and "the handle stays inside them" -
            // are met by 2 px (measured). The number is drawn
            // separately, right-aligned on the column edge.
            let slider = child_at(
                ui,
                track,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                        let saved = tint_slider_fill(ui, channel_fill);
                        // The slider spans the whole column: its desired width comes
                        // from spacing.slider_width (egui slider.rs:650). NOTE: the
                        // accessible name is set with `widget_info` rather than
                        // `Slider::text` - in egui 0.31.1 the text is also PAINTED
                        // next to the track even with `show_value(false)`
                        // (slider.rs:1006), which used to smear row labels over the
                        // neighbouring column.
                        ui.spacing_mut().slider_width = track.width();
                        // Focus/press must move no control's edges but
                        // the handle. The global `active.expansion` is 0 (apply_style);
                        // this slider's own ui is the only place the handle grows.
                        ui.style_mut().visuals.widgets.active.expansion = 2.0;
                        // egui moves a focused slider
                        // by one SCREEN POINT per arrow key (slider.rs:720-739; keys
                        // reach only the focused slider), so on a
                        // ~330 px track spanning 0-100 one press is ~0.3 and the app's
                        // whole-number round() gives the same number back, while
                        // `changed()` is still true - every press would write the unchanged
                        // value and the keys would never move it. `step_by(1.0)` makes a key
                        // step one unit (slider.rs:318, used at :727-728); the mouse drag
                        // and the track click are unchanged (pinned by
                        // the `gestures` self-test step).
                        let s = ui.add(
                            egui::Slider::new(&mut value, 0.0..=max as f32)
                                .step_by(1.0)
                                .show_value(false)
                                .trailing_fill(true),
                        );
                        s.widget_info(|| egui::WidgetInfo::slider(true, value as f64, spec.label));
                        if let Some(s0) = saved {
                            ui.visuals_mut().selection.bg_fill = s0;
                        }
                        s
                },
            )
            .inner;
            let v = value.round().clamp(0.0, max as f32) as u16;
            // Evidence: where this row's slider actually is, so the self-test can
            // feed real pointer events onto it through egui (not the gesture API). The
            // id lets the windowless `gestures` step confirm egui's Tab focus landed on
            // this slider before it presses the arrow keys. The SLIDER's own rect from
            // its response, not the column slot it sits in - a press 2 px outside the
            // slider would land only through egui's 5 px aim radius.
            hud.push(format!(
                "slider-rect {} {:.0},{:.0},{:.0},{:.0}",
                spec.label, slider.rect.min.x, slider.rect.min.y, slider.rect.max.x, slider.rect.max.y
            ));
            hud.push(format!("slider-id {} {}", spec.label, slider.id.value()));
            self.follow_slider_gesture(ui, &slider, code, v, before_change);
        } else if state == RowState::Locked {
            // A DISABLED egui slider still answers AccessKit
            // SetValue / Increment / Decrement without checking `enabled`
            // (egui-0.31.1/src/widgets/slider.rs:711-750, marked changed at :951-956),
            // and the AT-SPI adapter forwards Value.CurrentValue without a disabled
            // check. This branch is the safe one: it binds a throwaway `frozen` and
            // NEVER calls write()/drag_*() on this response - keep it that way. A
            // locked row must never be written, however its value is poked.
            let mut frozen = shown.unwrap_or(0) as f32;
            let upper = max.max(frozen as u16);
            let slider_resp = child_at(
                ui,
                track,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                        let saved = tint_slider_fill(ui, channel_fill);
                        ui.spacing_mut().slider_width = track.width();
                        let inner = ui
                            .add_enabled_ui(false, |ui| {
                                ui.add(
                                    egui::Slider::new(&mut frozen, 0.0..=upper as f32)
                                        .show_value(false),
                                )
                            })
                            .inner;
                        // The locked DROPDOWN says "locked by"; the
                        // slider must too.
                        let a11y = format!("{}, locked by {}", spec.label, self.mode_word());
                        inner.widget_info(|| {
                            egui::WidgetInfo::slider(false, frozen as f64, a11y.clone())
                        });
                        if let Some(s0) = saved {
                            ui.visuals_mut().selection.bg_fill = s0;
                        }
                        inner
                },
            )
            .inner;
            // The locked slider carries NO hover text. The lock
            // is stated once in the status line and once as an event in the bar, and a
            // tooltip that opens half a second after a refused drag's release (the pointer
            // rests on the control that just locked) would say it a third time over the next
            // row. (The padlock has no hover text either.)
            hud.push(format!(
                "slider-rect {} {:.0},{:.0},{:.0},{:.0}",
                spec.label,
                slider_resp.rect.min.x,
                slider_resp.rect.min.y,
                slider_resp.rect.max.x,
                slider_resp.rect.max.y
            ));
        } else {
            // Unknown / read-only slider: no control, helper words alone in the
            // control slot - never a "—" in front of them.
            let reason = self.readonly_reason(spec);
            child_at(
                ui,
                ctl,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(self.reason_text(spec, reason)).size(14.0).color(palette::MUTED),
                        )
                        .truncate(),
                    );
                },
            );
        }
        hud.push(format!("{} {}", spec.label, value_text.unwrap_or_default()));
        // The row pays back its exact block whatever the last child drew, so
        // row n lines up across BASIC, COLOUR and GAME and one pitch fits all.
        ui.advance_cursor_after_rect(row);
    }

    /// A free slider's frame, after it is drawn: what its response starts, previews, sends or cancels.
    fn follow_slider_gesture(
        &mut self,
        ui: &egui::Ui,
        slider: &egui::Response,
        code: u8,
        v: u16,
        before_change: Option<u16>,
    ) {
        // ONE GESTURE, ONE CHANGE, LG's own pattern (LG's OnScreen Control for Windows
        // sends nothing when a drag starts and the settled value when it ends). Nothing
        // reaches the monitor while a drag lasts; the number on screen follows the finger
        // through `drag_preview`; the gesture's single write leaves at `drag_stopped`.
        // A click on the track is the shortest such gesture (egui's slider
        // begins its drag at pointer-down, response.rs:329/:371), and a
        // keyboard step - a change with no drag behind it - is its own gesture
        // and goes out at once.
        // Escape during a drag cancels it - nothing is sent and the row shows the
        // monitor's number again. egui ends the drag itself on Escape (egui-0.31.1 src/
        // interaction.rs:137-141 clears `dragged` and `potential_drag_id`), so this
        // frame reports `drag_stopped()` (interaction.rs:223-224) and later pointer
        // moves no longer reach the slider (it senses drag only, slider.rs:653);
        // the app's own `cancel_open_drags` (ui.rs) drops the drag's preview and
        // gesture without sending, as a window close does.
        let escaped = slider.drag_stopped() && ui.input(|i| i.key_pressed(egui::Key::Escape));
        if escaped {
            self.cancel_open_drags();
            return;
        }
        if slider.drag_started() {
            self.drag_begin(code);
        }
        if slider.changed() {
            // On the release frame egui clears "dragged"
            // but may still report changed() while the pointer moves. That is
            // the END of the drag, not a fresh keyboard gesture: preview the
            // value here and let drag_end send it, judged against the number
            // from drag_begin.
            if slider.dragged() || slider.drag_started() || slider.drag_stopped() {
                self.drag_preview(code, v);
            } else if Some(v) != before_change {
                // egui marks a slider changed only when its value differs
                // (slider.rs:954-956), so a key press at the end of the range
                // already sends nothing. The comparison stays for the one input
                // that can change the f32 without changing the whole number: a
                // screen reader's SetValue with a fraction.
                self.write(code, v);
            }
        }
        if slider.drag_stopped() {
            self.drag_end(code);
        }
    }

    /// Turns the terse reasons into sentences for the user (the picture-mode name rides in
    /// where the monitor's own behaviour needs naming).
    fn reason_text(&self, spec: &Spec, reason: &'static str) -> String {
        match reason {
            "not available" => format!("Not available in {}.", self.mode_word()),
            // The wording avoids "On the monitor:", which sat 28 px under a value that can
            // itself be "On" ("VRR ... On" over "On the monitor: Game Adjust > VRR").
            // The longest path ("In the monitor's menu: Game Adjust › Black Stabilizer") fits
            // the 336 px column: 327 px at 14 px, measured.
            "on monitor" => format!("In the monitor\u{2019}s menu: {}", spec.menu_hint.unwrap_or("")),
            other => other.to_string(),
        }
    }

    // ------------------------------------------------------------ choice rows

    fn row_choice(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>, spec: &'static Spec) {
        let code = spec.code;
        let state = self.row_state(spec);
        let shown = self.shown(code);
        let word = shown.map(|v| self.value_word(code, v));
        let x0 = ui.cursor().min.x;
        let y = ui.cursor().min.y;
        ui.allocate_space(egui::vec2(COL_W, ROW_BLOCK));
        let row = egui::Rect::from_min_size(egui::pos2(x0, y), egui::vec2(COL_W, ROW_BLOCK));

        // A locked dropdown shows its VALUE in the dimmed dropdown, like every other
        // state: moving the word to the label line and leaving the dropdown visibly
        // EMPTY reads as a broken control, not a locked one. The label line carries only
        // the padlock, so the word still appears exactly once.
        self.row_line1(ui, hud, row, spec, &state, None);

        let ctl = egui::Rect::from_min_max(
            egui::pos2(x0, y + LINE_H + GAP),
            egui::pos2(x0 + COL_W, y + LINE_H + GAP + CTRL_H),
        );
        let mut action: Option<u16> = None;
        let options = self.options(spec);
        let selected = word.clone().unwrap_or_default();
        let enabled = matches!(state, RowState::Adjustable | RowState::Applying);
        // A LOCKED dropdown dims its box but not its value. egui's
        // one fade (`Ui::disable`, egui-0.31.1/src/ui.rs:521-525) tints every colour the
        // disabled ui paints - text included - so the combo is given an EMPTY selected text
        // and the value is painted below, on the row's own (undimmed) painter, at the
        // combo's own text spot (combo_box.rs: padding `button_padding.x` from the box's
        // left edge, centred on it). A locked slider's number is full strength (15.3:1);
        // this is the same.
        let locked = state == RowState::Locked;
        let combo = child_at(
            ui,
            ctl,
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                // A locked dropdown keeps its shape AND its word, dimmed by
                // egui's own single fade.
                ui.add_enabled_ui(enabled, |ui| {
                    ui.spacing_mut().interact_size.y = CTRL_H;
                    egui::ComboBox::from_id_salt(format!("choice-{code:02X}"))
                        .width(COL_W)
                        .selected_text(if locked { String::new() } else { selected.clone() })
                        .show_ui(ui, |ui| {
                            action = choice_list(ui, &options, shown);
                        })
                })
                .inner
            },
        )
        .inner;
        if locked && !selected.is_empty() {
            let font = egui::TextStyle::Button.resolve(ui.style());
            ui.painter().text(
                egui::pos2(
                    combo.response.rect.min.x + ui.spacing().button_padding.x,
                    combo.response.rect.center().y,
                ),
                egui::Align2::LEFT_CENTER,
                &selected,
                font,
                palette::TEXT,
            );
            hud.push(format!("lockedvalue {}", spec.label));
        }
        if state == RowState::Locked {
            // Name the disabled control for a screen reader too.
            combo.response.clone().widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::ComboBox,
                    false,
                    format!("{} locked by {}", spec.label, self.mode_word()),
                )
            });
            // No hover text on a locked dropdown either - the lock is
            // already stated by the status line and the bar.
        }
        hud.push(format!("{} {}", spec.label, word.unwrap_or_default()));
        if let Some(value) = action {
            if value != shown.unwrap_or(u16::MAX) {
                self.write(code, value);
            }
        }
        ui.advance_cursor_after_rect(row);
    }

    // --------------------------------------------------------- read-only rows

    fn row_readonly(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>, spec: &'static Spec) {
        let code = spec.code;
        let state = self.row_state(spec);
        let shown = self.shown(code);
        // A read-only Choice shows a word only when this app has a proven name for
        // the number (Gamma reads 0x0d, unpaired: nothing is shown, never a bare
        // mystery number and never a dash).
        let available = shown
            .filter(|v| !codes::reads_as_not_available(code, *v))
            .and_then(|v| match spec.kind {
                Kind::Choice => self.option_name(code, v),
                _ => Some(v.to_string()),
            });
        let x0 = ui.cursor().min.x;
        let y = ui.cursor().min.y;
        ui.allocate_space(egui::vec2(COL_W, ROW_BLOCK));
        let row = egui::Rect::from_min_size(egui::pos2(x0, y), egui::vec2(COL_W, ROW_BLOCK));
        // The value word: a proven name ("On") or a plain number, always in the
        // body face. Missing values
        // show nothing, not a dash.
        self.row_line1(ui, hud, row, spec, &state, available.as_deref());

        let reason = self.readonly_reason(spec);
        let helper = self.reason_text(spec, reason);
        let tip = if code == 0xFE {
            // The monitor dims Gamma in some modes too.
            Some("Some picture modes lock this in the monitor\u{2019}s menu as well.")
        } else {
            None
        };
        let help = egui::Rect::from_min_max(
            egui::pos2(x0, y + LINE_H + GAP),
            egui::pos2(x0 + COL_W, y + ROW_BLOCK),
        );
        // A read-only helper line sits at the TOP of the control slot,
        // so it is clearly nearer its own label (8 px below it) than the next row's
        // label, and the same distance on every tab. Vertically CENTRING it
        // in a taller slot would leave it equidistant between two labels (26-29 px each
        // way) and 3 px off the baseline of the control beside it.
        child_at(
            ui,
            help,
            egui::Layout::left_to_right(egui::Align::Min),
            |ui| {
                let label = ui.add(
                    egui::Label::new(egui::RichText::new(helper).size(14.0).color(palette::MUTED))
                        .truncate(),
                );
                if let Some(t) = tip {
                    label.on_hover_text(t);
                }
            },
        );
        hud.push(format!("{} {}", spec.label, available.unwrap_or_default()));
        ui.advance_cursor_after_rect(row);
    }
}

#[derive(PartialEq, Eq)]
enum RowState {
    Adjustable,
    Applying,
    Locked,
    OnMonitor,
    Unknown,
}

impl App {
    // ------------------------------------------------------------- the tabs

    pub(crate) fn page_monitor(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>) {
        self.columns_row(
            ui,
            hud,
            &[
                ("Basic", Panel::Basic),
                ("Colour", Panel::Colour),
                ("Game", Panel::Game),
            ],
        );
    }

    /// The "Sound & power" tab (`Page::Screen`): Volume and the screen's Turn off button,
    /// on the Monitor tab's column grid: AUDIO in the first column, POWER in
    /// the second, the third left free, so the page starts at the
    /// grid's left edge like every other tab instead of behind an empty column.
    /// POWER uses the same row shape as its neighbour - a label line
    /// ("Screen") with the button on the control line - so the Turn off button and
    /// the Volume slider share one control line.
    pub(crate) fn page_screen(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>) {
        let x0 = ui.cursor().min.x;
        let y0 = ui.cursor().min.y;
        let screen = self.specs(Panel::Screen);
        let audio: Vec<&'static Spec> =
            screen.iter().filter(|s| s.code == 0x62).copied().collect();
        let audio_h = HEAD_H + ROW_PITCH;
        // POWER: label line + control (32) + helper line, same grid as the others.
        let power_h = HEAD_H + LINE_H + GAP + CTRL_H + GAP + 16.0;
        let tallest = audio_h.max(power_h);
        ui.allocate_space(egui::vec2(CONTENT_W, tallest));

        // Audio (volume): the first column
        let rect = egui::Rect::from_min_size(egui::pos2(x0, y0), egui::vec2(COL_W, audio_h));
        child_at(
            ui,
            rect,
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.label(crate::ui::heading_text("AUDIO"));
                ui.add_space(8.0);
                for spec in &audio {
                    self.row_slider(ui, hud, spec);
                }
            },
        );

        // Power (screen off - `kscreen-doctor --dpms off`, never VCP D6): the second column
        let cx = x0 + COL_W + COL_GAP;
        let rect = egui::Rect::from_min_size(egui::pos2(cx, y0), egui::vec2(COL_W, power_h));
        let mut off = false;
        child_at(
            ui,
            rect,
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.label(crate::ui::heading_text("POWER"));
                ui.add_space(8.0);
                // The label line (24 px), then the button on the shared control
                // line, then the helper under it.
                let pline = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(COL_W, LINE_H));
                child_at(ui, pline, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new("Screen").size(16.0));
                });
                let ctl = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(COL_W, CTRL_H));
                if child_at(ui, ctl, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add_sized([140.0, CTRL_H], egui::Button::new("Turn off")).clicked()
                })
                .inner
                {
                    off = true;
                }
                let help = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(COL_W, 16.0));
                child_at(ui, help, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new("Any key or mouse movement wakes the screen.")
                            .size(14.0)
                            .color(palette::MUTED),
                    );
                });
            },
        );
        if off {
            self.engine.send(crate::engine::Job::DpmsOff);
        }
        hud.push("screen off".to_string());
    }

    pub(crate) fn page_profiles(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>) {
        ui.label(crate::ui::heading_text("SAVE CURRENT SETTINGS"));
        ui.add_space(8.0);
        self.profile_save_form(ui);
        hud.push(format!("profiles {}", self.profiles.profiles.len()));
        ui.add_space(24.0);

        ui.label(crate::ui::heading_text("PROFILES"));
        ui.add_space(8.0);
        if self.profiles.profiles.is_empty() {
            // The intro line already says what profiles are for;
            // the empty state says only that there are none yet and how to make one.
            ui.label(
                egui::RichText::new("No profiles yet. Name the current settings above and press Save.")
                .size(14.0)
                .color(palette::MUTED),
            );
        }
        let mut apply: Option<usize> = None;
        let mut remove: Option<usize> = None;
        for (i, p) in self.profiles.profiles.clone().iter().enumerate() {
            self.profile_list_row(ui, i, p, &mut apply, &mut remove);
        }
        if let Some(i) = remove {
            self.profiles.profiles.remove(i);
            match profiles::save_to(&self.profiles, &self.store_path.clone()) {
                Ok(_) => self.set_notice("Profile deleted."),
                Err(e) => self.set_notice(format!("Could not save your profiles: {e}")),
            }
        }
        if let Some(i) = apply {
            self.apply_profile(i);
        }
    }

    /// The Profiles page's form: the name field and Save (or Enter in the field).
    fn profile_save_form(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            // One border, not two. egui's
            // TextEdit draws its own frame (text_edit/builder.rs:452-458), so a
            // wrapper Frame would only double it. The hint gets an explicit muted
            // colour: `override_text_color` would otherwise make it as bright as
            // typed text (widget_text.rs:436-446).
            // The text sits on the field's centre line like the
            // "Save" beside it (with a symmetric margin and the
            // default top alignment it sits 1.5 px high: `TextEdit::vertical_align`).
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.profile_name)
                    .hint_text(egui::RichText::new("Profile name").color(palette::MUTED))
                    .min_size(egui::vec2(COL_W, CTRL_H))
                    .margin(egui::Margin::symmetric(8, 6))
                    .vertical_align(egui::Align::Center),
            );
            // Enter in the one-field form sends it, the stock
            // idiom: egui reports the moment as `lost_focus()` with Enter pressed.
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui
                .add_sized([88.0, CTRL_H], egui::Button::new("Save"))
                .clicked()
                || entered
            {
                let name = self.profile_name.trim().to_string();
                if name.is_empty() {
                    self.set_notice("Type a profile name first.");
                } else if self.profiles.profiles.iter().any(|p| p.name == name) {
                    // Overwriting an existing profile asks first.
                    self.confirm_overwrite = Some(name);
                } else {
                    self.save_profile_named(&name);
                }
            }
        });
    }

    /// One row of the Profiles list: the name, how many settings Apply would send, Apply and
    /// Delete (a click is noted in `apply` / `remove` and acted on after the list is drawn).
    fn profile_list_row(
        &self,
        ui: &mut egui::Ui,
        i: usize,
        p: &Profile,
        apply: &mut Option<usize>,
        remove: &mut Option<usize>,
    ) {
        let x0 = ui.cursor().min.x;
        let y = ui.cursor().min.y;
        ui.allocate_space(egui::vec2(CONTENT_W, CTRL_H));
        // A long name uses the free width of
        // its row before it is cut - a fixed 336 px name would leave ~500 px of empty row
        // between the cut and the actions. The name stops 320 px short of the row's
        // right edge, which is the widest the Delete/Apply/"N settings" block ever
        // reaches; the full text still shows on hover.
        let name_rect = egui::Rect::from_min_size(
            egui::pos2(x0, y),
            egui::vec2((CONTENT_W - 320.0).max(COL_W), CTRL_H),
        );
        child_at(
            ui,
            name_rect,
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                // Width-based truncation with a hover, not character count:
                // `Label::truncate()` cuts at the real
                // pixel edge (label.rs:71) and shows the full text on hover.
                ui.add(
                    egui::Label::new(egui::RichText::new(p.name.clone()).size(16.0))
                        .truncate(),
                );
            },
        );
        // The count is what Apply would send, by Apply's own rule
        // (`apply_profile`: a code that fits a byte, `codes::check_write`, and a value
        // the window offers) - not the number of entries in the file.
        let sendable = p
            .values
            .iter()
            .filter(|(code, value)| {
                u8::try_from(**code).is_ok_and(|c| {
                    codes::check_write(c).is_ok()
                        && codes::spec(c).is_none_or(|spec| self.profile_value_offered(spec, **value))
                })
            })
            .count();
        let actions = egui::Rect::from_min_max(
            egui::pos2(x0 + COL_W + COL_GAP, y),
            egui::pos2(x0 + CONTENT_W, y + CTRL_H),
        );
        child_at(
            ui,
            actions,
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if ui.add_sized([88.0, CTRL_H], egui::Button::new("Delete")).clicked() {
                    *remove = Some(i);
                }
                if ui.add_sized([88.0, CTRL_H], egui::Button::new("Apply")).clicked() {
                    *apply = Some(i);
                }
                ui.label(
                    egui::RichText::new(format!("{sendable} {}", if sendable == 1 { "setting" } else { "settings" }))
                        .size(14.0)
                        .color(palette::MUTED),
                );
            },
        );
        // Exact row pitch, like every other row kind.
        ui.advance_cursor_after_rect(egui::Rect::from_min_size(
            egui::pos2(x0, y),
            egui::vec2(CONTENT_W, CTRL_H),
        ));
    }

    /// Build and store one profile. The picture mode is never saved;
    /// values are clamped to what the panel reports.
    /// A value Apply would refuse is never stored - the
    /// one rule is Apply's own (`profile_value_offered`), and what it leaves out is
    /// named in the notice.
    pub(crate) fn save_profile_named(&mut self, name: &str) {
        let (values, left_out) = self.profile_values_to_save();
        if values.is_empty() {
            self.set_notice("There is nothing readable to save.");
            return;
        }
        match self.profiles.profiles.iter_mut().find(|p| p.name == name) {
            Some(existing) => existing.values = values,
            None => self.profiles.profiles.push(Profile {
                name: name.to_string(),
                values,
            }),
        }
        let path = self.store_path.clone();
        self.set_notice(match profiles::save_to(&self.profiles, &path) {
            Ok(_) if left_out.is_empty() => format!("Saved \u{2018}{name}\u{2019}."),
            Ok(_) => format!(
                "Saved \u{2018}{name}\u{2019}. Not offered by this window, so not saved: {}.",
                crate::ui::join_and(&left_out)
            ),
            Err(e) => format!("Could not save: {e}"),
        });
    }

    /// What Save stores for the codes read now (code -> value), and the labels of the values
    /// it leaves out because Apply would refuse them.
    fn profile_values_to_save(&self) -> (std::collections::BTreeMap<u16, u16>, Vec<String>) {
        let mut values: std::collections::BTreeMap<u16, u16> = std::collections::BTreeMap::new();
        let mut left_out: Vec<String> = Vec::new();
        for spec in codes::SPECS {
            if spec.code == 0x15 {
                continue;
            }
            if spec.access == Access::Write && codes::check_write(spec.code).is_ok() {
                if let Some(v) = self.shown(spec.code) {
                    let v = v.min(self.max_of(spec.code));
                    if self.profile_value_offered(spec, v) {
                        values.insert(u16::from(spec.code), v);
                    } else {
                        left_out.push(spec.label.to_string());
                    }
                }
            }
        }
        (values, left_out)
    }

    pub(crate) fn page_settings(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>) {
        ui.label(crate::ui::heading_text("STARTUP"));
        ui.add_space(8.0);
        // The box shows whether the login entry EXISTS,
        // read from the file itself every frame - not a stored copy of that fact, which
        // would go stale when the entry was removed by hand or by another copy of the app.
        // The entry names whatever path the program runs from.
        let entry_exists = self.autostart_path.exists();
        let mut autostart = entry_exists;
        let changed = setting_row(
            ui,
            "Start at login",
            "Starts hidden, in the tray, when you log in.",
            &mut autostart,
        );
        if changed {
            let path = self.autostart_path.clone();
            let (Ok(note) | Err(note)) = set_autostart(autostart, &path);
            self.set_notice(note);
        }
        // What the box was drawn with this frame (the `autostart` self-test step).
        hud.push(format!("autostart {entry_exists}"));
        ui.add_space(24.0);

        ui.label(crate::ui::heading_text("DIAGNOSTICS"));
        ui.add_space(8.0);
        let mut diagnostics = self.profiles.diagnostics;
        let changed = setting_row(
            ui,
            "Show diagnostics",
            "Adds the Diagnostics tab with the raw readouts and this app\u{2019}s engine log.",
            &mut diagnostics,
        );
        if changed {
            self.profiles.diagnostics = diagnostics;
            let sp = self.store_path.clone();
            let _ = profiles::save_to(&self.profiles, &sp);
        }
        ui.add_space(24.0);

        ui.label(crate::ui::heading_text("SYSTEM TRAY"));
        ui.add_space(8.0);
        ui.label(egui::RichText::new(self.tray_note.clone()).size(14.0));
        hud.push(self.tray_note.clone());
        ui.add_space(24.0);

        ui.label(crate::ui::heading_text("ABOUT"));
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(format!(
                // No " - " used as a separator - it can be read as a minus
                // sign. Two plain sentences instead.
                "{title} {version}. Controls one LG monitor through ddcutil.",
                title = crate::ui::APP_TITLE,
                version = env!("CARGO_PKG_VERSION")
            ))
            .size(14.0),
        );
        ui.label(
            egui::RichText::new(
                "Not included on purpose: splitting the screen into zones (KDE already does that) and anything that updates the monitor\u{2019}s own software.",
            )
            .size(14.0)
            .color(palette::MUTED),
        );
        ui.label(
            egui::RichText::new(
                "Values are read when the window opens or gains focus, and again after each change.",
            )
            .size(14.0)
            .color(palette::MUTED),
        );
    }

    /// The part of the Diagnostics page that stays in place while
    /// the rows scroll - the engine line and the column headings. `page_body` draws it
    /// under the tab row and the intro line, OUTSIDE the scroll area.
    pub(crate) fn advanced_header(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>) {
        let status = self.status_line();
        ui.label(
            egui::RichText::new(format!("engine: {status}"))
                .size(13.0)
                .color(palette::MUTED),
        );
        ui.add_space(8.0);
        let y = ui.cursor().min.y;
        let [c_code, c_name, c_now, c_cap, c_raw] = adv_cols(ui, y);
        ui.allocate_space(egui::vec2(CONTENT_W, 36.0));
        // The table's column names are 13 px capitals too, so they
        // use the same heading helper (tracked) as every other heading.
        cell_heading(ui, c_code, "CODE");
        cell_heading(ui, c_name, "MEANING (THIS APP)");
        cell_heading(ui, c_now, "NOW");
        cell_heading(ui, c_cap, "MONITOR\u{2019}S NAME");
        cell_heading(ui, c_raw, "RAW ANSWER");
        // A 1 px rule in the app's border colour under the headings,
        // so the half row that scrolls under them reads as cut on purpose. Painted on the
        // header's own bottom edge: nothing is laid out, so no row moves.
        let rule_y = y + 36.0 - 0.5;
        let x0 = c_code.min.x;
        ui.painter().hline(
            x0..=x0 + CONTENT_W,
            rule_y,
            egui::Stroke::new(1.0_f32, palette::BORDER),
        );
        hud.push(format!("diagnostics-header {:.0}", y));
    }

    /// The Diagnostics rows and cards: the scrolling part (the header is above, fixed).
    pub(crate) fn page_advanced(&mut self, ui: &mut egui::Ui, hud: &mut Vec<String>) {
        // The diagnostics view: this is the only place raw numbers and the engine log
        // appear. Fixed columns: the Code
        // column says 0x..; "Meaning" shows THIS app's words (LG's enum names, capitals
        // and all, move to the hover); "Now" names the value where this app knows a
        // name. Width-based truncation everywhere.
        for spec in codes::SPECS {
            if codes::FORBIDDEN_ALWAYS.contains(&spec.code) || !self.visible(spec.code) {
                continue;
            }
            self.diagnostics_table_row(ui, hud, spec);
        }
        ui.add_space(16.0);
        // The bit-mask list registers, decoded with the table rule of LG's OnScreen
        // Control for Windows (four 16-entry tables and a hard-coded branch for code 0xF4).
        // MEASURED on this panel on 2026-12-17 at 20:15 (see the card
        // text): the mask is the CURRENT reply field and these decoded numbers
        // do NOT match the mode list the monitor's own menu shows - meaning
        // unknown. The registers mark, dim and gate nothing anywhere in the app;
        // they are a readout, and this app never writes these codes.
        let lists: Vec<String> = codes::SPECS
            .iter()
            .filter(|s| codes::is_bitmask_list(s.code) && self.visible(s.code))
            .filter_map(|s| {
                let opts = decoded_options(s.code, self.values.get(&s.code))?;
                Some(format!("{:02X}  {}\n    options: {opts}", s.code, s.label))
            })
            .collect();
        if !lists.is_empty() {
            // No " - " as a sentence separator anywhere (it can be read as a
            // minus sign) - plain sentences instead.
            card(
                ui,
                "Option lists (bit masks, decoded the way the original does). These registers \
                 were measured on this panel on 2026-12-17 at 20:15. The option numbers below \
                 do not match the picture modes the menu actually lists. Their meaning is \
                 unknown, and this app never writes these codes:",
            );
            for line in &lists {
                ui.label(egui::RichText::new(line).size(14.0).color(palette::TEXT));
            }
            ui.label(
                egui::RichText::new(
                    "Raw answers for 0x15 0x45 0x4D 0x4E 0x4F 0xF4 are in the table above; \
                     the panel puts its list mask in the CURRENT field and answers xff xff as \
                     the maximum (a placeholder, never a mask).",
                )
                .size(13.0)
                .color(palette::MUTED),
            );
            ui.add_space(8.0);
        }
        for line in self.engine_log().clone().iter() {
            ui.label(
                egui::RichText::new(line)
                    .size(13.0)
                    .monospace()
                    .color(palette::MUTED),
            );
        }
        ui.add_space(8.0);
        card(
            ui,
            "Codes 04, 05, 06, 08 and 0A (resets), D6 (power) and E4-EB (calibration, gamma LUT, colour matrix, test patterns) are never read and never written by this app, not even here. Hover a raw answer to see what this app does with that code.",
        );
        // There is deliberately no "This table scrolls; there is more below." line: it
        // would sit at the very end of the page, visible only after you had scrolled to
        // where it had become false, and at every height the table ends on a whole row
        // with no cue at all. The solid scrollbar (page_body) shows overflow before you
        // scroll - that is the cue.
        ui.add_space(16.0);
    }

    /// One row of the Diagnostics table: the code, this app's meaning, the value now, the
    /// monitor's own name for the code and its raw answer.
    fn diagnostics_table_row(&self, ui: &mut egui::Ui, hud: &mut Vec<String>, spec: &Spec) {
        let named_now = match self.shown(spec.code) {
            // Option codes read as a name plus their hex ("Calibration 2
            // · 0x13", "User 1 · 0x0B"), plain numbers as themselves. No bare hex
            // sitting next to bare decimals.
            Some(v) if spec.kind == Kind::Choice => match self.option_name(spec.code, v) {
                Some(name) => format!("{name} \u{00b7} 0x{v:02X}"),
                None => format!("0x{v:02X}"),
            },
            Some(_) if codes::is_bitmask_list(spec.code) => {
                decoded_count(spec.code, self.values.get(&spec.code))
            }
            Some(v) => v.to_string(),
            None => String::new(),
        };
        hud.push(format!("{:02X} {}", spec.code, named_now));
        let y = ui.cursor().min.y;
        let [c_code, c_name, c_now, c_cap, c_raw] = adv_cols(ui, y);
        ui.allocate_space(egui::vec2(CONTENT_W, 36.0));
        cell_left(ui, c_code, &format!("0x{:02X}", spec.code), 14.0, palette::MUTED, true);
        let name_resp = cell_left(ui, c_name, spec.label, 14.0, palette::TEXT, false);
        if let Some(lg) = spec.lg_name {
            name_resp.on_hover_text(format!("LG\u{2019}s name: {lg}"));
        }
        cell_left(ui, c_now, &named_now, 14.0, palette::TEXT, false);
        let cap_name = self
            .caps
            .get(&spec.code)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        cell_left(ui, c_cap, &cap_name, 14.0, palette::MUTED, false);
        let raw = self
            .values
            .get(&spec.code)
            .map(|r2| r2.raw.clone())
            .unwrap_or_default();
        let resp = cell_left(ui, c_raw, &raw, 13.0, palette::MUTED, true);
        // The raw cell's hover says, in one short sentence, what this app does with the
        // code and nothing else.
        resp.on_hover_text(short_note(spec));
    }
}

// ---------------------------------------------------------------- helpers

/// A slider row's channel tint (Red, Green, Blue rows) put on this ui's fill; the fill it replaced, to restore after the slider is drawn.
fn tint_slider_fill(ui: &mut egui::Ui, channel_fill: Option<egui::Color32>) -> Option<egui::Color32> {
    if channel_fill.is_some() {
        let s = ui.visuals().selection.bg_fill;
        if let Some(f) = channel_fill {
            ui.visuals_mut().selection.bg_fill = f;
        }
        Some(s)
    } else {
        None
    }
}

/// An open dropdown's list: one line per option, the shown one selected; the option clicked this frame, if any.
fn choice_list(ui: &mut egui::Ui, options: &[(u16, String)], shown: Option<u16>) -> Option<u16> {
    let mut action: Option<u16> = None;
    if options.is_empty() {
        ui.label("This monitor does not name the choices for this setting.");
    }
    for (value, name) in options {
        if ui.selectable_label(shown == Some(*value), name).clicked() {
            action = Some(*value);
        }
    }
    action
}

/// The five Diagnostics columns at row height `y` (x from the ui's cursor).
fn adv_cols(ui: &mut egui::Ui, y: f32) -> [egui::Rect; 5] {
    let x0 = ui.cursor().min.x;
    let at = |a: f32, b: f32| {
        egui::Rect::from_min_max(egui::pos2(x0 + a, y), egui::pos2(x0 + b, y + 36.0))
    };
    // The list-register labels ("List register 4D (meaning
    // unknown)") are the longest MEANING cells; a 232 px column truncated them.
    [at(0.0, 60.0), at(68.0, 316.0), at(330.0, 486.0), at(494.0, 706.0), at(714.0, CONTENT_W)]
}

fn cell_left(ui: &mut egui::Ui, r: egui::Rect, text: &str, size: f32, colour: egui::Color32, mono: bool) -> egui::Response {
    ui.allocate_new_ui(
        egui::UiBuilder::new()
            .max_rect(r)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            let mut rt = egui::RichText::new(text).size(size).color(colour);
            if mono {
                rt = rt.monospace();
            }
            ui.add(egui::Label::new(rt).truncate())
        },
    )
    .inner
}

fn cell_heading(ui: &mut egui::Ui, r: egui::Rect, text: &str) {
    ui.allocate_new_ui(
        egui::UiBuilder::new()
            .max_rect(r)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.add(egui::Label::new(crate::ui::heading_text(text)).truncate());
        },
    );
}


/// A one-sentence note for a Diagnostics row. No " - " as a
/// separator, no jargon: it says what this app does with the code.
fn short_note(spec: &Spec) -> String {
    let verb = if spec.code == 0x15 {
        "This is how the eleven picture modes in the left list are switched."
    } else if spec.access == Access::Write && codes::check_write(spec.code).is_ok() {
        "This app can change this setting."
    } else if codes::is_bitmask_list(spec.code) {
        "A status readout, decoded the way the original does. This app never changes it."
    } else {
        "Shown for information. This app never changes it."
    };
    // The hover sits on the row's own cells, so the sentence alone
    // is enough - prefixing the label ("Brightness This app can change it.") would join
    // label and sentence with a space.
    verb.to_string()
}

/// The option numbers a bit-mask list register answers, decoded by this app's version
/// of the table rule in LG's OnScreen Control for Windows.
/// `None` when the code is not a list register or the monitor gave no value.
fn decoded_options(code: u8, r: Option<&crate::ddcutil::Reading>) -> Option<String> {
    let rd = r?;
    // (Measured 2026-12-17 at 20:15.) The list mask is the CURRENT field; the maximum is
    // the monitor's 0xFFFF placeholder and is never read as a mask.
    let mask = codes::bitmask_current(rd.current)?;
    let opts = codes::bitmask_options(code, mask)?;
    (!opts.is_empty()).then(|| {
        opts.iter()
            .map(|o| format!("{o:02X}"))
            .collect::<Vec<_>>()
            .join(" ")
    })
}

/// The "Now" column text for a list register: the option count, not a fake
/// scalar, and an honest word for the empty case (a current of 0 is an
/// EMPTY list, `0x45` answers exactly that; a blank cell would read as "not
/// read").
fn decoded_count(code: u8, r: Option<&crate::ddcutil::Reading>) -> String {
    let mask = match r.and_then(|rd| codes::bitmask_current(rd.current)) {
        Some(m) => m,
        None => return String::new(),
    };
    match codes::bitmask_options(code, mask) {
        Some(opts) if opts.is_empty() => "empty".to_string(),
        Some(opts) if opts.len() == 1 => "1 option".to_string(),
        Some(opts) => format!("{} options", opts.len()),
        None => String::new(),
    }
}

/// A settings row a user can hit: the switch sits right next to its title, the
/// title is part of the click target and the accessible name (egui's Checkbox allocates
/// one rect over box + label, and the label text is what screen readers announce,
/// checkbox.rs). Box and gap on the app's own scale - an 18 px box, 8 px gap, and the
/// description indented to the text, all on the 8 px grid.
fn setting_row(ui: &mut egui::Ui, title: &str, desc: &str, value: &mut bool) -> bool {
    let x0 = ui.cursor().min.x;
    let y = ui.cursor().min.y;
    let line = egui::Rect::from_min_size(egui::pos2(x0, y), egui::vec2(CONTENT_W, 24.0));
    let changed = child_at(
        ui,
        line,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().icon_width = 18.0;
            ui.spacing_mut().icon_spacing = 8.0;
            // A 6 px corner on an 18 px box leaves 6 px of
            // straight edge a side and reads as a radio button. 4 px on this box only,
            // in the box's own ui (`Checkbox` reads the state's `corner_radius`).
            let box_corner = egui::CornerRadius::same(4);
            let w = &mut ui.visuals_mut().widgets;
            w.inactive.corner_radius = box_corner;
            w.hovered.corner_radius = box_corner;
            w.active.corner_radius = box_corner;
            ui.add(egui::Checkbox::new(
                value,
                egui::RichText::new(title).size(16.0),
            ))
            .changed()
        },
    )
    .inner;
    // The description starts at the TITLE's ink edge: 18 px box +
    // 8 px gap = 26 px. Rounding that to "24 on the grid" would put the description
    // 2 px LEFT of the title - alignment beats the grid at
    // an edge; the grid is for spacing.
    // The description hangs from the SAME place a Monitor row's
    // helper does - the top of a rect 8 px under the label line - so the title-to-
    // description distance is the Monitor tab's 14 px (centring the text in a 20 px box
    // would make it 16).
    let help = egui::Rect::from_min_size(egui::pos2(x0 + 26.0, line.max.y + 8.0), egui::vec2(CONTENT_W - 26.0, 20.0));
    child_at(
        ui,
        help,
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            ui.label(egui::RichText::new(desc).size(14.0).color(palette::MUTED));
        },
    );
    changed
}

/// Write or remove the login autostart entry at the path the App was given.
/// Starts hidden.
/// The entry is never WRITTEN when it would point at a file
/// that doesn't exist - after a rebuild `current_exe()` answers "<path>
/// (deleted)" (measured) - and the user is told what to do
/// instead. (This is not a guarantee: an entry written BEFORE a rebuild still breaks
/// after `cargo clean`; a fixed install path is the real answer.)
pub(crate) fn set_autostart(enable: bool, path: &Path) -> Result<String, String> {
    if !enable {
        if path.exists() {
            std::fs::remove_file(path).map_err(|e| format!("Could not remove the login entry: {e}"))?;
        }
        return Ok("Removed from the login autostart.".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if exe.to_string_lossy().ends_with(" (deleted)") {
        // The kernel appends this suffix to /proc/self/exe, which `current_exe()` reads,
        // when the running file was replaced since launch (proc_pid_exe(5); measured with
        // rustc 1.100.1). A
        // MOVED binary is reported at its new, existing path and accepted (also
        // measured), so the words here say "rebuilt or deleted", not "moved".
        return Err(
            "This copy of the app is not the file on disk any more (it was rebuilt or deleted \
             since it started). Quit and start the app again, then tick this again."
                .into(),
        );
    }
    let exec = desktop_exec(&exe)?;
    let body = format!(
        "[Desktop Entry]\nType=Application\nName=SoftKnob\nComment=LG monitor controls\nExec={exec}\nX-KDE-autostart-phase=2\n"
    );
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // Through `<entry>.tmp` and a rename, the way profiles.json
    // is saved (profiles.rs `save_to`). rename(2) replaces the old entry atomically, so a Quit or
    // a crash in the middle leaves the old entry or the new one, never a half-written one (no
    // fsync, as for profiles.json). A `.tmp` left by a process that ended between the two calls
    // is overwritten by the next tick; its name does not end in `.desktop`.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, body).map_err(|e| format!("Could not write the login entry: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("Could not write the login entry: {e}"))?;
    Ok(format!("Added to the login autostart ({}).", path.display()))
}

/// The `Exec` value, quoted the way the Desktop Entry spec asks and the way systemd's XDG
/// autostart generator, which builds Plasma's autostart units, reads it. Escaping every
/// character is wrong: measured against systemd 262's `systemd-xdg-autostart-generator`,
/// a `\s` is undone BEFORE
/// arguments are split, so a path with a space splits and the generator runs
/// whatever sits at the path before the space; `\$`, `` \` `` and `\%` drop the
/// whole entry while the app still says "added". The spec form - the path in
/// double quotes with `"`, backtick, `$` and `\` escaped inside, then every
/// backslash doubled for the string level, and `\n`, `\t`, `\r` escaped the same
/// way - is what this writes.
///
/// The escapes keep the generated file well-formed, but the unit loader
/// (`systemd-analyze verify`) still rejects `"` `'` backtick `$` tab newline and CR in
/// the executable path with "Executable path contains special characters ... Unit
/// configuration has fatal error, unit will not be started": the escapes move the
/// failure from "a cut-off path starts" to "nothing starts" - better, but it is NOT true
/// that "the right file runs" for those characters. Measured to run this exact file:
/// plain paths, spaces, and non-ASCII letters (`Café — apps`). `\` and `%` still spell
/// a DIFFERENT path. Refusing every character the loader rejects would be stricter; a
/// fixed install path avoids the question. A path made of ordinary characters has none
/// of these (measured: the unit verifies clean).
pub(crate) fn desktop_exec(exe: &Path) -> Result<String, String> {
    let exe = exe
        .to_str()
        .ok_or("The app's file path cannot be read. Restart the app and try again.")?;
    let mut q = String::from("\"");
    for c in exe.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            q.push('\\');
        }
        q.push(c);
    }
    q.push('"');
    let quoted = q.replace('\\', "\\\\");
    // The spec's control-character escapes, as the generator reads them.
    let quoted = quoted
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace('\r', "\\r");
    Ok(format!("{quoted} --hidden"))
}
