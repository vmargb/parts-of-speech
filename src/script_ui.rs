// Teleprompter UI: the right-hand SCRIPT panel, the smooth-scrolling prompter
// view, the editor, and the script hotkeys. Logic is in script.rs

use eframe::egui::{
    self, text::{LayoutJob, TextFormat}, Align, Color32, FontId, Key, Modifiers, Pos2, Rect,
    RichText, Rounding, Sense, Stroke, Vec2,
};

use crate::script::{fmt_mmss, Block, BlockKind, PromptLayout, ScriptState, ScrollMode};
use crate::state::AppState;
use crate::themes::Palette;
use crate::RecorderApp;

const PAD_X: f32 = 26.0;
const MIN_WINDOW_W: f32 = 1000.0; // grow the window to this when the panel opens
const WPM_RANGE: (f32, f32) = (60.0, 300.0);
const FONT_RANGE: (f32, f32) = (18.0, 64.0);

// -- small helpers -------------------------------------------------------------

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

// vertical gradient quad, used to fade the prompter text in and out at the edges
fn fade(painter: &egui::Painter, r: Rect, top: Color32, bottom: Color32) {
    let mut m = egui::Mesh::default();
    m.colored_vertex(r.left_top(), top);
    m.colored_vertex(r.right_top(), top);
    m.colored_vertex(r.right_bottom(), bottom);
    m.colored_vertex(r.left_bottom(), bottom);
    m.add_triangle(0, 1, 2);
    m.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(m));
}

fn tiny_btn(ui: &mut egui::Ui, p: &Palette, id: &str, label: &str, w: f32, h: f32,
            accent: Color32, active: bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    let hov = resp.hovered();
    ui.painter().rect(r, Rounding::same(5.0),
        if active { with_alpha(accent, 34) } else if hov { with_alpha(accent, 22) } else { p.surf2 },
        Stroke::new(1.0_f32, if active || hov { accent } else { p.border }));
    ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, label,
        FontId::monospace(9.0), if active || hov { accent } else { p.dim });
    let _ = id;
    resp.clicked()
}

// segmented control. Returns the index clicked this frame
fn segmented(ui: &mut egui::Ui, p: &Palette, id: &str, labels: &[&str], active: usize,
             w_each: f32, h: f32, accent: Color32) -> Option<usize> {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w_each * labels.len() as f32, h), Sense::hover());
    ui.painter().rect(rect, Rounding::same(6.0), p.surf2, Stroke::new(1.0_f32, p.border));
    let mut clicked = None;
    for (i, l) in labels.iter().enumerate() {
        let r = Rect::from_min_size(Pos2::new(rect.min.x + w_each * i as f32, rect.min.y), Vec2::new(w_each, h));
        let resp = ui.interact(r, ui.id().with((id, i)), Sense::click());
        let on = i == active;
        if on {
            ui.painter().rect(r.shrink(2.0), Rounding::same(4.0), with_alpha(accent, 40),
                Stroke::new(1.0_f32, accent));
        }
        ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, *l, FontId::monospace(8.5),
            if on { accent } else if resp.hovered() { p.text } else { p.dim });
        if resp.clicked() { clicked = Some(i); }
    }
    clicked
}

// -- block rendering -----------------------------------------------------------

struct Paint {
    base: Color32,
    emph: Color32,
    read: Color32,        // already-spoken words in the active block
    cur_fg: Color32,
    cur_bg: Color32,
    read_words: usize,
    cur_word: Option<usize>,
}

