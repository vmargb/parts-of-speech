use eframe::egui::{
    self, Color32, FontId, Pos2, Rect, RichText, Rounding, Sense, Stroke, Vec2,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use crate::state::{AppState, PlaybackState, Command};
use crate::audio_output::NO_SEGMENT;
use crate::{compute_waveform_peaks, RecorderApp};
use crate::themes::{ThemeKind, palette_for};


// Coarse UI state used by the transport, minimal mode and keyboard handling.
// "cueing" = a take has been started but its pre-roll cue is still playing, so
// nothing is being captured yet (AppState is already Recording at that point).
fn state_label(rec: &crate::state::RecorderState) -> &'static str {
    match &rec.state {
        AppState::Idle                          => "idle",
        AppState::Recording if rec.pre_rolling => "cueing",
        AppState::Recording                     => "recording",
        AppState::Reviewing                     => "reviewing",
    }
}

// Settings checkbox in the same style as the existing "auto-play" toggle.
// Returns true when it was clicked this frame.
fn settings_checkbox(ui: &mut egui::Ui, p: &crate::themes::Palette, on: bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(Vec2::new(14.0, 14.0), Sense::click());
    ui.painter().rect(r, Rounding::same(3.0),
        if on { Color32::from_rgba_unmultiplied(p.play.r(), p.play.g(), p.play.b(), 60) }
        else { p.surf3 },
        Stroke::new(1.0_f32, if on { p.play } else { p.bordbr }));
    if on {
        let c = r.center();
        ui.painter().line_segment(
            [Pos2::new(c.x - 3.5, c.y), Pos2::new(c.x - 1.0, c.y + 3.0)],
            Stroke::new(1.5_f32, p.play));
        ui.painter().line_segment(
            [Pos2::new(c.x - 1.0, c.y + 3.0), Pos2::new(c.x + 4.0, c.y - 2.5)],
            Stroke::new(1.5_f32, p.play));
    }
    resp.clicked()
}


// -- eframe::App ---------------------------------------------------------------
impl eframe::App for RecorderApp {
    // the window is closing: let the background saver finish first
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.finish_saving();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Capture wall time once per frame so sub-widgets can read it without
        // calling ctx.input() while holding any locks (deadlock prevention).
        // This must happen before any lock is taken this frame.
        self.frame_time = ctx.input(|i| i.time);

        // window close button / Alt+F4 / Cmd+Q, ask first if work would be lost
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested && !self.allow_close {
            if self.close_needs_confirm() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.show_close_confirm = true;
            } else {
                self.flush_script_to_project(); // nothing to ask, but don't lose script edits
            }
        }

        {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            let is_playing_now = rec.playback_state == PlaybackState::Playing;
            if matches!(rec.state, AppState::Recording) || is_playing_now {
                ctx.request_repaint_after(std::time::Duration::from_millis(33));
            }
            // Detect the Idle→Playing edge and stamp the wall-clock start time.
            // Lock is dropped before any further ctx calls to avoid deadlocks.
            if is_playing_now && !self.prev_is_playing {
                self.playback_wall_start = self.frame_time;
            }
            self.prev_is_playing = is_playing_now;
        }

        // Drain a pending seek now that the audio thread has gone Idle.
        // We must not hold the recorder lock while calling play_segment_from.
        if let Some((seg_idx, offset)) = self.pending_seek.take() {
            let is_idle_now = {
                let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
                rec.playback_state == PlaybackState::Idle
            };
            if is_idle_now {
                self.playback_display_offset = offset;
                self.play_segment_from(seg_idx, offset, None);
                ctx.request_repaint_after(std::time::Duration::from_millis(33));
            } else {
                // Still stopping put it back and wait one more frame
                self.pending_seek = Some((seg_idx, offset));
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }
        }
        // keep palette in sync with current theme (struct copy each frame)
        self.palette = palette_for(&self.theme);
        self.apply_theme(ctx);

        // persist theme/settings changes
        if !ctx.input(|i| i.pointer.any_down()) {
            self.save_config_if_changed();
        }
        // Refresh waveform peak caches before any drawing.
        // Uses try_lock internally safe to call here with no locks held.
        self.update_waveform_caches();
        self.handle_keyboard(ctx);
        self.script_tick(ctx);
        self.draw_script_panel(ctx); // SidePanel: must be added before the CentralPanel

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(self.palette.bg))
            .show(ctx, |ui| {
                let avail = ui.available_width();
                
                // safely max out at 960px on wide screens.
                let max_width = 960.0;
                let side_pad = ((avail - max_width) / 2.0).max(16.0);
                egui::Frame::none()
                    .inner_margin(egui::Margin { left: side_pad, right: side_pad + 55.0, top: 24.0, bottom: 20.0 })
                    .show(ui, |ui| {
                        // all elements share the exact same width bounds intrinsically.
                        self.draw_header(ui, ctx);
                        ui.add_space(18.0);
                        if self.minimal_mode {
                            self.draw_minimal_mode(ui, ctx);
                        } else { // advanced layout
                            self.draw_transport_card(ui, ctx);
                            ui.add_space(16.0);
                            self.draw_segment_list(ui, ctx);
                            ui.add_space(14.0);
                            self.draw_footer(ui, ctx);
                        }
                    });
                if self.show_keybindings {
                    self.draw_keybindings_overlay(ctx);
                }
                if self.show_settings {
                    self.draw_settings_overlay(ctx);
                }
                if self.show_close_confirm {
                    self.draw_close_confirm(ctx);
                }
            });
    }
}

// SeekKind is returned by draw_segment_row to signal what playback to trigger
// Kept in gui.rs because it is purely a GUI-internal signalling type
// draw_segment_row passes one of these back to draw_segment_list (which owns
// the mutable borrow of self) so that playback is started *after* the
// ScrollArea has released its borrow.
//
//  EdgePreview(bool)  play trim_preview_secs from the start (true) or
//                      end (false) of the segment, fired automatically
//                      right after a trim so the user can hear the edit.
//  SeekTo(f32)        play from `offset_secs` to the end of the segment,
//                      fired when the user clicks or releases a drag on
//                      the seek bar.
#[derive(Clone, Copy)]
pub enum SeekKind {
    EdgePreview(bool), // true = from start, false = from end
    SeekTo(f32),       // offset in seconds from the start of the segment
}

// -- Helpers -------------------------------------------------------------------
// shorten `s` to at most `max_chars` characters, ending in an ellipsis if it was cut
fn ellipsize(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars { return s.to_string(); }
    if max_chars == 0 { return String::new(); }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    Color32::from_rgba_unmultiplied(
        (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t) as u8,
        (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t) as u8,
        (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t) as u8,
        255,
    )
}

// Slightly tint a color toward white for hover states
fn lighten(c: Color32, amt: u8) -> Color32 {
    Color32::from_rgb(
        c.r().saturating_add(amt),
        c.g().saturating_add(amt),
        c.b().saturating_add(amt),
    )
}

// Slightly tint a color toward black
fn darken(c: Color32, amt: u8) -> Color32 {
    Color32::from_rgb(
        c.r().saturating_sub(amt),
        c.g().saturating_sub(amt),
        c.b().saturating_sub(amt),
    )
}

// Produce a ghosted/inactive color that works on both dark and light backgrounds.
// On dark backgrounds (sum < 384) we lighten; on light backgrounds we darken.
// This prevents inactive header buttons from becoming invisible white-on-white.
fn ghost_inactive(bg: Color32, amt: u8) -> Color32 {
    let lum = bg.r() as u16 + bg.g() as u16 + bg.b() as u16;
    if lum > 384 { darken(bg, amt) } else { lighten(bg, amt) }
}


// -- RecorderApp impl ----------------------------------------------------------
impl RecorderApp {
    fn apply_theme(&self, ctx: &egui::Context) {
        let p = &self.palette;

        // detect if in a light theme by checking background brightness
        // If R+G+B > 384 (approx midpoint of 0-765), treat it as light
        let is_light = (p.bg.r() as u16 + p.bg.g() as u16 + p.bg.b() as u16) > 384;
        // start with a fresh base visual state matching the themes brightness then adjsut
        let mut v = if is_light {
            egui::Visuals::light()
        } else {
            egui::Visuals::dark()
        };
        // base assignments
        v.panel_fill = p.bg;
        v.window_fill = p.surf;
        v.extreme_bg_color = p.surf2;

        if is_light {
            v.widgets.noninteractive.bg_fill = p.surf3; 
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
        } else {
            v.widgets.noninteractive.bg_fill = p.surf2;
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.dim);
        }

