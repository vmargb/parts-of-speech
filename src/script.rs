// Scriptm teleprompter model
// The drawing code is in script_ui.rs
//
// A script is plain text with a tiny bit of markdown:
//   # Heading          section marker. Shown, but not read
//   > note             notes. Shown dim and italic, not read
//   paragraph text     a spoken block
//   **word**           emphasis (tinted)
//   - item             bullet
//   ---                just a separator
//   <!-- comment -->   hidden
//

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::state::MAX_LABEL_CHARS;

// -- Settings enum ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum ScrollMode {
    // never moves on its own: ↑ / ↓ / click / mouse wheel only
    Manual,
    // scrolls at your WPM while a take is being recorded, pauses otherwise
    #[default]
    WithRecording,
    // scrolls continuously (rehearsal): run / pause with A
    FreeRun,
}

impl ScrollMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual        => "MANUAL",
            Self::WithRecording => "ON REC",
            Self::FreeRun       => "FREE-RUN",
        }
    }
    pub fn all() -> [ScrollMode; 3] {
        [Self::Manual, Self::WithRecording, Self::FreeRun]
    }
}

// -- Blocks -------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum BlockKind {
    Heading(u8), // 1..=3
    Body,
    Note,
}

#[derive(Clone, Debug)]
pub struct Span {
    pub text: String,
    pub bold: bool,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub kind: BlockKind,
    pub spans: Vec<Span>,
    pub words: usize,   // spoken words (0 for headings / notes)
    pub weight: f32,    // scroll weight in units
    pub start: f32,     // cumulative weight before this block
}

impl Block {
    pub fn plain(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
    pub fn is_spoken(&self) -> bool {
        self.kind == BlockKind::Body
    }
}

const HEADING_WEIGHT: f32 = 2.0;
const NOTE_WEIGHT: f32 = 1.5;

fn parse_spans(s: &str) -> Vec<Span> {
    let mut out = Vec::new();
    for (i, part) in s.split("**").enumerate() {
        if part.is_empty() { continue; }
        out.push(Span { text: part.to_string(), bold: i % 2 == 1 });
    }
    out
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3 && (t.chars().all(|c| c == '-') || t.chars().all(|c| c == '*') || t.chars().all(|c| c == '_'))
}

fn push_block(blocks: &mut Vec<Block>, kind: Option<BlockKind>, lines: &mut Vec<String>) {
    let Some(kind) = kind else { return };
    if lines.is_empty() { return; }
    let text = lines.join("\n");
    lines.clear();
    let spans = parse_spans(&text);
    let plain: String = spans.iter().map(|s| s.text.as_str()).collect();
    let (words, weight) = match kind {
        BlockKind::Body       => { let w = plain.split_whitespace().count(); (w, (w as f32).max(1.0)) }
        BlockKind::Heading(_) => (0, HEADING_WEIGHT),
        BlockKind::Note       => (0, NOTE_WEIGHT),
    };
    if kind == BlockKind::Body && words == 0 { return; }
    blocks.push(Block { kind, spans, words, weight, start: 0.0 });
}

pub fn parse(text: &str) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut cur_kind: Option<BlockKind> = None;
    let mut cur_lines: Vec<String> = Vec::new();

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || is_rule(line) {
            push_block(&mut blocks, cur_kind, &mut cur_lines);
            cur_kind = None;
            continue;
        }
        if line.starts_with("<!--") && line.ends_with("-->") { continue; }
        if line.starts_with('#') {
            push_block(&mut blocks, cur_kind, &mut cur_lines);
            cur_kind = None;
            let level = line.chars().take_while(|&c| c == '#').count().min(3) as u8;
            let rest = line.trim_start_matches('#').trim();
            if !rest.is_empty() {
                let mut one = vec![rest.to_string()];
                push_block(&mut blocks, Some(BlockKind::Heading(level)), &mut one);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('>') {
            if cur_kind != Some(BlockKind::Note) {
                push_block(&mut blocks, cur_kind, &mut cur_lines);
                cur_kind = Some(BlockKind::Note);
            }
            cur_lines.push(rest.trim().to_string());
            continue;
        }
        if cur_kind != Some(BlockKind::Body) {
            push_block(&mut blocks, cur_kind, &mut cur_lines);
            cur_kind = Some(BlockKind::Body);
        }
        let line = if let Some(r) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            format!("• {}", r)
        } else { line.to_string() };
        cur_lines.push(line);
    }
    push_block(&mut blocks, cur_kind, &mut cur_lines);