fn block_job(blk: &Block, font_px: f32, wrap_w: f32, paint: &Paint) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_w;
    let (font, lh, italics, spacing) = match blk.kind {
        BlockKind::Body => (FontId::proportional(font_px), font_px * 1.38, false, 0.0),
        BlockKind::Heading(l) => {
            let s = (font_px * match l { 1 => 0.60, 2 => 0.50, _ => 0.42 }).max(11.0);
            (FontId::monospace(s), s * 1.45, false, 2.0)
        }
        BlockKind::Note => {
            let s = (font_px * 0.56).max(11.0);
            (FontId::proportional(s), s * 1.4, true, 0.0)
        }
    };
    let heading = matches!(blk.kind, BlockKind::Heading(_));
    let mut word_idx = 0usize;
    for span in &blk.spans {
        let text = if heading { span.text.to_uppercase() } else { span.text.clone() };
        for tok in text.split_inclusive(char::is_whitespace) {
            let is_word = tok.chars().any(|c| !c.is_whitespace());
            let (color, bg) = if blk.kind == BlockKind::Body && is_word {
                if word_idx < paint.read_words { (paint.read, Color32::TRANSPARENT) }
                else if Some(word_idx) == paint.cur_word { (paint.cur_fg, paint.cur_bg) }
                else if span.bold { (paint.emph, Color32::TRANSPARENT) }
                else { (paint.base, Color32::TRANSPARENT) }
            } else {
                (paint.base, Color32::TRANSPARENT)
            };
            if is_word { word_idx += 1; }
            job.append(tok, 0.0, TextFormat {
                font_id: font.clone(),
                color,
                background: bg,
                italics,
                extra_letter_spacing: spacing,
                line_height: Some(lh),
                ..Default::default()
            });
        }
    }
    job
}

fn gap_for(font_px: f32) -> f32 { font_px * 0.95 }

fn ensure_layout(ui: &egui::Ui, sc: &mut ScriptState, wrap_w: f32, font_px: f32) {
    let key = (wrap_w.round() as i32, font_px.round() as i32, sc.revision);
    if sc.layout.key == key && sc.layout.tops.len() == sc.blocks.len() { return; }
    let dummy = Paint {
        base: Color32::WHITE, emph: Color32::WHITE, read: Color32::WHITE,
        cur_fg: Color32::WHITE, cur_bg: Color32::TRANSPARENT, read_words: 0, cur_word: None,
    };
    let gap = gap_for(font_px);
    let mut tops = Vec::with_capacity(sc.blocks.len());
    let mut heights = Vec::with_capacity(sc.blocks.len());
    let mut y = 0.0_f32;
    for b in &sc.blocks {
        let galley = ui.fonts(|f| f.layout_job(block_job(b, font_px, wrap_w, &dummy)));
        let h = galley.size().y.max(1.0);
        tops.push(y);
        heights.push(h);
        y += h + gap;
    }
    sc.layout = PromptLayout { key, tops, heights };
}