        // consistent for both themes
        v.widgets.inactive.bg_fill = p.surf2;
        v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);

        v.widgets.hovered.bg_fill = p.surf3;
        v.widgets.hovered.fg_stroke = Stroke::new(1.5_f32, p.text);

        v.widgets.active.bg_fill = p.surf3;
        v.widgets.active.fg_stroke = Stroke::new(2.0_f32, p.text);

        v.selection.bg_fill = Color32::from_rgba_unmultiplied(
            p.play.r(), p.play.g(), p.play.b(), 40);

        v.override_text_color = Some(p.text);

        ctx.set_visuals(v);
    }

    // -- Header ----------------------------------------------------------------
    fn draw_header(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        let (text, dim, rec, amber, mono, border, _blue) = {
            let p = &self.palette;
            (p.text, p.dim, p.rec, p.amber, p.mono, p.border, p.blue)
        }; // borrow dropped here

        ui.horizontal(|ui| {
            ui.label(RichText::new("PARTS").font(FontId::monospace(14.0)).color(text).strong());
            ui.add_space(3.0);
            ui.label(RichText::new("OF").font(FontId::monospace(14.0)).color(dim));
            ui.add_space(3.0);
            ui.label(RichText::new("SPEECH").font(FontId::monospace(14.0)).color(rec).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (gear_r, gear_resp) = ui.allocate_exact_size(Vec2::new(52.0, 16.0), Sense::click());
                let gear_hov = gear_resp.hovered();
                let gear_col = if self.show_settings { amber }
                    else if gear_hov { dim } else { ghost_inactive(self.palette.bg, 38) };
                ui.painter().text(gear_r.center(), egui::Align2::CENTER_CENTER,
                    "⚙ settings", FontId::monospace(9.0), gear_col);
                if gear_resp.clicked() {
                    self.show_settings = !self.show_settings;
                    self.show_keybindings = false;
                }
                ui.add_space(10.0);
                let (kb_r, kb_resp) = ui.allocate_exact_size(Vec2::new(40.0, 16.0), Sense::click());
                let kb_col = if self.show_keybindings { mono }
                    else if kb_resp.hovered() { dim } else { ghost_inactive(self.palette.bg, 38) };
                // keybinds
                ui.painter().text(kb_r.center(), egui::Align2::CENTER_CENTER,
                    "? help", FontId::monospace(9.0), kb_col);
                if kb_resp.clicked() {
                    self.show_keybindings = !self.show_keybindings;
                    self.show_settings = false;
                }

                // mode toggle
                let (mode_r, mode_resp) = ui.allocate_exact_size(
                    Vec2::new(46.0, 16.0),
                    Sense::click(),
                );
                let mode_label = if self.minimal_mode { "⬛ min" } else { "⬜ adv" };
                let mode_col = if mode_resp.hovered() { dim } else { ghost_inactive(self.palette.bg, 38) };
                ui.painter().text(
                    mode_r.center(),
                    egui::Align2::CENTER_CENTER,
                    mode_label,
                    FontId::monospace(9.0),
                    mode_col,
                );
                if mode_resp.clicked() {
                    self.minimal_mode = !self.minimal_mode;
                }

                // script / teleprompter toggle (Tab)
                ui.add_space(10.0);
                let (sc_r, sc_resp) = ui.allocate_exact_size(Vec2::new(52.0, 16.0), Sense::click());
                let sc_col = if self.settings.script_open { amber }
                    else if sc_resp.hovered() { dim } else { ghost_inactive(self.palette.bg, 38) };
                ui.painter().text(sc_r.center(), egui::Align2::CENTER_CENTER,
                    "▤ script", FontId::monospace(9.0), sc_col);
                if sc_resp.clicked() {
                    self.settings.script_open = !self.settings.script_open;
                }

                // status badge
                ui.add_space(10.0);
                self.draw_status_badge(ui);
            });
        });
        ui.add_space(10.0);
        let r = ui.available_rect_before_wrap();
        ui.painter().line_segment([r.min, Pos2::new(r.max.x, r.min.y)],
            Stroke::new(1.0_f32, border));
        ui.add_space(1.0);
    }

    fn draw_status_badge(&self, ui: &mut egui::Ui) {
        // read time BEFORE locking the recorder. ui.input() internally
        // acquires egui's context read-lock; holding our recorder mutex
        // at the same time creates a lock-ordering inversion with egui's
        // repaint machinery and causes intermittent deadlocks.
        let t = ui.input(|i| i.time) as f32;
        let p = &self.palette;
        let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
        let (text, col) = match (&rec.state, &rec.playback_state) {
            (AppState::Recording, _) if rec.pre_rolling => ("CUE", p.amber),
            (AppState::Recording, _)    => ("REC",    p.rec),
            (_, PlaybackState::Playing) => ("PLAY",   p.play),
            (AppState::Reviewing, _)    => ("REVIEW", p.amber),
            _                           => ("IDLE",   p.muted),
        };
        let alpha = if matches!(rec.state, AppState::Recording) && !rec.pre_rolling {
            ((t * 2.8).sin() * 0.42 + 0.58).clamp(0.0, 1.0)
        } else { 1.0 };
        let col = Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), (alpha * 255.0) as u8);
        ui.label(RichText::new(text).font(FontId::monospace(11.0)).color(col).strong());
    }

    // -- Transport Card --------------------------------------------------------
    fn draw_transport_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (state_str, is_playing, seg_count, cur_samples, sample_rate, can_undo, can_redo, comparing) = {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            let s = state_label(&rec);
            (s,
             rec.playback_state == PlaybackState::Playing,
             rec.get_segment_count(),
             rec.current.as_ref().map(|s| s.samples.len()).unwrap_or(0),
             rec.project.sample_rate,
             !rec.history.is_empty() || rec.previous_current.is_some(),
             rec.history_index < rec.history.len().saturating_sub(1) || rec.next_current.is_some(),
             rec.retake_original().is_some())
        };

        // if a segment is selected (expanded) in the list, PLAY ALL button
        // becomes "PLAY FROM #n" and starts the project at that segment
        // clicking the selected row again deselects and get PLAY ALL back
        let play_from: Option<usize> = self.selected_segment.filter(|&i| i < seg_count);
        let play_all_label = match play_from {
            Some(i) => format!("PLAY FROM #{:02}", i + 1),
            None    => "PLAY ALL".to_string(),
        };

        let p = self.palette.clone(); // copy, so the A/B panel can borrow self mutably

        egui::Frame {
            fill: p.surf, rounding: Rounding::same(10.0),
            stroke: Stroke::new(1.0_f32, p.border),
            inner_margin: egui::Margin { left: 20.0, right: 20.0, top: 16.0, bottom: 16.0 },
            ..Default::default()
        }
        .show(ui, |ui| {
            // -- Timer ---------------------------------------------------------
            let secs = cur_samples as f32 / sample_rate.max(1) as f32;
            let timer_col = match state_str {
                "recording" => p.rec, "reviewing" | "cueing" => p.amber,
                _ => Color32::from_rgb(
                    (p.bg.r() as u16 + p.surf3.r() as u16 / 2) as u8,
                    (p.bg.g() as u16 + p.surf3.g() as u16 / 2) as u8,
                    (p.bg.b() as u16 + p.surf3.b() as u16 / 2) as u8,
                ),
            };
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(if state_str != "idle" {
                    format!("{:02}:{:02}.{:02}", (secs/60.0) as u32, (secs%60.0) as u32, ((secs%1.0)*100.0) as u32)
                } else { "00:00.00".into() })
                    // smaller while comparing, so the segment list keeps its room
                    .font(FontId::monospace(if comparing { 32.0 } else { 52.0 })).color(timer_col).strong());
                ui.add_space(2.0);
                let sub = match state_str {
                    "recording" => format!("recording  --  {} samples captured", cur_samples),
                    "cueing"    => "pre-roll  --  recording starts when it ends  --  SPACE to skip  --  S to cancel".into(),
                    "reviewing" if comparing => "O previous -- P new -- C confirm new -- X keep previous".into(),
                    "reviewing" => "listen -- confirm or reject -- try again".into(),
                    _ if seg_count > 0 =>
                        format!("{} segment{}  --  ready", seg_count, if seg_count == 1 { "" } else { "s" }),
                    _ => "press RECORD to begin".into(),
                };
                ui.label(RichText::new(sub).font(FontId::monospace(10.0)).color(p.dim));

                // -- Live waveform -------------------------------------------
                // Only rendered while Recording or Reviewing (has sample data)
                // Peaks are pre-computed in update_waveform_caches() so just
                // read self.live_peaks here (VecDeque<f32> owned by RecorderApp)
                // no shared state, so no locks or clones
                if !comparing && !self.live_peaks.is_empty() && state_str != "idle" {
                    ui.add_space(6.0);
                    let wf_h = 38.0_f32;
                    let (wf_rect, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), wf_h),
                        Sense::hover(),
                    );

                    // red for REC, amber for REVIEW
                    let wf_col = if state_str == "recording" { p.rec } else { p.amber };
                    let n = self.live_peaks.len();
                    let bar_w = wf_rect.width() / n as f32;
                    let cy = wf_rect.center().y;
                    let half_h = wf_h * 0.46;

                    for (i, &peak) in self.live_peaks.iter().enumerate() {
                        let x = wf_rect.min.x + i as f32 * bar_w;
                        // map linear amplitude to dB scale for display,
                        // similar to other how DAWs render waveforms
                        // -60 dB floor: 0.0,  0 dB (full scale): 1.0
                        // Quiet audio that sits around -30 dB
                        // maps to around 0.5, giving a clearly visible bar instead
                        let display = if peak < 1e-6 { 0.0_f32 } else {
                            ((20.0 * peak.log10() + 60.0) / 60.0).clamp(0.0, 1.0)
                        };
                        // minimum bar height of 1.5 px so silent buckets still
                        // leave a faint baseline
                        let bar_h = (display * half_h * 2.0).max(1.5);
                        let bar_rect = Rect::from_center_size(
                            Pos2::new(x + bar_w * 0.5, cy),
                            Vec2::new((bar_w - 0.8).max(0.5), bar_h),
                        );
                        // alpha also tracks the dB-scaled value so quiet passages
                        // are translucent and loud peaks are more opaque.
                        let alpha = ((display * 180.0) + 40.0).min(255.0) as u8;
                        ui.painter().rect_filled(
                            bar_rect,
                            Rounding::ZERO,
                            Color32::from_rgba_unmultiplied(
                                wf_col.r(), wf_col.g(), wf_col.b(), alpha),
                        );
                    }
                }
            });

            if comparing {
                ui.add_space(8.0);
                // the button row below runs 4 item spacings past the available width, so
                // draw the panel that wide too, without widening the card any further
                let mut rect = ui.available_rect_before_wrap();
                rect.max.x += ui.spacing().item_spacing.x * 4.0;
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                self.draw_ab_compare(&mut child, ctx);
                let h = child.min_rect().height();
                ui.allocate_exact_size(Vec2::new(ui.available_width(), h), Sense::hover());
            }
            ui.add_space(16.0);

            // -- Primary row ---------------------------------------------------
            // during playback a STOP PLAYBACK button replaces the
            // greyed-out controls so the user always can stop playback
            // the buttons are still allocated (so layout doesn't jump)
            ui.horizontal(|ui| {
                let gap = 8.0_f32;
                let w   = ((ui.available_width() - gap * 4.0) / 5.0).max(1.0);
                let h   = 48.0_f32;
                let confirm_lbl = if !comparing { "CONFIRM" }
                    else if w < 80.0 { "USE NEW" } else { "CONFIRM (NEW)" };
                let reject_lbl = if comparing { "KEEP PREV" } else { "REJECT" };

                if is_playing {
                    // left two slots: dimmed placeholders
                    self.transport_btn(ui, ctx, "RECORD",  w, h, false, p.rec,  || {});
                    ui.add_space(gap);
                    self.transport_btn(ui, ctx, "STOP",    w, h, false, p.muted, || {});
                    ui.add_space(gap);
                    // centre slot: the actual stop-playback button
                    // during the pre-roll cue this button skips ahead to recording
                    let stop_lbl = if state_str == "cueing" { "■ SKIP PRE-ROLL" } else { "■ STOP PLAYBACK" };
                    self.transport_btn(ui, ctx, stop_lbl, w, h, true, p.amber,
                        || self.handle_command(Command::StopPlayback));
                    ui.add_space(gap);
                    self.transport_btn(ui, ctx, confirm_lbl, w, h, false, p.play, || {});
                    ui.add_space(gap);
                    self.transport_btn(ui, ctx, reject_lbl, w, h, false, p.rec, || {});
                } else {
                    self.transport_btn(ui, ctx, "RECORD", w, h,
                        state_str == "idle", p.rec,
                        || self.handle_command(Command::StartRecording));
                    ui.add_space(gap);
                    self.transport_btn(ui, ctx, "STOP", w, h,
                        state_str == "recording", p.muted,
                        || self.handle_command(Command::StopRecording));
                    ui.add_space(gap);
                    let listen_lbl = if comparing { "PLAY NEW" }
                        else if state_str == "reviewing" { "LISTEN" } else { "PLAY" };
                    self.transport_btn(ui, ctx, listen_lbl, w, h,
                        state_str == "reviewing" || seg_count > 0, p.play,
                        || {
                            if state_str == "reviewing" { self.play_current_segment(); }
                            else if seg_count > 0 { self.handle_command(Command::PlaySegment(seg_count - 1)); }
                        });
                    ui.add_space(gap);
                    self.transport_btn(ui, ctx, confirm_lbl, w, h,
                        state_str == "reviewing", p.play,
                        || self.handle_command(Command::Approve));
                    ui.add_space(gap);
                    self.transport_btn(ui, ctx, reject_lbl, w, h,
                        state_str == "reviewing", p.rec,
                        || self.handle_command(Command::Reject));
                }
            });

            ui.add_space(8.0);

            // -- Secondary row: TRY AGAIN  PLAY ALL  UNDO  REDO ---------------
            ui.horizontal(|ui| {
                let gap = 8.0_f32;
                let w   = ((ui.available_width() - gap * 3.0) / 4.0).max(1.0);
                let h   = 34.0_f32;

                self.transport_btn(ui, ctx, "TRY AGAIN", w, h,
                    state_str == "reviewing" && !is_playing, p.muted,
                    || self.handle_command(Command::RetryCurrentTake));
                ui.add_space(gap);
                // PLAY ALL, PLAY FROM #n is disabled while already playing
                self.transport_btn(ui, ctx, &play_all_label, w, h,
                    seg_count > 0 && !is_playing && state_str == "idle", p.muted,
                    || self.handle_command(match play_from {
                        Some(i) => Command::PlayFrom(i),
                        None    => Command::PlayAll,
                    }));
                ui.add_space(gap);
                // Undo/redo remain blocked during playback — they mutate project data
                self.transport_btn(ui, ctx, "<< UNDO", w, h,
                    can_undo && state_str == "idle" && !is_playing, p.muted,
                    || self.handle_command(Command::Undo));
                ui.add_space(gap);
                self.transport_btn(ui, ctx, "REDO >>", w, h,
                    can_redo && state_str == "idle" && !is_playing, p.muted,
                    || self.handle_command(Command::Redo));
            });
        });
    }

    // Side-by-side PREVIOUS vs NEW while a retake is under review. Both waveforms share
    // one time axis, so a longer take looks longer
    fn draw_ab_compare(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (prev, new, sample_rate, is_playing) = {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            let (Some(prev), Some(new)) = (rec.retake_original(), rec.current.as_ref()) else { return };
            (prev.samples.clone(), new.samples.clone(), rec.project.sample_rate,
             rec.playback_state == PlaybackState::Playing)
        };
        // recompute only when the audio changed (new retake, trim)
        for (slot, samples) in self.ab_peaks.iter_mut().zip([&prev, &new]) {
            if !slot.as_ref().is_some_and(|(s, _)| Arc::ptr_eq(s, samples)) {
                *slot = Some((samples.clone(), compute_waveform_peaks(samples, 100)));
            }
        }

        let p = self.palette.clone();
        let longest = prev.len().max(new.len()).max(1) as f32;
        let secs = |n: usize| n as f32 / sample_rate.max(1) as f32;
        let diff = secs(new.len()) - secs(prev.len());
        let mut play: Option<bool> = None; // Some(true) = previous

        ui.columns(2, |cols| {
            for (i, ui) in cols.iter_mut().enumerate() {
                let is_prev = i == 0;
                let col = if is_prev { p.mono } else { p.amber };
                let len = if is_prev { prev.len() } else { new.len() };
                let active = is_playing && self.ab_previous.get() == is_prev;
                egui::Frame::none()
                    .fill(p.surf2).rounding(Rounding::same(6.0))
                    .stroke(Stroke::new(1.0_f32, if active { col } else { p.border }))
                    .inner_margin(egui::Margin::same(8.0))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            let title = if is_prev {
                                format!("PREVIOUS  {:.2}s", secs(len))
                            } else {
                                format!("NEW  {:.2}s  ({:+.2}s)", secs(len), diff)
                            };
                            ui.label(RichText::new(title).font(FontId::monospace(10.0)).color(col).strong());

                            let (r, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 30.0), Sense::hover());
                            if let Some((_, peaks)) = &self.ab_peaks[i] {
                                let bar_w = r.width() * (len as f32 / longest) / peaks.len() as f32;
                                for (k, &peak) in peaks.iter().enumerate() {
                                    if len == 0 { break; }
                                    // same dB scaling as the other waveforms
                                    let level = ((20.0 * peak.max(1e-6).log10() + 60.0) / 60.0).clamp(0.0, 1.0);
                                    ui.painter().rect_filled(
                                        Rect::from_center_size(
                                            Pos2::new(r.min.x + (k as f32 + 0.5) * bar_w, r.center().y),
                                            Vec2::new((bar_w * 0.8).max(0.5), (level * r.height()).max(1.0))),
                                        Rounding::ZERO, col);
                                }
                            }

                            let label = if is_prev { "PLAY PREV (O)" } else { "PLAY NEW (P)" };
                            let w = ui.available_width();
                            self.transport_btn(ui, ctx, label, w, 24.0, !is_playing, col,
                                || play = Some(is_prev));
                        });
                    });
            }
        });

        match play {
            Some(true)  => self.play_previous_segment(),
            Some(false) => self.play_current_segment(),
            None => {}
        }
    }

    // transport button: text only, works at any height
    fn transport_btn(
        &self, ui: &mut egui::Ui, ctx: &egui::Context,
        label: &str, w: f32, h: f32,
        enabled: bool, color: Color32, on_click: impl FnOnce(),
    ) {
        let p = &self.palette;
        let (rect, resp) = ui.allocate_exact_size(
            Vec2::new(w, h), if enabled { Sense::click() } else { Sense::hover() });
        let hov = resp.hovered() && enabled;
        let bg = if !enabled { Color32::from_rgb(p.bg.r().saturating_add(4),
                                                  p.bg.g().saturating_add(4),
                                                  p.bg.b().saturating_add(5)) }
            else if hov { Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 28) }
            else { p.surf2 };
        let border = if hov { color } else if enabled { p.bordbr } else { p.border };
        ui.painter().rect(rect, Rounding::same(6.0), bg, Stroke::new(1.0_f32, border));
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label,
            FontId::monospace(9.0),
            if !enabled { Color32::from_rgba_unmultiplied(p.text.r(), p.text.g(), p.text.b(), 40) }
            else { color });
        if resp.clicked() && enabled { ctx.request_repaint(); on_click(); }
    }

    // -- Segment list ----------------------------------------------------------
    fn draw_segment_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (seg_count, is_playing, is_idle, total_dur, meta) = {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            let sr  = rec.project.sample_rate;
            let ip  = rec.playback_state == PlaybackState::Playing;
            let ii  = matches!(rec.state, AppState::Idle);
            let td: f32 = rec.project.segments.iter().map(|s| s.duration_seconds(sr)).sum();
            // (index, sample_count, duration_secs, is_silence, label, needs_retry)
            let meta: Vec<(usize, usize, f32, bool, Option<String>, bool)> = rec.project.segments.iter().enumerate()
                .map(|(i, s)| (i, s.samples.len(), s.duration_seconds(sr), s.is_silence, s.label.clone(), s.needs_retry))
                .collect();
            (rec.get_segment_count(), ip, ii, td, meta)
        }; 

        // drop a rename in progress if its row vanished (undo/delete/load) or we left Idle
        if self.rename_idx.map_or(false, |i| i >= seg_count) || (!is_idle && self.rename_idx.is_some()) {
            self.rename_idx = None;
        }

        let flagged = meta.iter().filter(|m| m.5 && !m.3).count();
        let mut jump_to_flagged = false;

        let p = &self.palette;

        ui.horizontal(|ui| {
            ui.label(RichText::new("SEGMENTS ").font(FontId::monospace(9.0)).color(p.dim).strong());
            if seg_count > 0 {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("{} ", seg_count)).font(FontId::monospace(9.0)).color(p.mono));
                if flagged > 0 {
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("{} flagged", flagged))
                        .font(FontId::monospace(9.0)).color(p.rec).strong());
                    let next = egui::Button::new(RichText::new("NEXT (N)").font(FontId::monospace(8.0))).small();
                    if ui.add_enabled(is_idle && !is_playing, next)
                        .on_hover_text("Jump to the next segment flagged for retry")
                        .clicked()
                    {
                        jump_to_flagged = true;
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let m = (total_dur / 60.0) as u32;
                    let s = (total_dur % 60.0) as u32;
                    ui.label(RichText::new(format!("{:02}:{:02} total ", m, s))
                        .font(FontId::monospace(9.0)).color(p.dim));
                });
            }
        });
        ui.add_space(6.0);

        if seg_count == 0 {
            egui::Frame::none()
                .fill(p.surf).rounding(Rounding::same(8.0))
                .stroke(Stroke::new(1.0_f32, p.border))
                .inner_margin(egui::Margin::same(16.0))
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("no segments yet  --  press RECORD to begin ")
                            .font(FontId::monospace(10.0))
                            .color(Color32::from_rgba_unmultiplied(p.text.r(), p.text.g(), p.text.b(), 38)));
                    });
                });
            return;
        }

        if jump_to_flagged { self.jump_to_next_flagged(); }

        let available_height = ui.available_height();
        let reserved_height  = 90.0;
        let scroll_height    = (available_height - reserved_height).max(100.0);

        let mut preview_request: Option<(usize, SeekKind)> = None;

        // forget the last auto-scrolled row once playback ends, so the next
        // PLAY ALL scrolls to its first row again
        if !is_playing { self.last_scrolled_segment = None; }

        egui::ScrollArea::vertical()
            .max_height(scroll_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for (idx, n, dur, is_silence, label, needs_retry) in &meta {
                    let selected = self.selected_segment == Some(*idx);
                    let req = self.draw_segment_row(ui, ctx, *idx, *n, *dur, *is_silence,
                                                    label.as_deref(), meta.len(),
                                                    is_playing, is_idle, selected, *needs_retry);
                    if let Some(edge) = req { preview_request = Some(edge); }
                    // FIX: slightly more space between rows
                    ui.add_space(5.0); 
                }
            });

        if let Some((idx, kind)) = preview_request {
            match kind {
                SeekKind::EdgePreview(from_start) => {
                    let preview_secs = self.settings.trim_preview_secs;
                    // Compute the offset play_segment_edge will use so the
                    // progress bar starts from the same point.
                    self.playback_display_offset = if from_start {
                        0.0
                    } else {
                        // Re-read the (post-trim) duration for the from-end case.
                        let dur = {
                            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
                            rec.project.segments.get(idx)
                                .map(|s| s.samples.len() as f32 / rec.project.sample_rate as f32)
                                .unwrap_or(0.0)
                        };
                        (dur - preview_secs).max(0.0)
                    };
                    self.play_segment_edge(idx, from_start);
                }
                SeekKind::SeekTo(offset_secs) => {
                    self.playback_display_offset = offset_secs;
                    self.play_segment_from(idx, offset_secs, None);
                }
            }
        }
    }

    // expand and scroll to the next flagged row after the expanded one (wraps)
    fn jump_to_next_flagged(&mut self) {
        let next = {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            rec.next_flagged(self.selected_segment)
        };
        if let Some(idx) = next {
            self.selected_segment  = Some(idx);
            self.seek_offset_secs  = 0.0;
            self.scroll_to_segment = Some(idx);
        }
    }

    // -- Segment row -----------------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    fn draw_segment_row(
        &mut self, ui: &mut egui::Ui, ctx: &egui::Context,
        idx: usize, samples: usize, duration: f32, is_silence: bool,
        label: Option<&str>, seg_count: usize,
        is_playing: bool, is_idle: bool, is_selected: bool, needs_retry: bool,
    ) -> Option<(usize, SeekKind)> {
        let p = &self.palette;

        // -- Layout constants --------------------------------------------------
        let row_w    = ui.available_width();
        
        let main_h   = 46.0_f32; 
        
        // expanded height is 78.0 to prevent internal elements from squashing downwards
        let trim_h   = if is_selected { 78.0_f32 } else { 0.0 }; 
        let total_h  = main_h + trim_h;
        
        let btn_w    = 52.0_f32; 
        let btn_h    = 28.0_f32; 
        let btn_gap  = 4.0_f32;  
        let n_btns   = if is_idle && !is_playing { if is_silence { 3 } else { 4 } } else { 0 };
        // narrow column of move up / move down arrows to the left of the text buttons
        let arrows_w = 22.0_f32 + btn_gap;
        // the flag toggle stays available during playback, so you can mark while listening
        let show_flag = is_idle && !is_silence;
        let flag_w    = if show_flag { 22.0_f32 + btn_gap } else { 0.0 };
        let btns_total = flag_w + if n_btns > 0 {
            n_btns as f32 * btn_w + (n_btns - 1) as f32 * btn_gap + 8.0 + arrows_w
        } else if show_flag { 8.0 } else { 0.0 };
        let flagged   = needs_retry && !is_silence;

        // -- allocate the whole row (advances layout cursor) -------------------
        let (row_rect, _) = ui.allocate_exact_size(Vec2::new(row_w, total_h), Sense::hover());

        // now-playing (PLAY ALL, PLAY FROM)
        // the audio thread publishes the index of the current segment
        let is_now_playing = is_playing
            && self.playing_segment.load(Ordering::Relaxed) == idx;

        // keep the playing row on screen
        if is_now_playing && self.last_scrolled_segment != Some(idx) {
            ui.scroll_to_rect(row_rect, None);
            self.last_scrolled_segment = Some(idx);
        }

        // jump-to-flagged target
        if self.scroll_to_segment == Some(idx) {
            ui.scroll_to_rect(row_rect, Some(egui::Align::Center));
            self.scroll_to_segment = None;
        }

        // -- background & border -----------------------------------------------
        // Silence rows use a desaturated blue tint so they're immediately
        // distinguishable from recorded audio
        let silence_base = blend(p.bg, p.blue, 0.10);
        let bg = if is_silence {
            if is_selected { blend(silence_base, p.blue, 0.10) } else { silence_base }
        } else if is_selected { blend(p.surf, p.blue, 0.07) } else {
            p.surf
        };
        let border_col = if is_silence {
            if is_selected { blend(p.border, p.blue, 0.70) } else { blend(p.border, p.blue, 0.40) }
        } else if is_selected { blend(p.border, p.blue, 0.5) } else { p.border };

        // rows flagged for retry get a red tint
        let bg = if flagged { blend(bg, p.rec, 0.10) } else { bg };
        let border_col = if flagged { blend(border_col, p.rec, 0.65) } else { border_col };

        // highlight for the row that is currently playing
        let bg = if is_now_playing { blend(bg, p.amber, 0.16) } else { bg };
        let border_col = if is_now_playing { p.amber } else { border_col };

        ui.painter().rect(row_rect, Rounding::same(6.0), bg,
            Stroke::new(if is_now_playing { 1.5_f32 } else { 1.0_f32 }, border_col));

        // solid accent bar on the left edge of the playing row
        if is_now_playing {
            let bar = Rect::from_min_size(
                Pos2::new(row_rect.min.x + 1.0, row_rect.min.y + 5.0),
                Vec2::new(3.0, main_h - 10.0));
            ui.painter().rect_filled(bar, Rounding::same(1.5), p.amber);
        }

        // -- info text ---------------------------------------------------------
        let cy = row_rect.min.y + main_h / 2.0;

        // index number, silence rows rendered in blue, audio rows in mono
        let idx_col = if is_now_playing { p.amber }
            else if is_silence { p.blue } else { p.mono };
        ui.painter().text(Pos2::new(row_rect.min.x + 18.0, cy),
            egui::Align2::CENTER_CENTER,
            format!("{:02}", idx + 1), FontId::monospace(13.0), idx_col);

        let dm = (duration / 60.0) as u32;
        ui.painter().text(Pos2::new(row_rect.min.x + 52.0, cy),
            egui::Align2::LEFT_CENTER,
            format!("{:02}:{:04.1}", dm, duration % 60.0), FontId::monospace(12.0), p.text);

        // single-line look, a labelled row shows its name on top and the small detail beneath
        let detail_x     = row_rect.min.x + 140.0;
        let detail_right = row_rect.min.x + (row_w - btns_total - 10.0).max(10.0) - 8.0;
        let label_txt    = label.filter(|l| !l.is_empty());
        let is_renaming  = self.rename_idx == Some(idx);
        let detail_y     = if label_txt.is_some() || is_renaming { cy + 9.0 } else { cy };

        if let (Some(name), false) = (label_txt, is_renaming) {
            let max_chars = ((detail_right - detail_x).max(0.0) / 7.0) as usize; // ~7px per char
            let clip = Rect::from_min_max(
                Pos2::new(detail_x, row_rect.min.y),
                Pos2::new(detail_right.max(detail_x), row_rect.min.y + main_h));
            ui.painter().with_clip_rect(clip).text(
                Pos2::new(detail_x, cy - 8.0), egui::Align2::LEFT_CENTER,
                ellipsize(name, max_chars), FontId::monospace(11.5),
                if is_now_playing { p.amber } else { p.text });
        }

        if is_silence {
            // "SILENCE" badge replaces the sample count to make the type obvious at a glance.
            // Draw a small filled pill for the badge background, then the text on top.
            let badge_x = detail_x;
            let badge_rect = Rect::from_center_size(
                Pos2::new(badge_x + 24.0, detail_y),
                Vec2::new(52.0, 14.0));
            ui.painter().rect_filled(badge_rect, Rounding::same(3.0),
                Color32::from_rgba_unmultiplied(p.blue.r(), p.blue.g(), p.blue.b(), 40));
            ui.painter().text(badge_rect.center(), egui::Align2::CENTER_CENTER,
                "SILENCE", FontId::monospace(7.5),
                blend(p.blue, p.text, 0.55));
        } else if flagged {
            // the badge takes the place of the sample count
            let badge_rect = Rect::from_center_size(
                Pos2::new(detail_x + 36.0, detail_y), Vec2::new(72.0, 14.0));
            ui.painter().rect_filled(badge_rect, Rounding::same(3.0),
                Color32::from_rgba_unmultiplied(p.rec.r(), p.rec.g(), p.rec.b(), 45));
            ui.painter().text(badge_rect.center(), egui::Align2::CENTER_CENTER,
                "NEEDS RETRY", FontId::monospace(7.5), blend(p.rec, p.text, 0.45));
        } else {
            ui.painter().text(Pos2::new(detail_x, detail_y),
                egui::Align2::LEFT_CENTER,
                format!("{} smp", samples), FontId::monospace(9.0), p.dim);
        }

        // -- info zone click (expand/collapse trim panel) ----------------------
        let info_w    = (row_w - btns_total - 10.0).max(10.0);
        let info_rect = Rect::from_min_size(row_rect.min, Vec2::new(info_w, main_h));
        let info_resp = ui.interact(info_rect, ui.id().with(("info", idx)), Sense::click());
        if info_resp.hovered() && is_idle {
            ui.painter().rect_filled(info_rect, Rounding::same(5.0),
                Color32::from_rgba_unmultiplied(255, 255, 255, 5));
        }
        // full name on hover (the row may have truncated it)
        if let (Some(name), false) = (label_txt, is_renaming) {
            let _ = info_resp.clone().on_hover_text(format!("{name}\n(double-click to rename)"));
        }

        // double-click start renaming, first click already toggled the expand panel
        if info_resp.double_clicked() && is_idle && !is_renaming {
            self.selected_segment = if is_selected { None } else { Some(idx) };
            self.rename_idx = Some(idx);
            self.rename_buf = label_txt.unwrap_or("").to_string();
            self.rename_focus_pending = true;
        }

        // -- action buttons (right side, explicit pixel positions) -------------
        let mut pending: Option<Command> = None;

        // flag toggle, leftmost of the row controls
        if show_flag {
            let r = Rect::from_min_size(
                Pos2::new(row_rect.max.x - btns_total + 4.0, row_rect.min.y + (main_h - btn_h) / 2.0),
                Vec2::new(22.0, btn_h));
            let resp = ui.interact(r, ui.id().with(("flag", idx)), Sense::click());
            let hot = resp.hovered();
            let col = if flagged || hot { p.rec } else { p.dim };
            ui.painter().rect(r, Rounding::same(4.0),
                if flagged || hot { Color32::from_rgba_unmultiplied(p.rec.r(), p.rec.g(), p.rec.b(), 35) } else { p.surf2 },
                Stroke::new(1.0_f32, if flagged || hot { p.rec } else { p.border }));
            // drawn flag: pole + pennant
            let c = r.center();
            ui.painter().line_segment(
                [Pos2::new(c.x - 4.0, c.y - 7.0), Pos2::new(c.x - 4.0, c.y + 7.0)],
                Stroke::new(1.5_f32, col));
            ui.painter().add(egui::Shape::convex_polygon(
                vec![Pos2::new(c.x - 4.0, c.y - 7.0), Pos2::new(c.x + 6.0, c.y - 3.5), Pos2::new(c.x - 4.0, c.y)],
                col, Stroke::NONE));
            if resp.on_hover_text(if flagged { "Clear retry flag" } else { "Flag for retry" }).clicked() {
                pending = Some(Command::ToggleNeedsRetry(idx));
                ctx.request_repaint();
            }
        }

        if is_idle && !is_playing {
            // Silence rows: INSERT  PLAY  DEL  (no RETRY silence isn't a take)
            // Normal rows:  INSERT  PLAY  RETRY  DEL
            let specs_normal: &[(&str, Color32, fn(usize) -> Command)] = &[
                ("INSERT", p.blue,  Command::InsertAfter   as fn(usize) -> Command),
                ("PLAY",   p.play,  Command::PlaySegment   as fn(usize) -> Command),
                ("RETRY",  p.amber, Command::RetrySegment  as fn(usize) -> Command),
                ("DEL",    p.rec,   Command::DeleteSegment as fn(usize) -> Command),
            ];
            let specs_silence: &[(&str, Color32, fn(usize) -> Command)] = &[
                ("INSERT", p.blue,  Command::InsertAfter   as fn(usize) -> Command),
                ("PLAY",   p.play,  Command::PlaySegment   as fn(usize) -> Command),
                ("DEL",    p.rec,   Command::DeleteSegment as fn(usize) -> Command),
            ];
            let specs = if is_silence { specs_silence } else { specs_normal };

            // move up / move down (stacked arrows)
            let arrows_x = row_rect.max.x - btns_total + 4.0 + flag_w;
            for (k, up) in [true, false].into_iter().enumerate() {
                let enabled = if up { idx > 0 } else { idx + 1 < seg_count };
                let h_each  = (btn_h - 2.0) / 2.0;
                let r = Rect::from_min_size(
                    Pos2::new(arrows_x, row_rect.min.y + (main_h - btn_h) / 2.0 + k as f32 * (h_each + 2.0)),
                    Vec2::new(22.0, h_each));
                let resp = ui.interact(r, ui.id().with(("mv", idx, k)),
                    if enabled { Sense::click() } else { Sense::hover() });
                let hot = enabled && resp.hovered();
                let col = if hot { p.blue } else if enabled { p.dim } else { p.muted };
                ui.painter().rect(r, Rounding::same(3.0),
                    if hot { Color32::from_rgba_unmultiplied(p.blue.r(), p.blue.g(), p.blue.b(), 35) } else { p.surf2 },
                    Stroke::new(1.0_f32, if hot { p.blue } else { p.border }));
                let c = r.center();
                let tri = if up {
                    vec![Pos2::new(c.x - 4.0, c.y + 2.0), Pos2::new(c.x + 4.0, c.y + 2.0), Pos2::new(c.x, c.y - 2.5)]
                } else {
                    vec![Pos2::new(c.x - 4.0, c.y - 2.0), Pos2::new(c.x + 4.0, c.y - 2.0), Pos2::new(c.x, c.y + 2.5)]
                };
                ui.painter().add(egui::Shape::convex_polygon(tri, col, Stroke::NONE));
                if enabled { let _ = resp.clone().on_hover_text(if up { "Move up" } else { "Move down" }); }
                if enabled && resp.clicked() {
                    let to = if up { idx - 1 } else { idx + 1 };
                    pending = Some(Command::MoveSegment(idx, to));
                    ctx.request_repaint();
                }
            }

            let start_x = row_rect.max.x - btns_total + 4.0 + flag_w + arrows_w;
            for (i, (lbl, col, cmd_fn)) in specs.iter().enumerate() {
                let x = start_x + i as f32 * (btn_w + btn_gap);
                let btn_rect = Rect::from_min_size(
                    Pos2::new(x, row_rect.min.y + (main_h - btn_h) / 2.0),
                    Vec2::new(btn_w, btn_h));
                let resp = ui.interact(btn_rect, ui.id().with(("btn", idx, i)), Sense::click());
                let h = resp.hovered();
                ui.painter().rect(btn_rect, Rounding::same(4.0),
                    if h { Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 35) } else { p.surf2 },
                    Stroke::new(1.0_f32, if h { *col } else { p.border }));
                ui.painter().text(btn_rect.center(), egui::Align2::CENTER_CENTER,
                    lbl, FontId::monospace(7.5), if h { *col } else { p.dim });
                if resp.clicked() {
                    pending = Some(cmd_fn(idx));
                    ctx.request_repaint();
                }
            }
        }

        // -- toggle expand on info click (only if no button was clicked) -------
        if info_resp.clicked() && !info_resp.double_clicked() && pending.is_none() && is_idle {
            if is_selected {
                self.selected_segment = None;
            } else {
                // expanding a new segment: reset the seek bar to the beginning
                self.seek_offset_secs  = 0.0;
                self.selected_segment  = Some(idx);
            }
        }

        // -- inline rename editor ----------------------------------------------
        // enter or clicking elsewhere commits, Esc cancels, blank text clears the label
        if self.rename_idx == Some(idx) {
            let edit_rect = Rect::from_min_max(
                Pos2::new(detail_x - 4.0, row_rect.min.y + 8.0),
                Pos2::new(detail_right.max(detail_x + 80.0), row_rect.min.y + 8.0 + 22.0));
            let first_frame = self.rename_focus_pending;
            let te = ui.put(edit_rect, egui::TextEdit::singleline(&mut self.rename_buf)
                .font(FontId::monospace(11.5))
                .text_color(p.text)
                .hint_text("label…")
                .char_limit(crate::state::MAX_LABEL_CHARS));
            if first_frame {
                te.request_focus();
                self.rename_focus_pending = false;
            } else if te.lost_focus() {
                let cancelled = ui.input(|i| i.key_pressed(egui::Key::Escape));
                if !cancelled {
                    pending = Some(Command::RenameSegment(idx, Some(std::mem::take(&mut self.rename_buf))));
                }
                self.rename_idx = None;
                ctx.request_repaint();
            }
        }

        // -- trim panel (shown when expanded) ----------------------------------
        // SeekKind::EdgePreview fires automatically after a trim (so the user
        // can hear the edit without clicking anything extra).
        // SeekKind::SeekTo fires when the user clicks / releases a drag on
        // the seek bar.  Both are bubbled up to draw_segment_list which
        // executes the right playback call once the scroll-area borrow is gone.
        let mut preview_edge: Option<SeekKind> = None;
        let mut stop_and_seek: Option<f32> = None;

        if is_selected {
            let sep_y = row_rect.min.y + main_h + 3.0;
            ui.painter().line_segment(
                [Pos2::new(row_rect.min.x + 8.0, sep_y), Pos2::new(row_rect.max.x - 8.0, sep_y)],
                Stroke::new(1.0_f32, border_col));

            let panel_x   = row_rect.min.x + 8.0;
            let panel_w   = (row_w - 16.0).max(10.0);
            
            // spaced out internal components to utilize 78px height perfectly
            let row1_rect = Rect::from_min_size(Pos2::new(panel_x, sep_y + 6.0),  Vec2::new(panel_w, 28.0));
            let row2_rect = Rect::from_min_size(Pos2::new(panel_x, sep_y + 40.0), Vec2::new(panel_w, 28.0));

            if is_silence {
                // -- SILENCE expand panel ------------------------------------
                //
                // Row 1: EXPAND controls + TRIM controls side-by-side.
                //   Expanding adds more zeros to the end; trimming removes from
                //   either end both work identically to their audio counterparts.
                //
                // Row 2: Duration readout only 
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(row1_rect), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("EXPAND").font(FontId::monospace(8.0)).color(p.blue));
                        ui.add_space(4.0);
                        ui.add(egui::DragValue::new(&mut self.silence_secs)
                            .range(0.01_f32..=60.0).speed(0.01).suffix(" s").fixed_decimals(2));
                        ui.add_space(6.0);

                        let ss = self.silence_secs;
                        let can_act = ss > 0.0 && is_idle && !is_playing;

                        let (exp_r, exp_resp) = ui.allocate_exact_size(
                            Vec2::new(62.0, 20.0),
                            if can_act { Sense::click() } else { Sense::hover() });
                        let eh = exp_resp.hovered() && can_act;
                        ui.painter().rect(exp_r, Rounding::same(3.0),
                            if eh { Color32::from_rgba_unmultiplied(p.blue.r(), p.blue.g(), p.blue.b(), 35) } else { p.surf3 },
                            Stroke::new(1.0_f32, if eh { p.blue } else { border_col }));
                        ui.painter().text(exp_r.center(), egui::Align2::CENTER_CENTER,
                            "expand +", FontId::monospace(7.5),
                            if can_act { p.blue } else { p.muted });
                        if exp_resp.clicked() && can_act {
                            pending = Some(Command::ExpandSilence(idx, ss));
                            ctx.request_repaint();
                        }

                        // -- Visual divider -----------------------------------
                        ui.add_space(10.0);
                        let divider_rect = ui.painter().clip_rect();
                        let dx = ui.next_widget_position().x;
                        ui.painter().line_segment(
                            [Pos2::new(dx, divider_rect.min.y + 4.0),
                             Pos2::new(dx, divider_rect.min.y + 20.0)],
                            Stroke::new(1.0_f32, p.border));
                        ui.add_space(10.0);

                        // -- Trim section -------------------------------------
                        ui.label(RichText::new("TRIM").font(FontId::monospace(8.0)).color(p.dim));
                        ui.add_space(4.0);
                        ui.add(egui::DragValue::new(&mut self.trim_amount)
                            .range(0.0_f32..=60.0).speed(0.01).suffix(" s").fixed_decimals(2));
                        ui.add_space(8.0);

                        let ta = self.trim_amount;
                        let can_trim = ta > 0.0 && is_idle && !is_playing;
                        for (lbl, is_start) in [
                            ("< trim start", true),
                            ("trim end >",   false),
                        ] {
                            let (tr, tresp) = ui.allocate_exact_size(
                                Vec2::new(68.0, 20.0),
                                if can_trim { Sense::click() } else { Sense::hover() });
                            let th = tresp.hovered() && can_trim;
                            ui.painter().rect(tr, Rounding::same(3.0),
                                if th { Color32::from_rgba_unmultiplied(p.amber.r(), p.amber.g(), p.amber.b(), 35) } else { p.surf3 },
                                Stroke::new(1.0_f32, if th { p.amber } else { p.border }));
                            ui.painter().text(tr.center(), egui::Align2::CENTER_CENTER,
                                lbl, FontId::monospace(7.5), if can_trim { p.amber } else { p.muted });
                            if tresp.clicked() && can_trim {
                                pending = Some(if is_start {
                                    Command::TrimStart(Some(idx), ta)
                                } else {
                                    Command::TrimEnd(Some(idx), ta)
                                });
                                ctx.request_repaint();
                            }
                            ui.add_space(4.0);
                        }
                    });
                });

                // Row 2: duration only
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(row2_rect), |ui| {
                    ui.horizontal(|ui| {
                        let dm = (duration / 60.0) as u32;
                        let ds = duration % 60.0;
                        ui.label(RichText::new(format!("dur  {:02}:{:05.2}", dm, ds))
                            .font(FontId::monospace(8.0)).color(p.dim));
                        ui.add_space(10.0);
                        ui.label(RichText::new("silence — no audio preview")
                            .font(FontId::monospace(7.5))
                            .color(Color32::from_rgba_unmultiplied(p.blue.r(), p.blue.g(), p.blue.b(), 120)));
                    });
                });

            } else {
                // -- Normal (audio) segment expand panel ----------------------
                //
                // Row 1: TRIM amount + trim start/end buttons  (unchanged)
                // Row 2: Duration + preview start/end + silence_secs DragValue + "+ silence after"
                //   The silence shortcut lets the user add a pause right after this
                //   take without scrolling away or using a separate command.

                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(row1_rect), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("TRIM").font(FontId::monospace(8.0)).color(p.dim));
                        ui.add_space(10.0);
                        // trim point is driven by the seek bar below — no manual entry needed.
                        // ui.label(RichText::new("use seek bar to set trim point")
                        //     .font(FontId::monospace(7.5)).color(p.muted));
                        // ui.add_space(10.0);

                        let seek = self.seek_offset_secs;
                        // each button is independently guarded: trim-start needs the
                        // seek cursor to be past 0, trim-end needs it before the end.
                        let can_trim_start = seek > 0.0 && is_idle && !is_playing;
                        let can_trim_end   = seek < duration && is_idle && !is_playing;

                        for (lbl, is_start, can_trim) in [
                            ("< trim start", true,  can_trim_start),
                            ("trim end >",   false, can_trim_end),
                        ] {
                            let (tr, tresp) = ui.allocate_exact_size(
                                Vec2::new(76.0, 20.0),
                                if can_trim { Sense::click() } else { Sense::hover() });
                            let th = tresp.hovered() && can_trim;
                            ui.painter().rect(tr, Rounding::same(3.0),
                                if th { Color32::from_rgba_unmultiplied(p.amber.r(), p.amber.g(), p.amber.b(), 35) } else { p.surf3 },
                                Stroke::new(1.0_f32, if th { p.amber } else { p.border }));
                            ui.painter().text(tr.center(), egui::Align2::CENTER_CENTER,
                                lbl, FontId::monospace(7.5), if can_trim { p.amber } else { p.muted });
                            if tresp.clicked() && can_trim {
                                pending = Some(if is_start {
                                    // Trim start: reset seek to beginning so the user
                                    // sees the new start and the edge preview plays from 0.
                                    self.seek_offset_secs = 0.0;
                                    Command::TrimStart(Some(idx), seek)
                                } else {
                                    // Trim end: park seek just before the new end so the
                                    // bar shows roughly where the edge preview will start.
                                    let preview_secs = self.settings.trim_preview_secs;
                                    self.seek_offset_secs = (seek - preview_secs).max(0.0);
                                    Command::TrimEnd(Some(idx), duration - seek)
                                });
                                // mark which edge was trimmed so we can auto-preview it
                                preview_edge = Some(SeekKind::EdgePreview(is_start));
                                ctx.request_repaint();
                            }
                            ui.add_space(4.0);
                        }
                    });
                });

                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(row2_rect), |ui| {
                    ui.horizontal(|ui| {
                        // live duration display updates instantly after trim
                        let dm = (duration / 60.0) as u32;
                        let ds = duration % 60.0;
                        ui.label(RichText::new(format!("dur  {:02}:{:05.2}", dm, ds))
                            .font(FontId::monospace(8.0)).color(p.dim));

                        ui.add_space(10.0);

                        let can_preview = is_idle && !is_playing;
                        // The seek bar stays interactive even during playback for the
                        // currently-expanded segment so the user can re-seek without
                        // first pressing Stop.
                        // while a fresh take is being reviewed, playback_state is also Playing
                        // but that audio is the current take, not this current segment
                        let can_seek = can_preview
                            || (is_playing && is_idle && self.selected_segment == Some(idx));

                        // -- seek bar -------------------------------------------------
                        // Width: fill everything between the duration label and the
                        // silence controls on the right (DragValue + button + gaps).
                        let silence_rhs = 6.0 + 54.0 + 4.0 + 84.0; // gaps + DragValue + button
                        let seek_w = (ui.available_width() - silence_rhs - 4.0).max(60.0);

                        let (seek_r, seek_resp) = ui.allocate_exact_size(
                            Vec2::new(seek_w, 18.0),
                            if can_seek { Sense::click_and_drag() } else { Sense::hover() });

                        // background track
                        let sh = seek_resp.hovered() && can_seek;
                        ui.painter().rect(seek_r, Rounding::same(3.0),
                            p.surf3,
                            Stroke::new(1.0_f32, if sh { p.bordbr } else { p.border }));

                        // Waveform (drawn over bg, under fill & needle)
                        // Reads self.waveform_cache which holds pre-computed
                        // peaks from update_waveform_caches()
                        // skipped for silence segments (since all zeros, no useful shape)
                        if !is_silence {
                            if let Some((_, peaks)) = self.waveform_cache.get(&idx) {
                                let n = peaks.len();
                                if n > 0 {
                                    let bar_w = seek_r.width() / n as f32;
                                    let cy    = seek_r.center().y;
                                    // use slightly less than full half-height so there's
                                    // a thin margin at the top and bottom of the track
                                    let half_h = seek_r.height() * 0.43;
                                    for (i, &peak) in peaks.iter().enumerate() {
                                        let x = seek_r.min.x + i as f32 * bar_w;
                                        // same dB scaling as the live waveform
                                        let display = if peak < 1e-6 { 0.0_f32 } else {
                                            ((20.0 * peak.log10() + 60.0) / 60.0).clamp(0.0, 1.0)
                                        };
                                        let bar_h = (display * half_h * 2.0).max(1.0);
                                        let bar_rect = Rect::from_center_size(
                                            Pos2::new(x + bar_w * 0.5, cy),
                                            Vec2::new((bar_w - 0.5).max(0.5), bar_h),
                                        );
                                        // subtle teal at 65/255 alpha visible but doesn't
                                        // compete with the trim fill or the playhead needle
                                        ui.painter().rect_filled(
                                            bar_rect,
                                            Rounding::ZERO,
                                            Color32::from_rgba_unmultiplied(
                                                p.mono.r(), p.mono.g(), p.mono.b(), 65),
                                        );
                                    }
                                }
                            }
                        }

                        // filled region up to seek position (trim cursor)
                        let seek_frac = if duration > 0.0 {
                            (self.seek_offset_secs / duration).clamp(0.0, 1.0)
                        } else { 0.0 };
                        if seek_frac > 0.0 {
                            let fill_r = Rect::from_min_size(
                                seek_r.min,
                                Vec2::new(seek_r.width() * seek_frac, seek_r.height()));
                            ui.painter().rect_filled(fill_r, Rounding::same(3.0),
                                Color32::from_rgba_unmultiplied(
                                    p.play.r(), p.play.g(), p.play.b(), 38));
                        }

                        // playhead needle
                        let needle_x = seek_r.min.x + seek_r.width() * seek_frac;
                        ui.painter().line_segment(
                            [Pos2::new(needle_x, seek_r.min.y + 2.0),
                             Pos2::new(needle_x, seek_r.max.y - 2.0)],
                            Stroke::new(1.5_f32, if can_seek { p.play } else { p.muted }));

                        // -- playback progress overlay -----------------------------
                        // Drawn on top of the trim cursor. Only visible for the
                        // currently-expanded segment while audio is playing.
                        // Uses wall-clock elapsed time + the start offset recorded
                        // when playback began, no audio-thread polling needed.
                        // Not drawn during PLAY ALL / PLAY FROM, that playback isn't
                        // tied to this segment's own start time, and the row
                        // highlight already shows where we are
                        let project_playback =
                            self.playing_segment.load(Ordering::Relaxed) != NO_SEGMENT;
                        let playback_pos = if is_playing && is_idle && !project_playback
                            && self.selected_segment == Some(idx)
                            && duration > 0.0
                        {
                            let elapsed = (self.frame_time - self.playback_wall_start) as f32;
                            (self.playback_display_offset + elapsed).min(duration)
                        } else {
                            -1.0 // sentinel: don't draw
                        };

                        if playback_pos >= 0.0 {
                            let pb_frac = (playback_pos / duration).clamp(0.0, 1.0);
                            let pb_x = seek_r.min.x + seek_r.width() * pb_frac;

                            // Amber fill behind the playhead so it reads against any bg
                            let pb_fill = Rect::from_min_size(
                                seek_r.min,
                                Vec2::new(seek_r.width() * pb_frac, seek_r.height()));
                            ui.painter().rect_filled(pb_fill, Rounding::same(3.0),
                                Color32::from_rgba_unmultiplied(
                                    p.amber.r(), p.amber.g(), p.amber.b(), 22));

                            // Solid amber needle
                            ui.painter().line_segment(
                                [Pos2::new(pb_x, seek_r.min.y + 1.0),
                                 Pos2::new(pb_x, seek_r.max.y - 1.0)],
                                Stroke::new(2.0_f32, p.amber));
                        }

                        // time label: show live playback position while playing,
                        // seek cursor position otherwise. Colour matches the needle.
                        let (display_secs, label_col) = if playback_pos >= 0.0 {
                            (playback_pos, p.amber)
                        } else {
                            (self.seek_offset_secs, if can_seek { p.dim } else { p.muted })
                        };
                        let lm = (display_secs / 60.0) as u32;
                        let ls = display_secs % 60.0;
                        ui.painter().text(
                            seek_r.center(), egui::Align2::CENTER_CENTER,
                            format!("{:02}:{:04.1}", lm, ls),
                            FontId::monospace(7.0),
                            label_col);

                        // drag: update seek position live (no playback until release)
                        // Only when not already playing dragging during playback
                        // would fight the live progress needle.
                        if seek_resp.dragged() && can_preview {
                            if let Some(pos) = seek_resp.interact_pointer_pos() {
                                let frac = ((pos.x - seek_r.min.x) / seek_r.width())
                                    .clamp(0.0, 1.0);
                                self.seek_offset_secs = frac * duration;
                                ctx.request_repaint();
                            }
                        }
                        // click or drag-release: start playback from the new position.
                        // If audio is already playing, stop it and stash a pending seek;
                        // update() will fire it the next frame once the thread goes Idle.
                        if (seek_resp.drag_stopped() || seek_resp.clicked()) && can_seek {
                            if let Some(pos) = seek_resp.interact_pointer_pos() {
                                let frac = ((pos.x - seek_r.min.x) / seek_r.width())
                                    .clamp(0.0, 1.0);
                                self.seek_offset_secs = frac * duration;
                            }
                            if is_playing {
                                // Can't start a new play call while Playing — queue it.
                                stop_and_seek = Some(self.seek_offset_secs);
                            } else {
                                preview_edge = Some(SeekKind::SeekTo(self.seek_offset_secs));
                            }
                            ctx.request_repaint();
                        }

                        // -- + silence after -----------------------------------
                        // Inline shortcut: insert a silence segment after this take.
                        // Uses self.silence_secs so the user can tune the default in
                        // one place and apply it across multiple segments.
                        ui.add_space(6.0);
                        ui.add(egui::DragValue::new(&mut self.silence_secs)
                            .range(0.01_f32..=60.0).speed(0.01).suffix(" s").fixed_decimals(2));
                        ui.add_space(4.0);

                        let ss = self.silence_secs;
                        let can_sil = ss > 0.0 && is_idle && !is_playing;
                        let (sr, sresp) = ui.allocate_exact_size(
                            Vec2::new(80.0, 18.0),
                            if can_sil { Sense::click() } else { Sense::hover() });
                        let sh = sresp.hovered() && can_sil;
                        ui.painter().rect(sr, Rounding::same(3.0),
                            if sh { Color32::from_rgba_unmultiplied(p.blue.r(), p.blue.g(), p.blue.b(), 28) } else { p.surf2 },
                            Stroke::new(1.0_f32, if sh { p.blue } else { p.border }));
                        ui.painter().text(sr.center(), egui::Align2::CENTER_CENTER,
                            "+ silence after", FontId::monospace(7.0),
                            if can_sil { p.blue } else { p.muted });
                        if sresp.clicked() && can_sil {
                            pending = Some(Command::InsertSilenceAfter(idx, ss));
                            ctx.request_repaint();
                        }
                    });
                });
            }
        }

        // execute trim/expand/silence command first, then signal playback of the edge preview
        if let Some(cmd) = pending {
            // a reorder shifts indices, carry the expanded row along, drop any rename in
            // progress, and discard waveform peaks cached under the old positions
            if let Command::MoveSegment(from, to) = cmd {
                self.rename_idx = None;
                self.selected_segment = self.selected_segment.map(|s| {
                    if s == from { to }
                    else if from < to && s > from && s <= to { s - 1 }
                    else if from > to && s >= to && s < from { s + 1 }
                    else { s }
                });
                let (lo, hi) = (from.min(to), from.max(to));
                self.waveform_cache.retain(|&k, _| k < lo || k > hi);
            }
            self.handle_command(cmd);
        }

        // stop_and_seek is set when the user clicks the seek bar during playback.
        // self.handle_command can't be called inside the allocate_new_ui closure
        // (p borrows self.palette there), so we drain it here once all borrows are gone.
        if let Some(offset) = stop_and_seek {
            self.handle_command(Command::StopPlayback);
            self.pending_seek = Some((idx, offset));
        }

        // return the preview/seek request to the caller (draw_segment_list) so it can
        // be executed after the scroll area releases its borrow of self.
        if let Some(kind) = preview_edge {
            return Some((idx, kind));
        }

        None
    }

    // -- footer ----------------------------------------------------------------
    fn draw_footer(&self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = &self.palette;
        let (seg_count, is_idle, is_playing, current_save_path, flagged, save_error) = {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            (
                rec.get_segment_count(),
                matches!(rec.state, AppState::Idle),
                rec.playback_state == PlaybackState::Playing,
                rec.save_path.clone(),
                rec.flagged_count(),
                rec.save_error(),
            )
        };

        // using horizontal_wrapped makes sure the buttons safely drop to a new line 
        // when the window is too small, rather than forcing the entire UI to stretch off-screen.
        ui.horizontal_wrapped(|ui| {
            // Apply standard spacing for wrapped items
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.spacing_mut().item_spacing.y = 8.0;

            let can_interact = is_idle && !is_playing;
            let can_export = seg_count > 0 && can_interact;

            let footer_btn = |ui: &mut egui::Ui, label: &str, enabled: bool, width: f32| -> bool {
                let (rect, resp) = ui.allocate_exact_size(
                    Vec2::new(width, 30.0),
                    if enabled { Sense::click() } else { Sense::hover() }
                );
                let hov = resp.hovered() && enabled;
                ui.painter().rect(
                    rect, Rounding::same(6.0), p.surf2,
                    Stroke::new(1.0_f32, if hov { p.text } else { p.border })
                );
                ui.painter().text(
                    rect.center(), egui::Align2::CENTER_CENTER, label,
                    FontId::monospace(9.5),
                    if enabled { p.text } else { p.muted }
                );
                resp.clicked() && enabled
            };

            if footer_btn(ui, "LOAD PROJECT", can_interact, 120.0) {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Project File", &["bin"])
                    .pick_file()
                {
                    self.handle_command(Command::LoadProject(path.to_string_lossy().to_string()));
                    ctx.request_repaint();
                }
            }

            let can_save = can_interact && current_save_path.is_some();
            if footer_btn(ui, "SAVE", can_save, 70.0) {
                if let Some(ref path) = current_save_path {
                    self.handle_command(Command::SaveProjectAs(path.clone()));
                    ctx.request_repaint();
                }
            }

            if footer_btn(ui, "SAVE AS...", can_interact, 100.0) {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Project File", &["bin"])
                    .save_file()
                {
                    self.handle_command(Command::SaveProjectAs(path.to_string_lossy().to_string()));
                    ctx.request_repaint();
                }
            }

            if footer_btn(ui, "EXPORT WAV", can_export, 110.0) {
                let mut dialog = rfd::FileDialog::new().add_filter("WAV Audio", &["wav"]);

                let start_dir = self.settings.default_export_dir.clone()
                    .or_else(|| {
                        current_save_path.as_ref().and_then(|p| {
                            std::path::Path::new(p).parent()
                                .map(|d| d.to_string_lossy().to_string())
                        })
                    });
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }

                if let Some(path) = dialog.save_file() {
                    self.handle_command(Command::Export(Some(path.to_string_lossy().to_string())));
                    ctx.request_repaint();
                }
            }

            if footer_btn(ui, "EXPORT SEGMENTS", can_export, 140.0) {
                // pick a parent folder, then write into "<project> - segments" inside it
                let mut dialog = rfd::FileDialog::new().set_title("Export each segment as its own WAV into...");
                let start_dir = self.settings.default_export_dir.clone()
                    .or_else(|| {
                        current_save_path.as_ref().and_then(|p| {
                            std::path::Path::new(p).parent()
                                .map(|d| d.to_string_lossy().to_string())
                        })
                    });
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(parent) = dialog.pick_folder() {
                    let stem = current_save_path.as_ref()
                        .and_then(|p| std::path::Path::new(p).file_stem())
                        .map(|s| s.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "project".to_string());
                    let dir = parent.join(format!("{} - segments", stem));
                    self.handle_command(Command::ExportSegments(dir.to_string_lossy().to_string()));
                    ctx.request_repaint();
                }
            }

            if let Some(e) = &save_error {
                ui.label(RichText::new("⚠ SAVE FAILED")
                    .font(FontId::monospace(9.0)).color(p.rec).strong())
                    .on_hover_text(e);
            }
            if flagged > 0 {
                ui.label(RichText::new(format!("⚠ {} still flagged for retry", flagged))
                    .font(FontId::monospace(9.0)).color(p.amber));
            }

            ui.add_space(4.0);
            // result of the last segment export (fades out after a few seconds)
            let status = self.export_status.borrow().clone();
            match status {
                Some((msg, is_err, until)) if self.frame_time < until => {
                    ui.label(RichText::new(format!("{} {}", if is_err { "✕" } else { "✔" }, msg))
                        .font(FontId::monospace(9.0))
                        .color(if is_err { p.rec } else { p.play }));
                    ctx.request_repaint_after(std::time::Duration::from_millis(500));
                }
                _ => {
                    ui.label(RichText::new("? for keybindings")
                        .font(FontId::monospace(8.0))
                        .color(Color32::from_rgba_unmultiplied(p.text.r(), p.text.g(), p.text.b(), 28)));
                }
            }
        });
    }

    // -- keybindings overlay ---------------------------------------------------
    fn draw_keybindings_overlay(&mut self, ctx: &egui::Context) {
        let p = &self.palette;
        egui::Area::new(egui::Id::new("kb_overlay"))
            .fixed_pos(Pos2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let screen = ctx.screen_rect();
                let (bg_rect, bg_resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(bg_rect, Rounding::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 190));
                if bg_resp.clicked() { self.show_keybindings = false; }

                let card_w = 440.0_f32;
                let card_h = (screen.height() - 60.0).min(480.0);
                let card   = Rect::from_center_size(screen.center(), Vec2::new(card_w, card_h));
                ui.painter().rect(card, Rounding::same(12.0), p.surf2, Stroke::new(1.0_f32, p.bordbr));

                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(card.shrink(22.0)), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("KEYBINDINGS")
                            .font(FontId::monospace(12.0)).color(p.text).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (r, resp) = ui.allocate_exact_size(Vec2::new(20.0, 20.0), Sense::click());
                            ui.painter().text(r.center(), egui::Align2::CENTER_CENTER,
                                "X", FontId::monospace(10.0), p.dim);
                            if resp.clicked() { self.show_keybindings = false; }
                        });
                    });
                    ui.add_space(6.0);
                    ui.add(egui::Separator::default());
                    ui.add_space(4.0);

                    let keys: &[(&str, &str, Color32)] = &[
                        ("R",                     "Start recording",             p.rec),
                        ("S",                     "Stop recording",              p.muted),
                        ("Space",                 "Stop playback",               p.amber),
                        ("C",                     "Confirm / approve take",      p.play),
                        ("X",                     "Reject take",                 p.rec),
                        ("T",                     "Try again (re-record slot)",  p.amber),
                        ("P",                     "Play last segment / listen",  p.play),
                        ("O",                     "Retake review: play previous", p.mono),
                        ("N",                     "Jump to next flagged take",   p.rec),
                        ("Ctrl-Z",                "Undo",                        p.muted),
                        ("Ctrl-Shift-Z / Ctrl-Y", "Redo",                        p.muted),
                        ("Tab",                   "Show / hide script panel",    p.amber),
                        ("Up / Down",             "Script: prev / next paragraph", p.amber),
                        ("PgUp / PgDn",           "Script: back / forward 3",    p.amber),
                        ("[  ]",                  "Script: slower / faster",     p.amber),
                        ("A",                     "Script: auto-scroll on/off",  p.amber),
                        ("E",                     "Script: edit (Esc to finish)", p.amber),
                        ("?",                     "Toggle keybindings panel",    p.mono),
                        ("Esc",                   "Close any open panel",        p.dim),
                        ("click segment row",     "Expand / collapse panel",     p.blue),
                        ("dbl-click segment row", "Name / rename segment",       p.blue),
                        ("hover segment row",     "Reveal play / retry / del",   p.dim),
                        ("+ silence after",       "Insert silence (in expand)",  p.blue),
                        ("expand +",              "Lengthen silence segment",    p.blue),
                    ];

                    let scroll_h = card_h - 100.0;
                    egui::ScrollArea::vertical()
                        .max_height(scroll_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (key, desc, col) in keys {
                                ui.horizontal(|ui| {
                                    let (kr, _) = ui.allocate_exact_size(Vec2::new(170.0, 20.0), Sense::hover());
                                    ui.painter().text(
                                        Pos2::new(kr.min.x, kr.center().y), egui::Align2::LEFT_CENTER,
                                        *key, FontId::monospace(9.5), *col);
                                    ui.painter().text(
                                        Pos2::new(kr.max.x + 6.0, kr.center().y), egui::Align2::LEFT_CENTER,
                                        *desc, FontId::monospace(9.0), p.dim);
                                });
                                ui.add_space(4.0);
                            }
                        });

                    ui.add_space(6.0);
                    ui.add(egui::Separator::default());
                    ui.add_space(4.0);
                    ui.label(RichText::new("press ? or click outside to close")
                        .font(FontId::monospace(8.5))
                        .color(Color32::from_rgba_unmultiplied(p.text.r(), p.text.g(), p.text.b(), 50)));
                });
            });
    }

    // -- settings overlay ------------------------------------------------------
    fn draw_settings_overlay(&mut self, ctx: &egui::Context) {
        let p = &self.palette;
        egui::Area::new(egui::Id::new("settings_overlay"))
            .fixed_pos(Pos2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let screen = ctx.screen_rect();
                let (bg_rect, bg_resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(bg_rect, Rounding::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 200));
                if bg_resp.clicked() { self.show_settings = false; }

                let card_w = 520.0_f32;
                let card_h = (screen.height() - 60.0).min(540.0);
                let card   = Rect::from_center_size(screen.center(), Vec2::new(card_w, card_h));
                ui.painter().rect(card, Rounding::same(12.0), p.surf2, Stroke::new(1.0_f32, p.bordbr));

                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(card.shrink(24.0)), |ui| {
                    // -- title bar
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("⚙  SETTINGS")
                            .font(FontId::monospace(12.0)).color(p.text).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (r, resp) = ui.allocate_exact_size(Vec2::new(20.0, 20.0), Sense::click());
                            ui.painter().text(r.center(), egui::Align2::CENTER_CENTER,
                                "X", FontId::monospace(10.0), p.dim);
                            if resp.clicked() { self.show_settings = false; }
                        });
                    });
                    ui.add_space(6.0);
                    ui.add(egui::Separator::default());
                    ui.add_space(10.0);

                    egui::ScrollArea::vertical()
                        .max_height(card_h - 110.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                    // ── section: THEME ─────────────────────────────────────────
                    ui.label(RichText::new("THEME")
                        .font(FontId::monospace(9.0)).color(p.dim).strong());
                    ui.add_space(8.0);

                    // Theme swatches — two rows: DARK (top) and LIGHT (bottom).
                    // The closure is scoped so its immutable borrow of self.theme
                    // is released before we write self.theme = t below.
                    let swatch_w   = 82.0_f32;
                    let swatch_h   = 62.0_f32;
                    let swatch_gap = 8.0_f32;

                    let (dark_click, light_click) = {
                        // helper: draw one row of swatches, return clicked theme if any
                        let draw_swatch_row = |ui: &mut egui::Ui, kinds: &[ThemeKind]| -> Option<ThemeKind> {
                            let mut chosen = None;
                            ui.horizontal(|ui| {
                                for kind in kinds {
                                    let tp        = palette_for(kind);
                                    let is_active = &self.theme == kind;

                                    let (sw, sw_resp) = ui.allocate_exact_size(
                                        Vec2::new(swatch_w, swatch_h), Sense::click());

                                    // background card
                                    ui.painter().rect(sw, Rounding::same(7.0), tp.surf,
                                        Stroke::new(if is_active { 2.0_f32 } else { 1.0_f32 },
                                            if is_active              { tp.play   }
                                            else if sw_resp.hovered() { tp.bordbr }
                                            else                      { tp.border }));

                                    // colour preview strips (rec / play / amber)
                                    let strip_h = 10.0_f32;
                                    let strip_y = sw.min.y + 10.0;
                                    let strip_w = (swatch_w - 16.0) / 3.0;
                                    for (i, &col) in [tp.rec, tp.play, tp.amber].iter().enumerate() {
                                        let sx = sw.min.x + 8.0 + i as f32 * (strip_w + 2.0);
                                        ui.painter().rect_filled(
                                            Rect::from_min_size(Pos2::new(sx, strip_y),
                                                Vec2::new(strip_w, strip_h)),
                                            Rounding::same(2.0), col);
                                    }

                                    // BG tone bar
                                    ui.painter().rect_filled(
                                        Rect::from_min_size(
                                            Pos2::new(sw.min.x + 8.0, strip_y + strip_h + 4.0),
                                            Vec2::new(swatch_w - 16.0, 7.0)),
                                        Rounding::same(2.0), tp.bg);

                                    // active indicator dot
                                    if is_active {
                                        ui.painter().circle_filled(
                                            Pos2::new(sw.max.x - 10.0, sw.min.y + 10.0),
                                            4.0, tp.play);
                                    }

                                    // label
                                    ui.painter().text(
                                        Pos2::new(sw.center().x, sw.max.y - 11.0),
                                        egui::Align2::CENTER_CENTER,
                                        kind.label(), FontId::monospace(7.5),
                                        if is_active { tp.text } else { tp.dim });

                                    if sw_resp.clicked() { chosen = Some(kind.clone()); }
                                    ui.add_space(swatch_gap);
                                }
                            });
                            chosen
                        };

                        // ── Dark row ───────────────────────────────────────────
                        ui.label(RichText::new("DARK")
                            .font(FontId::monospace(8.0)).color(p.dim).strong());
                        ui.add_space(4.0);
                        let dc = draw_swatch_row(ui, ThemeKind::dark_themes());
                        ui.add_space(8.0);

                        // ── Light row ──────────────────────────────────────────
                        ui.label(RichText::new("LIGHT")
                            .font(FontId::monospace(8.0)).color(p.dim).strong());
                        ui.add_space(4.0);
                        let lc = draw_swatch_row(ui, ThemeKind::light_themes());

                        (dc, lc)
                    }; // closure dropped here — borrow on self.theme released

                    // apply whichever swatch (if any) was clicked this frame
                    if let Some(t) = dark_click.or(light_click) {
                        self.theme = t;
                    }

                    ui.add_space(14.0);
                    ui.add(egui::Separator::default());
                    ui.add_space(10.0);

                    // -- section: PLAYBACK --------------------------------------
                    ui.label(RichText::new("PLAYBACK")
                        .font(FontId::monospace(9.0)).color(p.dim).strong());
                    ui.add_space(8.0);

                    // auto-play on stop toggle
                    ui.horizontal(|ui| {
                        let on = self.settings.auto_play_on_stop;
                        if settings_checkbox(ui, p, on) {
                            self.settings.auto_play_on_stop = !on;
                        }
                        ui.add_space(8.0);
                        ui.label(RichText::new("Auto-play segment after stopping")
                            .font(FontId::monospace(9.5)).color(p.text));
                    });

                    ui.add_space(8.0);

                    // pre-roll (cueing) toggle + length
                    ui.horizontal(|ui| {
                        let on = self.settings.pre_roll_enabled;
                        if settings_checkbox(ui, p, on) {
                            self.settings.pre_roll_enabled = !on;
                        }
                        ui.add_space(8.0);
                        ui.label(RichText::new("Pre-roll before recording")
                            .font(FontId::monospace(9.5)).color(p.text));
                        ui.add_space(10.0);
                        ui.add_enabled(self.settings.pre_roll_enabled,
                            egui::DragValue::new(&mut self.settings.pre_roll_secs)
                                .range(0.5_f32..=15.0).speed(0.1).suffix(" s").fixed_decimals(1));
                    });
                    ui.label(RichText::new(
                        "  plays the end of the preceding audio, then recording starts automatically")
                        .font(FontId::monospace(8.0)).color(p.dim));

                    ui.add_space(8.0);

                    // trim preview duration
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Trim preview duration")
                            .font(FontId::monospace(9.5)).color(p.text));
                        ui.add_space(10.0);
                        ui.add(egui::DragValue::new(&mut self.settings.trim_preview_secs)
                            .range(0.5_f32..=30.0).speed(0.1).suffix(" s").fixed_decimals(1));
                        ui.add_space(6.0);
                        ui.label(RichText::new("(seconds played when previewing a trim edge)")
                            .font(FontId::monospace(8.0)).color(p.dim));
                    });

                    ui.add_space(14.0);
                    ui.add(egui::Separator::default());
                    ui.add_space(10.0);

                    // -- section: SCRIPT ----------------------------------------
                    ui.label(RichText::new("SCRIPT")
                        .font(FontId::monospace(9.0)).color(p.dim).strong());
                    ui.add_space(8.0);

                    ui.horizontal(|ui| {
                        let on = self.settings.script_auto_advance;
                        if settings_checkbox(ui, p, on) {
                            self.settings.script_auto_advance = !on;
                        }
                        ui.add_space(8.0);
                        ui.label(RichText::new("Follow takes (confirm = next paragraph)")
                            .font(FontId::monospace(9.5)).color(p.text));
                    });
                    ui.label(RichText::new(
                        "  reject / try again jumps back to the start of the paragraph")
                        .font(FontId::monospace(8.0)).color(p.dim));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let on = self.settings.script_auto_label;
                        if settings_checkbox(ui, p, on) {
                            self.settings.script_auto_label = !on;
                        }
                        ui.add_space(8.0);
                        ui.label(RichText::new("Name confirmed segments after the script line")
                            .font(FontId::monospace(9.5)).color(p.text));
                    });

                    ui.add_space(14.0);
                    ui.add(egui::Separator::default());
                    ui.add_space(10.0);

                    // -- section: PATHS -----------------------------------------
                    ui.label(RichText::new("PATHS")
                        .font(FontId::monospace(9.0)).color(p.dim).strong());
                    ui.add_space(8.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Default export directory")
                            .font(FontId::monospace(9.5)).color(p.text));
                        ui.add_space(8.0);

                        let dir_label = self.settings.default_export_dir.clone()
                            .unwrap_or_else(|| "(same as project)".to_string());
                        let max_chars = 28_usize;
                        let truncated = if dir_label.len() > max_chars {
                            format!("…{}", &dir_label[dir_label.len() - max_chars..])
                        } else { dir_label.clone() };

                        let (dir_r, _) = ui.allocate_exact_size(Vec2::new(200.0, 18.0), Sense::hover());
                        ui.painter().rect(dir_r, Rounding::same(3.0), p.surf3,
                            Stroke::new(1.0_f32, p.border));
                        ui.painter().text(
                            Pos2::new(dir_r.min.x + 6.0, dir_r.center().y),
                            egui::Align2::LEFT_CENTER,
                            &truncated, FontId::monospace(7.5), p.dim);

                        ui.add_space(6.0);

                        let (btn_r, btn_resp) = ui.allocate_exact_size(
                            Vec2::new(68.0, 18.0), Sense::click());
                        let bh = btn_resp.hovered();
                        ui.painter().rect(btn_r, Rounding::same(3.0),
                            if bh { Color32::from_rgba_unmultiplied(p.blue.r(), p.blue.g(), p.blue.b(), 30) }
                            else { p.surf2 },
                            Stroke::new(1.0_f32, if bh { p.blue } else { p.border }));
                        ui.painter().text(btn_r.center(), egui::Align2::CENTER_CENTER,
                            "CHANGE...", FontId::monospace(7.5), if bh { p.blue } else { p.dim });
                        if btn_resp.clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.settings.default_export_dir =
                                    Some(dir.to_string_lossy().to_string());
                            }
                        }

                        // clear button (only when a path is set)
                        if self.settings.default_export_dir.is_some() {
                            ui.add_space(4.0);
                            let (clr_r, clr_resp) = ui.allocate_exact_size(
                                Vec2::new(30.0, 18.0), Sense::click());
                            let ch = clr_resp.hovered();
                            ui.painter().rect(clr_r, Rounding::same(3.0),
                                if ch { Color32::from_rgba_unmultiplied(p.rec.r(), p.rec.g(), p.rec.b(), 30) }
                                else { p.surf2 },
                                Stroke::new(1.0_f32, if ch { p.rec } else { p.border }));
                            ui.painter().text(clr_r.center(), egui::Align2::CENTER_CENTER,
                                "CLR", FontId::monospace(7.5), if ch { p.rec } else { p.dim });
                            if clr_resp.clicked() {
                                self.settings.default_export_dir = None;
                            }
                        }
                    });

                    }); // end settings ScrollArea

                    ui.add_space(10.0);
                    ui.add(egui::Separator::default());
                    ui.add_space(6.0);
                    ui.label(RichText::new("press Esc or click outside to close")
                        .font(FontId::monospace(8.5))
                        .color(Color32::from_rgba_unmultiplied(p.text.r(), p.text.g(), p.text.b(), 50)));
                });
            });
    }

    // -- keyboard shortcuts ----------------------------------------------------
    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        if self.show_close_confirm { return; } // the quit dialog owns the keyboard
        // extract all recorder state BEFORE entering ctx.input().
        //
        // DEADLOCK FIX - ctx.input() acquires egui's internal read-lock
        // the audio thread calls on_new_data() (ctx.request_repaint()) while
        // holding the recorder mutex, which also needs egui's lock
        // if holding the recorder mutex inside ctx.input():
        //   GUI thread: egui lock held -> waiting for recorder mutex
        //   Audio thread: recorder mutex held -> waiting for egui lock
        // -> deadlock. Reading recorder state first, then dropping the mutex
        // before ctx.input(), breaks the cycle entirely.
        let (state_str, playing, count, comparing) = {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            let s = state_label(&rec);
            (s, rec.playback_state == PlaybackState::Playing, rec.get_segment_count(),
             rec.retake_original().is_some())
        }; // recorder mutex fully released here

        // typing a segment label: letters must not fire R / S / C / P ... shortcuts
        if self.rename_idx.is_some() && ctx.wants_keyboard_input() { return; }
        // typing in the script editor: same rule
        if self.script.borrow().editing && ctx.wants_keyboard_input() { return; }

        // script hotkeys: Tab, arrows, [ ], A, E
        if !self.show_settings && !self.show_keybindings {
            self.handle_script_keys(ctx);
        }

        // handled after the closure, since it locks the recorder
        let mut jump_to_flagged = false;
        let mut play_previous = false;

        ctx.input(|i| {
            // no recorder access inside this closure no deadlock possible.
            let ctrl = i.modifiers.ctrl || i.modifiers.command;

            // Esc closes whichever overlay is open (settings takes priority)
            if i.key_pressed(egui::Key::Escape) {
                if self.show_settings    { self.show_settings    = false; return; }
                if self.show_keybindings { self.show_keybindings = false; return; }
            }

            // Block game keys while any overlay is visible
            if self.show_settings || self.show_keybindings {
                if i.key_pressed(egui::Key::Questionmark) {
                    self.show_keybindings = !self.show_keybindings;
                    self.show_settings = false;
                }
                return;
            }

            if i.key_pressed(egui::Key::Questionmark) {
                self.show_keybindings = !self.show_keybindings;
                self.show_settings = false;
            }

            if i.key_pressed(egui::Key::R) && !ctrl && state_str == "idle" && !playing {
                self.handle_command(Command::StartRecording);
            }
            // Space stops playback from anywhere — no state restriction needed
            // since StopPlayback is a no-op when nothing is playing
            if i.key_pressed(egui::Key::Space) && playing {
                self.handle_command(Command::StopPlayback);
            }
            if i.key_pressed(egui::Key::S) && (state_str == "recording" || state_str == "cueing") {
                self.handle_command(Command::StopRecording);
            }
            if i.key_pressed(egui::Key::C) && state_str == "reviewing" && !playing {
                self.handle_command(Command::Approve);
            }
            if i.key_pressed(egui::Key::X) && state_str == "reviewing" && !playing {
                self.handle_command(Command::Reject);
            }
            if i.key_pressed(egui::Key::T) && state_str == "reviewing" && !playing {
                self.handle_command(Command::RetryCurrentTake);
            }
            if i.key_pressed(egui::Key::P) {
                if state_str == "reviewing" { self.play_current_segment(); }
                else if count > 0 && !playing {
                    self.handle_command(Command::PlaySegment(count - 1));
                }
            }
            if i.key_pressed(egui::Key::O) && !ctrl && comparing && !playing {
                play_previous = true;
            }
            if i.key_pressed(egui::Key::N) && !ctrl && state_str == "idle" && !playing
                && !self.minimal_mode // minimal mode has no segment list
            {
                jump_to_flagged = true;
            }
            if ctrl && i.key_pressed(egui::Key::Z) && !i.modifiers.shift
                && state_str == "idle" && !playing
            {
                self.handle_command(Command::Undo);
            }
            if ctrl && (i.key_pressed(egui::Key::Y)
                || (i.modifiers.shift && i.key_pressed(egui::Key::Z)))
                && state_str == "idle" && !playing
            {
                self.handle_command(Command::Redo);
            }
        });

        if jump_to_flagged { self.jump_to_next_flagged(); }
        if play_previous { self.play_previous_segment(); }
    }

    fn draw_minimal_mode(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        let p = self.palette.clone(); // copy, so the A/B panel can borrow self mutably

        // snapshot state (lock & drop)
        let (state_str, is_playing, cur_samples, sample_rate, comparing) = {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            let s = state_label(&rec);
            let ip = rec.playback_state == PlaybackState::Playing;
            let cs = rec.current.as_ref().map(|c| c.samples.len()).unwrap_or(0);
            (s, ip, cs, rec.project.sample_rate, rec.retake_original().is_some())
        };

        let secs = cur_samples as f32 / sample_rate.max(1) as f32;
        let timer_str = if state_str != "idle" {
            format!(
                "{:02}:{:02}.{:02}",
                (secs / 60.0) as u32,
                (secs % 60.0) as u32,
                ((secs % 1.0) * 100.0) as u32
            )
        } else {
            "00:00.00".into()
        };

        ui.vertical_centered(|ui| {
            ui.add_space(if comparing { 8.0 } else { 48.0 });

            // Timer
            let timer_color = match state_str {
                "recording"               => p.rec,
                "cueing"                  => p.amber,
                "reviewing" if is_playing => p.amber,
                "reviewing"               => p.text,
                _                         => p.dim,
            };
            ui.label(
                RichText::new(&timer_str)
                    .font(FontId::monospace(64.0))
                    .color(timer_color),
            );

            ui.add_space(10.0);

            // Status hint
            let hint = match state_str {
                "recording"               => "S to stop",
                "cueing"                  => "pre-roll ...  SPACE to skip  ·  S to cancel",
                "reviewing" if is_playing => "playing back ...",
                "reviewing" if comparing  => "O previous  ·  P new  ·  C confirm  ·  X keep prev  ·  T retry",
                "reviewing"               => "C confirm  ·  X reject  ·  T retry",
                _                         => "R to record",
            };
            ui.label(
                RichText::new(hint)
                    .font(FontId::monospace(10.0))
                    .color(p.dim),
            );

            ui.add_space(if comparing { 12.0 } else { 28.0 });

            // Waveform slot, painted only when there is data.
            // The A/B panel takes its place while a retake is under review
            if comparing { self.draw_ab_compare(ui, _ctx); }
            let wf_h = if comparing { 0.0_f32 } else { 54.0 };
            let (wf_rect, _) = ui.allocate_exact_size(
                Vec2::new(ui.available_width(), wf_h),
                Sense::hover(),
            );

            if !comparing && !self.live_peaks.is_empty() && state_str != "idle" {
                let wf_color = if state_str == "recording" { p.rec } else { p.amber };
                let n       = self.live_peaks.len();
                let bar_w   = wf_rect.width() / n as f32;
                let cy      = wf_rect.center().y;
                let half_h  = wf_h * 0.46;

                for (i, &peak) in self.live_peaks.iter().enumerate() {
                    let x       = wf_rect.min.x + i as f32 * bar_w;
                    let display = if peak < 1e-6 {
                        0.0
                    } else {
                        ((20.0 * peak.log10() + 60.0) / 60.0).clamp(0.0, 1.0)
                    };
                    let bar_h   = (display * half_h * 2.0).max(1.5);
                    let bar_rect = Rect::from_center_size(
                        Pos2::new(x + bar_w * 0.5, cy),
                        Vec2::new((bar_w - 0.8).max(0.5), bar_h),
                    );
                    let alpha = ((display * 180.0) + 40.0).min(255.0) as u8;
                    ui.painter().rect_filled(
                        bar_rect,
                        Rounding::ZERO,
                        Color32::from_rgba_unmultiplied(
                            wf_color.r(), wf_color.g(), wf_color.b(), alpha,
                        ),
                    );
                }
            }

            ui.add_space(if comparing { 14.0 } else { 32.0 });

            // primary action circle
            let btn_size = if comparing { 110.0_f32 } else { 160.0 };
            let (rect, resp) = ui.allocate_exact_size(
                Vec2::new(btn_size, btn_size),
                Sense::click(),
            );
            let hov = resp.hovered();

            let (btn_label, btn_col, font_size) = match state_str {
                "recording"               => ("STOP", p.rec,   22.0_f32),
                "cueing"                  => ("■",    p.amber, 30.0),
                "reviewing" if is_playing => ("■",    p.amber, 30.0),
                "reviewing"               => ("▶",    p.play,  30.0),
                _                         => ("REC",  p.rec,   26.0),
            };

            let fill = if hov {
                Color32::from_rgba_unmultiplied(btn_col.r(), btn_col.g(), btn_col.b(), 38)
            } else {
                p.surf2
            };
            ui.painter().circle_filled(rect.center(), btn_size / 2.0, fill);
            ui.painter().circle_stroke(
                rect.center(),
                btn_size / 2.0,
                Stroke::new(2.0_f32, if hov { btn_col } else { p.border }),
            );
            // Nudge the play triangle slightly right so it looks visually centred
            let label_offset = if btn_label == "▶" { Vec2::new(3.0, 0.0) } else { Vec2::ZERO };
            ui.painter().text(
                rect.center() + label_offset,
                egui::Align2::CENTER_CENTER,
                btn_label,
                FontId::monospace(font_size),
                btn_col,
            );

            if resp.clicked() {
                match state_str {
                    "idle"      => self.handle_command(Command::StartRecording),
                    "recording" => self.handle_command(Command::StopRecording),
                    "cueing"    => self.handle_command(Command::StopPlayback), // skip the cue
                    "reviewing" => {
                        if is_playing { self.handle_command(Command::StopPlayback); }
                        else          { self.play_current_segment(); }
                    }
                    _ => {}
                }
            }

            ui.add_space(if comparing { 14.0 } else { 28.0 });

            // Review action row
            let row_h = 44.0_f32;
            let row_w = ui.available_width();
            let (row_rect, _) = ui.allocate_exact_size(
                Vec2::new(row_w, row_h),
                Sense::hover(),
            );

            if state_str == "reviewing" && !is_playing {
                let gap   = 8.0_f32;
                let btn_w = (row_w - gap * 2.0) / 3.0;

                // Reject
                let reject_rect = Rect::from_min_size(
                    row_rect.min,
                    Vec2::new(btn_w, row_h),
                );
                let rr = ui.interact(reject_rect, ui.id().with("min_reject"), Sense::click());
                let rh = rr.hovered();
                ui.painter().rect(
                    reject_rect, Rounding::same(8.0),
                    if rh { Color32::from_rgba_unmultiplied(p.rec.r(), p.rec.g(), p.rec.b(), 22) }
                    else  { Color32::TRANSPARENT },
                    Stroke::new(1.0_f32, if rh { p.rec } else { p.border }),
                );
                ui.painter().text(reject_rect.center(), egui::Align2::CENTER_CENTER,
                    if comparing { "✖  KEEP PREV" } else { "✖  REJECT" }, FontId::monospace(11.0),
                    if rh { p.rec } else { p.muted });

                // Retry (centre)
                let retry_rect = Rect::from_min_size(
                    Pos2::new(row_rect.min.x + btn_w + gap, row_rect.min.y),
                    Vec2::new(btn_w, row_h),
                );
                let tr = ui.interact(retry_rect, ui.id().with("min_retry"), Sense::click());
                let th = tr.hovered();
                ui.painter().rect(
                    retry_rect, Rounding::same(8.0),
                    if th { Color32::from_rgba_unmultiplied(p.muted.r(), p.muted.g(), p.muted.b(), 18) }
                    else  { Color32::TRANSPARENT },
                    Stroke::new(1.0_f32, if th { p.dim } else { p.border }),
                );
                ui.painter().text(retry_rect.center(), egui::Align2::CENTER_CENTER,
                    "↺  RETRY", FontId::monospace(11.0),
                    if th { p.text } else { p.muted });

                // Confirm
                let confirm_rect = Rect::from_min_size(
                    Pos2::new(row_rect.min.x + (btn_w + gap) * 2.0, row_rect.min.y),
                    Vec2::new(btn_w, row_h),
                );
                let cr = ui.interact(confirm_rect, ui.id().with("min_confirm"), Sense::click());
                let ch = cr.hovered();
                ui.painter().rect(
                    confirm_rect, Rounding::same(8.0),
                    if ch { Color32::from_rgba_unmultiplied(p.play.r(), p.play.g(), p.play.b(), 22) }
                    else  { Color32::TRANSPARENT },
                    Stroke::new(1.0_f32, if ch { p.play } else { p.border }),
                );
                ui.painter().text(confirm_rect.center(), egui::Align2::CENTER_CENTER,
                    if comparing { "✔  CONFIRM (NEW)" } else { "✔  CONFIRM" }, FontId::monospace(11.0),
                    if ch { p.play } else { p.muted });

                if rr.clicked() { self.handle_command(Command::Reject); }
                if tr.clicked() { self.handle_command(Command::RetryCurrentTake); }
                if cr.clicked() { self.handle_command(Command::Approve); }
            }
        });
    }
}