    let mut acc = 0.0_f32;
    for b in blocks.iter_mut() {
        b.start = acc;
        acc += b.weight;
    }
    blocks
}

// -- Layout cache (filled by the UI, holds only floats) ----------------------

#[derive(Clone, Default)]
pub struct PromptLayout {
    pub key: (i32, i32, u64), // wrap width, font px, revision
    pub tops: Vec<f32>,
    pub heights: Vec<f32>,
}

// -- State --------------------------------------------------------------------

pub struct ScriptState {
    pub text: String,
    pub blocks: Vec<Block>,
    pub total: f32,
    pub words: usize,
    pub revision: u64,

    pub pos: f32,        // target reading position
    pub view_pos: f32,   // eased position actually drawn
    pub running: bool,   // FREE-RUN play / pause
    pub moving: bool,    // scrolled this frame
    pub recording: bool, // a take is being captured right now (set by tick)

    pub editing: bool,
    pub focus_edit: bool,

    // the take in progress
    pub take_active: bool,
    pub take_block: usize,
    pub take_start: f32,

    pub layout: PromptLayout,
    pub file_name: Option<String>,
    pub status: Option<(String, f64)>, // toast text + expiry time
    pub dirty: bool,                   // text changed since it was last written to the project file
    pub edited_at: Option<f64>,        // time of the last keystroke
    pub flush_ready: bool,             // set by tick: write the project file now
    pub seen_gen: u64,                 // last RecorderState::script_gen we applied
    pub synced_rev: u64,               // last `revision` copied into RecorderState::script
    pub last_time: f64,
    pub last_open: bool,               // for the window-grow-on-open behaviour
    pub restore_width: Option<f32>,
}

impl Default for ScriptState {
    fn default() -> Self {
        Self {
            text: String::new(), blocks: Vec::new(), total: 0.0, words: 0, revision: 0,
            pos: 0.0, view_pos: 0.0, running: false, moving: false, recording: false,
            editing: false, focus_edit: false,
            take_active: false, take_block: 0, take_start: 0.0,
            layout: PromptLayout::default(), file_name: None, status: None,
            dirty: false, edited_at: None, flush_ready: false, seen_gen: 0, synced_rev: 0,
            last_time: 0.0, last_open: false, restore_width: None,
        }
    }
}

// Before scripts lived in project files, one global script was kept next to the settings.
// Take it once (so it can be attached to the project that is open at launch) and rename the
// file so this only ever happens a single time. The renamed copy stays as a backup.
pub fn take_legacy_script() -> Option<String> {
    let dir: PathBuf = dirs::config_dir()?.join("parts-of-speech");
    let old = dir.join("script.md");
    let text = std::fs::read_to_string(&old).ok()?;
    let _ = std::fs::rename(&old, dir.join("script.migrated.md"));
    if text.trim().is_empty() { None } else { Some(text) }
}

pub fn fmt_mmss(secs: f32) -> String {
    let s = secs.max(0.0).round() as u32;
    format!("{}:{:02}", s / 60, s % 60)
}

impl ScriptState {
    // -- text / persistence ---------------------------------------------------

    pub fn set_text(&mut self, t: String) {
        self.text = t;
        self.reparse();
    }

    // call after `text` was edited in place
    pub fn reparse(&mut self) {
        self.blocks = parse(&self.text);
        self.total = self.blocks.last().map(|b| b.start + b.weight).unwrap_or(0.0);
        self.words = self.blocks.iter().map(|b| b.words).sum();
        self.revision += 1;
        let end = self.end_pos();
        self.pos = self.pos.min(end);
        self.view_pos = self.view_pos.min(end);
    }