// the scrolling prompter itself
fn paint_prompter(ui: &mut egui::Ui, p: &Palette, sc: &mut ScriptState, rect: Rect, font_px: f32) {
    let id = ui.id().with("prompter");
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, Rounding::same(8.0), p.bg);

    if sc.blocks.is_empty() {
        painter.text(rect.center() - Vec2::new(0.0, 10.0), egui::Align2::CENTER_CENTER,
            "No script loaded", FontId::proportional(17.0), p.dim);
        painter.text(rect.center() + Vec2::new(0.0, 14.0), egui::Align2::CENTER_CENTER,
            "press E to write or paste  ·  or drop a .txt / .md file here",
            FontId::monospace(9.0), p.muted);
        painter.rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0_f32, p.border));
        return;
    }

    let wrap_w = (rect.width() - PAD_X * 2.0 - 6.0).max(80.0);
    ensure_layout(ui, sc, wrap_w, font_px);

    // -- input: wheel / drag scrub, click to jump -------------------------------
    let cur_y = sc.y_of(sc.view_pos);
    let (wheel, drag) = (ui.input(|i| i.smooth_scroll_delta.y), resp.drag_delta().y);
    let scrub = if resp.hovered() || resp.dragged() { wheel + drag } else { 0.0 };
    if scrub != 0.0 {
        let np = sc.pos_of((cur_y - scrub).max(0.0));
        sc.pos = np;
        sc.view_pos = np;
    }
    let reading_y = rect.height() * 0.34;
    let scroll = sc.y_of(sc.view_pos) - reading_y;

    if resp.clicked() {
        if let Some(pt) = resp.interact_pointer_pos() {
            let content_y = (pt.y - rect.top()) + scroll;
            let i = sc.layout.tops.partition_point(|&t| t <= content_y).saturating_sub(1);
            sc.jump_to_block(i);
        }
    }

    // -- paint blocks ------------------------------------------------------------
    let active = sc.block_at(sc.pos);
    let accent = if sc.recording { p.rec } else if sc.moving { p.play } else { p.amber };
    let first = sc.layout.tops.iter().zip(&sc.layout.heights)
        .position(|(t, h)| t + h >= scroll - 8.0).unwrap_or(0);

    for i in first..sc.blocks.len() {
        let top = rect.top() + sc.layout.tops[i] - scroll;
        let h = sc.layout.heights[i];
        if top > rect.bottom() + 8.0 { break; }

        let blk = &sc.blocks[i];
        let is_active = i == active;
        let (base, read) = if is_active {
            (p.text, mix(p.text, p.bg, 0.62))
        } else if i < active {
            let c = mix(p.text, p.bg, 0.66);
            (c, c)
        } else {
            let c = mix(p.text, p.bg, 0.08);
            (c, c)
        };
        let base = match blk.kind {
            BlockKind::Heading(_) => if i < active { mix(p.amber, p.bg, 0.6) } else { p.amber },
            BlockKind::Note       => if i < active { mix(p.blue, p.bg, 0.6) } else { mix(p.blue, p.text, 0.15) },
            BlockKind::Body       => base,
        };
        let (read_words, cur_word) = if is_active && blk.kind == BlockKind::Body {
            let k = (sc.pos - blk.start).max(0.0) as usize;
            (k, if sc.moving { Some(k) } else { None })
        } else { (0, None) };
        let paint = Paint {
            base,
            emph: mix(p.amber, base, 0.25),
            read,
            cur_fg: p.text,
            cur_bg: with_alpha(accent, 70),
            read_words,
            cur_word,
        };
        let galley = ui.fonts(|f| f.layout_job(block_job(blk, font_px, wrap_w, &paint)));
        painter.galley(Pos2::new(rect.left() + PAD_X, top), galley, base);

        if is_active && blk.kind == BlockKind::Body {
            let bar = Rect::from_min_max(
                Pos2::new(rect.left() + 11.0, top + 2.0),
                Pos2::new(rect.left() + 14.0, top + h - 2.0));
            painter.rect_filled(bar, Rounding::same(2.0), accent);
        }
    }

    // -- reading line markers + edge fades ---------------------------------------
    let ry = rect.top() + reading_y;
    painter.text(Pos2::new(rect.left() + 4.0, ry), egui::Align2::LEFT_CENTER, "▸",
        FontId::monospace(11.0), with_alpha(accent, 150));
    painter.text(Pos2::new(rect.right() - 4.0, ry), egui::Align2::RIGHT_CENTER, "◂",
        FontId::monospace(11.0), with_alpha(accent, 150));

    let clear = with_alpha(p.bg, 0);
    fade(&painter, Rect::from_min_size(rect.min + Vec2::new(1.0, 1.0), Vec2::new(rect.width() - 2.0, 54.0)),
        p.bg, clear);
    fade(&painter, Rect::from_min_max(Pos2::new(rect.min.x + 1.0, rect.max.y - 96.0),
        Pos2::new(rect.max.x - 1.0, rect.max.y - 1.0)), clear, p.bg);
    painter.rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0_f32, p.border));
}

// -- RecorderApp integration ---------------------------------------------------