// -- closing the window with unsaved work -------------------------------------------
impl RecorderApp {
    // true when closing would lose something: a project that was never saved but has
    // segments or a script, or a take that is still waiting for review
    fn close_needs_confirm(&self) -> bool {
        let script_written = !self.script.borrow().text.trim().is_empty();
        let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
        let unsaved_project = rec.save_path.is_none()
            && (rec.get_segment_count() > 0 || script_written);
        let take_in_flight = rec.current.is_some() || !matches!(rec.state, AppState::Idle);
        unsaved_project || take_in_flight
    }

    // an already-saved project only needs its last script edits written out
    fn flush_script_to_project(&mut self) {
        let mut sc = self.script.borrow_mut();
        if !sc.dirty { return; }
        let mut rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
        rec.script = sc.text.clone();
        sc.synced_rev = sc.revision;
        rec.save_to_disk(); // no-op for a project without a save path
        sc.dirty = false;
    }

    fn quit_now(&mut self, ctx: &egui::Context) {
        self.allow_close = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn draw_close_confirm(&mut self, ctx: &egui::Context) {
        // what exactly would be lost, to say it plainly
        let (segs, has_script, never_saved, take_pending) = {
            let script_written = !self.script.borrow().text.trim().is_empty();
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            (rec.get_segment_count(), script_written, rec.save_path.is_none(),
             rec.current.is_some() || !matches!(rec.state, AppState::Idle))
        };
        let mut parts: Vec<String> = Vec::new();
        if never_saved && segs > 0 {
            parts.push(format!("{} recorded segment{}", segs, if segs == 1 { "" } else { "s" }));
        }
        if never_saved && has_script { parts.push("your script".to_string()); }
        if take_pending { parts.push("the take in progress".to_string()); }
        let what = match parts.len() {
            0 => "your work".to_string(),
            1 => parts[0].clone(),
            n => format!("{} and {}", parts[..n - 1].join(", "), parts[n - 1]),
        };
        let can_save_first = never_saved && (segs > 0 || has_script);

        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let p = &self.palette;
        let mut action: Option<u8> = None; // 0 cancel, 1 save as, 2 quit

        egui::Area::new(egui::Id::new("close_confirm"))
            .fixed_pos(Pos2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let screen = ctx.screen_rect();
                let (bg_rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(bg_rect, Rounding::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 200));

                let card = Rect::from_center_size(screen.center(),
                    Vec2::new(440.0_f32.min(screen.width() - 32.0), 214.0));
                ui.painter().rect(card, Rounding::same(12.0), p.surf2, Stroke::new(1.0_f32, p.bordbr));

                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(card.shrink(24.0)), |ui| {
                    ui.label(RichText::new("QUIT PARTS OF SPEECH?")
                        .font(FontId::monospace(12.0)).color(p.text).strong());
                    ui.add_space(12.0);
                    ui.label(RichText::new(if never_saved {
                        format!("This project hasn't been saved. Quitting now will lose {}.", what)
                    } else {
                        format!("Quitting now will lose {}.", what)
                    }).font(FontId::proportional(14.0)).color(p.dim));
                    ui.add_space(22.0);

                    ui.horizontal(|ui| {
                        let btn = |ui: &mut egui::Ui, label: &str, w: f32, col: Color32, fill: bool| -> bool {
                            let (r, resp) = ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::click());
                            let hov = resp.hovered();
                            let bg = if fill { Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), if hov { 60 } else { 36 }) }
                                     else if hov { p.surf3 } else { p.surf };
                            ui.painter().rect(r, Rounding::same(7.0), bg,
                                Stroke::new(1.0_f32, if fill || hov { col } else { p.border }));
                            ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, label,
                                FontId::monospace(9.5), if fill || hov { col } else { p.dim });
                            resp.clicked()
                        };
                        if can_save_first && btn(ui, "SAVE AS…", 100.0, p.play, true) { action = Some(1); }
                        if btn(ui, "QUIT WITHOUT SAVING", 170.0, p.rec, true) { action = Some(2); }
                        if btn(ui, "CANCEL", 80.0, p.text, false) { action = Some(0); }
                    });
                    ui.add_space(12.0);
                    ui.label(RichText::new("Esc to cancel")
                        .font(FontId::monospace(8.5))
                        .color(Color32::from_rgba_unmultiplied(p.text.r(), p.text.g(), p.text.b(), 50)));
                });
            });

        if esc { action = Some(0); }
        match action {
            Some(0) => self.show_close_confirm = false,
            Some(1) => {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Project File", &["bin"])
                    .save_file()
                {
                    self.handle_command(Command::SaveProjectAs(path.to_string_lossy().to_string()));
                    // stay open if the save failed
                    let saved = self.recorder.lock().unwrap_or_else(|e| e.into_inner()).save_error().is_none();
                    if saved { self.quit_now(ctx); }
                } // dialog cancelled: stay on the confirm card
            }
            Some(2) => self.quit_now(ctx),
            _ => {}
        }
    }
}