    // the text was changed by the user: it needs to reach the project file
    pub fn mark_edited(&mut self, now: f64) {
        self.dirty = true;
        self.edited_at = Some(now);
    }

    pub fn load_file(&mut self, path: &std::path::Path, now: f64) {
        match std::fs::read_to_string(path) {
            Ok(t) => {
                self.set_text(t);
                self.pos = 0.0;
                self.view_pos = 0.0;
                self.file_name = path.file_name().map(|n| n.to_string_lossy().to_string());
                self.mark_edited(now);
                self.toast(format!("loaded {}", self.file_name.clone().unwrap_or_default()), now);
            }
            Err(e) => self.toast(format!("could not read file: {}", e), now),
        }
    }

    pub fn toast(&mut self, msg: String, now: f64) {
        self.status = Some((msg, now + 3.0));
    }

    // -- position math --------------------------------------------------------

    pub fn end_pos(&self) -> f32 {
        (self.total - 0.001).max(0.0)
    }

    pub fn block_at(&self, pos: f32) -> usize {
        if self.blocks.is_empty() { return 0; }
        let n = self.blocks.partition_point(|b| b.start <= pos);
        n.saturating_sub(1).min(self.blocks.len() - 1)
    }

    // 0..1 progress through block i at `pos`
    pub fn frac_in(&self, i: usize, pos: f32) -> f32 {
        match self.blocks.get(i) {
            Some(b) => ((pos - b.start) / b.weight.max(0.001)).clamp(0.0, 1.0),
            None => 0.0,
        }
    }

    pub fn next_spoken(&self, from: usize) -> Option<usize> {
        (from..self.blocks.len()).find(|&i| self.blocks[i].is_spoken())
    }

    pub fn prev_spoken(&self, from: usize) -> Option<usize> {
        (0..=from.min(self.blocks.len().saturating_sub(1)))
            .rev()
            .find(|&i| self.blocks.get(i).map(|b| b.is_spoken()).unwrap_or(false))
    }

    pub fn jump_to_block(&mut self, i: usize) {
        if self.blocks.is_empty() { return; }
        let i = i.min(self.blocks.len() - 1);
        self.pos = self.blocks[i].start;
    }

    // up and down, going back first returns to the start of the current paragraph
    pub fn step(&mut self, delta: i32) {
        if self.blocks.is_empty() { return; }
        let b = self.block_at(self.pos);
        if delta > 0 {
            match self.next_spoken(b + 1) {
                Some(n) => self.jump_to_block(n),
                None => self.pos = self.end_pos(),
            }
        } else {
            let mid = self.frac_in(b, self.pos) > 0.05 && self.blocks[b].is_spoken();
            if mid { self.jump_to_block(b); return; }
            if b == 0 { self.pos = 0.0; return; }
            match self.prev_spoken(b - 1) {
                Some(p) => self.jump_to_block(p),
                None => self.pos = 0.0,
            }
        }
    }

    pub fn step_n(&mut self, delta: i32, n: u32) {
        for _ in 0..n { self.step(delta); }
    }

    pub fn words_remaining(&self) -> f32 {
        let mut w = 0.0;
        for (i, b) in self.blocks.iter().enumerate() {
            if !b.is_spoken() { continue; }
            if b.start + b.weight <= self.pos { continue; }
            if b.start >= self.pos { w += b.words as f32; }
            else { w += b.words as f32 * (1.0 - self.frac_in(i, self.pos)); }
        }
        w
    }

    pub fn progress(&self) -> f32 {
        if self.total <= 0.0 { 0.0 } else { (self.pos / self.total).clamp(0.0, 1.0) }
    }

    // content y of a position (needs a layout)
    pub fn y_of(&self, pos: f32) -> f32 {
        let l = &self.layout;
        if l.tops.is_empty() || l.tops.len() != self.blocks.len() { return 0.0; }
        let i = self.block_at(pos);
        l.tops[i] + self.frac_in(i, pos) * l.heights[i]
    }