impl RecorderApp {
    // once per frame, before drawing: advance the script, handle file drops,
    // grow / restore the window when the panel is opened / closed
    pub fn script_tick(&mut self, ctx: &egui::Context) {
        // read recorder state first and drop the lock before touching egui (deadlock rule)
        let seen_gen = self.script.borrow().seen_gen;
        let (recording, gen2, rec_block, loaded) = {
            let rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            (
                matches!(rec.state, AppState::Recording) && !rec.pre_rolling,
                rec.script_gen,
                rec.script_block,
                // a project was just loaded (or the legacy script migrated): take its script
                (rec.script_gen != seen_gen).then(|| (rec.script.clone(), rec.script_block)),
            )
        };
        let now = self.frame_time;
        let dropped: Vec<std::path::PathBuf> = ctx.input(|i| {
            i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect()
        });
        let screen_w = ctx.screen_rect().width();
        let screen_h = ctx.screen_rect().height();

        let open = self.settings.script_open;
        let mut sc = self.script.borrow_mut();

        if let Some((text, block)) = loaded {
            sc.set_text(text);
            sc.jump_to_block(block);
            sc.view_pos = sc.pos;
            sc.running = false;
            sc.editing = false;
            sc.file_name = None;
            sc.dirty = false;
            sc.seen_gen = gen2;
            sc.synced_rev = sc.revision;
        }

        if let Some(path) = dropped.into_iter().find(|p| {
            matches!(p.extension().and_then(|e| e.to_str()).map(|s| s.to_lowercase()).as_deref(),
                     Some("txt") | Some("md") | Some("markdown"))
        }) {
            sc.load_file(&path, now);
            self.settings.script_open = true;
        }

        // window sizing on open / close
        if open != sc.last_open {
            if open && screen_w < MIN_WINDOW_W {
                sc.restore_width = Some(screen_w);
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(MIN_WINDOW_W, screen_h)));
            } else if !open {
                if let Some(w) = sc.restore_width.take() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(w, screen_h)));
                }
            }
            sc.last_open = open;
        }

        let animating = sc.tick(now, self.settings.script_wpm, self.settings.script_mode, recording);
        let b = sc.block_at(sc.pos);

        // keep the project's copy of the script current (cheap, in memory) and write the
        // project file when editing is done
        if sc.synced_rev != sc.revision || sc.flush_ready || b != rec_block {
            let mut rec = self.recorder.lock().unwrap_or_else(|e| e.into_inner());
            if sc.synced_rev != sc.revision {
                rec.script = sc.text.clone();
                sc.synced_rev = sc.revision;
            }
            rec.script_block = b;
            if sc.flush_ready && !matches!(rec.state, AppState::Recording) {
                rec.save_to_disk();
                sc.dirty = false;
                sc.edited_at = None;
                sc.flush_ready = false;
            }
        }
        drop(sc);

        if animating {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    // script hotkeys. Called only when no overlay is open and no text field has focus
    pub fn handle_script_keys(&mut self, ctx: &egui::Context) {
        let open = self.settings.script_open;
        let editing = self.script.borrow().editing;
        let none = Modifiers::NONE;

        let (tab, up, down, pgup, pgdn, slower, faster, auto, edit) = ctx.input_mut(|i| (
            i.consume_key(none, Key::Tab),
            open && !editing && i.consume_key(none, Key::ArrowUp),
            open && !editing && i.consume_key(none, Key::ArrowDown),
            open && !editing && i.consume_key(none, Key::PageUp),
            open && !editing && i.consume_key(none, Key::PageDown),
            open && !editing && i.consume_key(none, Key::OpenBracket),
            open && !editing && i.consume_key(none, Key::CloseBracket),
            open && !editing && i.consume_key(none, Key::A),
            open && !editing && i.consume_key(none, Key::E),
        ));

        if tab { self.settings.script_open = !self.settings.script_open; }
        if !open { return; }

        let mut sc = self.script.borrow_mut();
        if up    { sc.step(-1); }
        if down  { sc.step(1); }
        if pgup  { sc.step_n(-1, 3); }
        if pgdn  { sc.step_n(1, 3); }
        if slower { self.settings.script_wpm = (self.settings.script_wpm - 10.0).max(WPM_RANGE.0); }
        if faster { self.settings.script_wpm = (self.settings.script_wpm + 10.0).min(WPM_RANGE.1); }
        if auto {
            match self.settings.script_mode {
                ScrollMode::Manual        => self.settings.script_mode = ScrollMode::WithRecording,
                ScrollMode::WithRecording => self.settings.script_mode = ScrollMode::Manual,
                ScrollMode::FreeRun       => sc.running = !sc.running,
            }
        }
        if edit { sc.editing = true; sc.focus_edit = true; }
    }

    // the SCRIPT side panel. Must be called before the CentralPanel
    pub fn draw_script_panel(&mut self, ctx: &egui::Context) {
        let open = self.settings.script_open;
        let now = self.frame_time;
        let p = &self.palette;
        let settings = &mut self.settings;
        let mut sc = self.script.borrow_mut();

        let frame = egui::Frame {
            fill: p.surf,
            inner_margin: egui::Margin { left: 18.0, right: 18.0, top: 20.0, bottom: 16.0 },
            ..Default::default()
        };

        egui::SidePanel::right("script_panel")
            .resizable(true)
            .default_width(400.0)
            .width_range(300.0..=760.0)
            .frame(frame)
            .show_animated(ctx, open, |ui| {
                // left edge hairline
                let pr = ui.max_rect();
                ui.painter().line_segment(
                    [Pos2::new(pr.left() - 18.0, pr.top() - 20.0), Pos2::new(pr.left() - 18.0, pr.bottom() + 16.0)],
                    Stroke::new(1.0_f32, p.border));

                // -- header -----------------------------------------------------
                ui.horizontal(|ui| {
                    ui.label(RichText::new("SCRIPT").font(FontId::monospace(13.0)).color(p.text).strong());
                    if let Some(name) = &sc.file_name {
                        ui.add_space(6.0);
                        ui.label(RichText::new(format!("· {}", crate::script_ui::short(name, 22)))
                            .font(FontId::monospace(9.0)).color(p.dim));
                    }
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if tiny_btn(ui, p, "hide", "TAB ✕", 48.0, 20.0, p.dim, false) {
                            settings.script_open = false;
                        }
                        ui.add_space(6.0);
                        let active = if sc.editing { 1 } else { 0 };
                        if let Some(i) = segmented(ui, p, "rw", &["READ", "EDIT"], active, 46.0, 20.0, p.amber) {
                            sc.editing = i == 1;
                            sc.focus_edit = i == 1;
                        }
                    });
                });
                ui.add_space(10.0);

                // -- stats + progress -------------------------------------------
                let wpm = settings.script_wpm;
                let stats = if sc.blocks.is_empty() {
                    "empty".to_string()
                } else if let Some((msg, _)) = &sc.status {
                    msg.clone()
                } else {
                    let paras = sc.blocks.iter().filter(|b| b.is_spoken()).count();
                    let cur = sc.blocks[..=sc.block_at(sc.pos)].iter().filter(|b| b.is_spoken()).count();
                    format!("¶ {}/{}  ·  {} words  ·  {} left",
                        cur.max(1).min(paras), paras, sc.words,
                        fmt_mmss(sc.words_remaining() / wpm * 60.0))
                };
                ui.label(RichText::new(stats).font(FontId::monospace(9.0)).color(p.dim));
                ui.add_space(5.0);
                let (bar, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 3.0), Sense::hover());
                ui.painter().rect_filled(bar, Rounding::same(2.0), p.surf3);
                let fill_w = bar.width() * sc.progress();
                if fill_w > 0.5 {
                    ui.painter().rect_filled(
                        Rect::from_min_size(bar.min, Vec2::new(fill_w, 3.0)), Rounding::same(2.0),
                        if sc.recording { p.rec } else { p.amber });
                }
                ui.add_space(12.0);

                // -- body ---------------------------------------------------------
                let footer_h = if sc.editing { 46.0 } else { 108.0 };
                let view_h = (ui.available_height() - footer_h - 8.0).max(120.0);

                if sc.editing {
                    let mut changed = false;
                    let focus = std::mem::take(&mut sc.focus_edit);
                    let mut exit = false;
                    egui::Frame::none().fill(p.bg).rounding(Rounding::same(8.0))
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .inner_margin(egui::Margin::same(10.0))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical().max_height(view_h - 22.0)
                                .auto_shrink([false, false]).show(ui, |ui| {
                                let out = egui::TextEdit::multiline(&mut sc.text)
                                    .font(FontId::monospace(12.5))
                                    .text_color(p.text)
                                    .frame(false)
                                    .lock_focus(true)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(((view_h - 40.0) / 17.0) as usize)
                                    .hint_text(RichText::new(
                                        "Paste your script here.\n\n# Chapter 1      section marker\n> (warm, slower)  note to self, not read\n\nBlank lines split paragraphs. Each paragraph is one take.\n**bold** marks emphasis.")
                                        .color(p.muted))
                                    .show(ui);
                                if focus { out.response.request_focus(); }
                                if out.response.changed() { changed = true; }
                                if out.response.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                                    exit = true;
                                }
                            });
                        });
                    if changed { sc.reparse(); sc.mark_edited(now); }
                    if exit { sc.editing = false; }
                } else {
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), view_h), Sense::hover());
                    paint_prompter(ui, p, &mut sc, rect, settings.script_font_px);
                }

                ui.add_space(10.0);

                // -- footer -------------------------------------------------------
                if sc.editing {
                    ui.horizontal(|ui| {
                        if tiny_btn(ui, p, "open", "OPEN FILE…", 84.0, 24.0, p.blue, false) {
                            pick_file(&mut sc, now);
                        }
                        if tiny_btn(ui, p, "clear", "CLEAR", 56.0, 24.0, p.rec, false) {
                            sc.set_text(String::new());
                            sc.pos = 0.0; sc.view_pos = 0.0;
                            sc.file_name = None;
                            sc.mark_edited(now);
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new("Esc to finish  ·  saved with the project")
                            .font(FontId::monospace(8.0)).color(p.muted));
                    });
                } else {
                    if sc.blocks.is_empty() {
                        ui.horizontal(|ui| {
                            if tiny_btn(ui, p, "w", "WRITE / PASTE", 100.0, 26.0, p.amber, false) {
                                sc.editing = true; sc.focus_edit = true;
                            }
                            if tiny_btn(ui, p, "o", "OPEN FILE…", 90.0, 26.0, p.blue, false) {
                                pick_file(&mut sc, now);
                            }
                        });
                        ui.add_space(6.0);
                    }
                    // row 1: scroll mode
                    ui.horizontal(|ui| {
                        let modes = ScrollMode::all();
                        let labels: Vec<&str> = modes.iter().map(|m| m.label()).collect();
                        let cur = modes.iter().position(|m| *m == settings.script_mode).unwrap_or(1);
                        if let Some(i) = segmented(ui, p, "mode", &labels, cur, 66.0, 24.0, p.play) {
                            settings.script_mode = modes[i];
                            if modes[i] != ScrollMode::FreeRun { sc.running = false; }
                        }
                        if settings.script_mode == ScrollMode::FreeRun {
                            ui.add_space(6.0);
                            let lbl = if sc.running { "❚❚ PAUSE" } else { "▶ RUN" };
                            let running = sc.running;
                            if tiny_btn(ui, p, "run", lbl, 70.0, 24.0, p.play, running) {
                                sc.running = !running;
                            }
                        }
                    });
                    ui.add_space(6.0);

                    // row 2: speed + size
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("SPEED").font(FontId::monospace(8.5)).color(p.dim));
                        if tiny_btn(ui, p, "wpm-", "−", 22.0, 22.0, p.text, false) {
                            settings.script_wpm = (settings.script_wpm - 10.0).max(WPM_RANGE.0);
                        }
                        ui.label(RichText::new(format!("{:.0} WPM", settings.script_wpm))
                            .font(FontId::monospace(10.0)).color(p.text).strong());
                        if tiny_btn(ui, p, "wpm+", "+", 22.0, 22.0, p.text, false) {
                            settings.script_wpm = (settings.script_wpm + 10.0).min(WPM_RANGE.1);
                        }
                        ui.add_space(12.0);
                        ui.label(RichText::new("TEXT").font(FontId::monospace(8.5)).color(p.dim));
                        if tiny_btn(ui, p, "fs-", "A−", 26.0, 22.0, p.text, false) {
                            settings.script_font_px = (settings.script_font_px - 2.0).max(FONT_RANGE.0);
                        }
                        ui.label(RichText::new(format!("{:.0}", settings.script_font_px))
                            .font(FontId::monospace(10.0)).color(p.text));
                        if tiny_btn(ui, p, "fs+", "A+", 26.0, 22.0, p.text, false) {
                            settings.script_font_px = (settings.script_font_px + 2.0).min(FONT_RANGE.1);
                        }
                    });
                    ui.add_space(6.0);

                    let hint = match settings.script_mode {
                        ScrollMode::Manual        => "↑↓ paragraph  ·  [ ] speed  ·  A auto  ·  E edit",
                        ScrollMode::WithRecording => "scrolls while recording  ·  ↑↓ paragraph  ·  [ ] speed  ·  E edit",
                        ScrollMode::FreeRun       => "A run/pause  ·  ↑↓ paragraph  ·  [ ] speed  ·  E edit",
                    };
                    ui.label(RichText::new(hint).font(FontId::monospace(8.0)).color(p.muted));
                }
            });
    }
}

fn pick_file(sc: &mut ScriptState, now: f64) {
    if let Some(path) = rfd::FileDialog::new()
        .add_filter("Script", &["txt", "md", "markdown"])
        .pick_file()
    {
        sc.load_file(&path, now);
    }
}

pub fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max { return s.to_string(); }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}