    pub fn pos_of(&self, y: f32) -> f32 {
        let l = &self.layout;
        if l.tops.is_empty() || l.tops.len() != self.blocks.len() { return 0.0; }
        let i = l.tops.partition_point(|&t| t <= y).saturating_sub(1).min(self.blocks.len() - 1);
        let f = ((y - l.tops[i]) / l.heights[i].max(1.0)).clamp(0.0, 1.0);
        (self.blocks[i].start + f * self.blocks[i].weight).clamp(0.0, self.end_pos())
    }

    // -- per-frame update -----------------------------------------------------

    // returns true while something is animating (caller keeps repainting)
    pub fn tick(&mut self, now: f64, wpm: f32, mode: ScrollMode, recording: bool) -> bool {
        let dt = (now - self.last_time).clamp(0.0, 0.1) as f32;
        self.last_time = now;
        self.recording = recording;

        let scrolling = !self.blocks.is_empty() && !self.editing && match mode {
            ScrollMode::Manual        => false,
            ScrollMode::WithRecording => recording,
            ScrollMode::FreeRun       => self.running,
        };
        self.moving = scrolling;
        if scrolling {
            self.pos = (self.pos + dt * wpm / 60.0).min(self.end_pos());
            if self.pos >= self.end_pos() { self.running = false; }
        }

        // ease the drawn position toward the target (jumps glide, steady scroll stays exact)
        let diff = self.pos - self.view_pos;
        if diff.abs() < 0.01 { self.view_pos = self.pos; }
        else if scrolling && diff.abs() < 3.0 { self.view_pos = self.pos; }
        else { self.view_pos += diff * (1.0 - (-dt * 11.0).exp()); }

        // write the project file when editing ends, or after a 3 s pause in typing
        self.flush_ready = self.dirty && match self.edited_at {
            _ if !self.editing => true,
            Some(t) => now - t > 3.0,
            None => true,
        };
        if let Some((_, until)) = &self.status {
            if now > *until { self.status = None; }
        }
        scrolling || (self.pos - self.view_pos).abs() > 0.01 || self.status.is_some()
    }

    // -- take lifecycle (called from RecorderApp::handle_command) -------------

    // `append` = a normal new take at the end (not a retake / insert of an old slot)
    pub fn on_take_started(&mut self, append: bool) {
        self.take_active = false;
        if !append || self.blocks.is_empty() { return; }
        let b = self.block_at(self.pos);
        let b = self.next_spoken(b).unwrap_or(b);
        self.take_block = b;
        self.take_start = self.blocks[b].start;
        self.pos = self.take_start; // every take starts at the top of its paragraph
        self.take_active = true;
    }

    // TRY AGAIN: same take, read it again from the top
    pub fn on_retake(&mut self) {
        if self.take_active { self.pos = self.take_start; }
    }

    // REJECT (or cancelled pre-roll)
    pub fn on_discarded(&mut self) {
        if self.take_active { self.pos = self.take_start; }
        self.take_active = false;
    }

    // suggested segment label for the take that is about to be approved
    pub fn label_for_take(&self) -> Option<String> {
        if !self.take_active { return None; }
        let b = self.blocks.get(self.take_block)?;
        let first = b.plain().lines().next()?.trim().to_string();
        if first.is_empty() { return None; }
        let mut out: String = first.chars().take(MAX_LABEL_CHARS).collect();
        if first.chars().count() > MAX_LABEL_CHARS {
            out.pop();
            out.push('…');
        }
        Some(out)
    }

    // CONFIRM: move on to the next paragraph
    pub fn on_approved(&mut self, append: bool) {
        if !self.take_active { return; }
        self.take_active = false;
        if !append || self.blocks.is_empty() { return; }
        let b = self.block_at(self.pos);
        // if the scroll drifted just into the next paragraph, treat that as the boundary
        let next = if b > self.take_block && self.frac_in(b, self.pos) < 0.15 { b } else { b + 1 };
        match self.next_spoken(next) {
            Some(n) => self.jump_to_block(n),
            None => self.pos = self.end_pos(), // finished the script
        }
    }
}
