use serde::{Serialize, Deserialize};
use std::sync::{mpsc, Arc, Mutex};

// This module is the data model that holds audio
// segments linearly. Nothing outside of this module
// is allowed to mutate segments directly

// ===== Data =====

// audio is shared between the project, undo history, playback and the background saver,
// so cloning a Segment or Project copies pointers, not audio. To edit, build a new
// buffer or use Arc::make_mut (which copies only if someone else still holds it)
pub type Samples = Arc<Vec<f32>>;

#[derive(Clone, Serialize, Deserialize)]
pub struct Segment { // a single recording take
    // the actual audio numbers
    pub samples: Samples, // raw audio data (32-bit float samples)
    // if true, this segment was created as intentional silence (not a recording).
    // silence segments render differently in the GUI and support expansion (adding more
    // silence) in addition to trimming. Serialised so projects round-trip correctly.
    pub is_silence: bool,
    // projects are navigable by optional name instead of by index alone. None = unnamed.
    pub label: Option<String>,
    // marked during a session to be re-recorded later
    pub needs_retry: bool,
}

pub const MAX_LABEL_CHARS: usize = 60; // before turning into ellipses

// bincode is positional, so adding/removing a field breaks old files. New saves start with
// this 8 byte header; files without it are decoded with the legacy (v1) layout below
// v4 = v3 + needs_retry. v3 = project + script. v2 = project only (labels).
// All are readable, only v4 is written
const PROJECT_MAGIC: &[u8; 8] = b"POSPRJ04";
const PROJECT_MAGIC_V3: &[u8; 8] = b"POSPRJ03";
const PROJECT_MAGIC_V2: &[u8; 8] = b"POSPRJ02";

// the teleprompter script that belongs to a project, stored right after it in the file
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct ScriptBlob {
    pub text: String,
    pub block: u32, // paragraph the reading position was at
}

// project layout from before labels existed, only used to open old save files
#[derive(Serialize, Deserialize)]
struct SegmentV1 { samples: Vec<f32>, is_silence: bool }
#[derive(Serialize, Deserialize)]
struct ProjectV1 {
    segments: Vec<SegmentV1>,
    sample_rate: u32,
    channels: u16,
    editing_index: Option<usize>,
}
impl From<ProjectV1> for Project {
    fn from(old: ProjectV1) -> Self {
        Project {
            segments: old.segments.into_iter()
                .map(|s| Segment { samples: Arc::new(s.samples), is_silence: s.is_silence, label: None, needs_retry: false })
                .collect(),
            sample_rate: old.sample_rate,
            channels: old.channels,
            editing_index: old.editing_index,
        }
    }
}
// project layout used by v2 and v3 files (labels, no needs_retry)
#[derive(Serialize, Deserialize)]
struct SegmentV2 { samples: Vec<f32>, is_silence: bool, label: Option<String> }
#[derive(Serialize, Deserialize)]
struct ProjectV2 {
    segments: Vec<SegmentV2>,
    sample_rate: u32,
    channels: u16,
    editing_index: Option<usize>,
}
impl From<ProjectV2> for Project {
    fn from(old: ProjectV2) -> Self {
        Project {
            segments: old.segments.into_iter()
                .map(|s| Segment { samples: Arc::new(s.samples), is_silence: s.is_silence, label: s.label, needs_retry: false })
                .collect(),
            sample_rate: old.sample_rate,
            channels: old.channels,
            editing_index: old.editing_index,
        }
    }
}
// a segment is one recorded chunk
// for recording replacements (retry)

impl Segment {
    // 1 second of pub samples = 48000 indexes (sample_rate)
    #[allow(unused)]
    pub fn duration_seconds(&self, sample_rate: u32) -> f32 {
        self.samples.len() as f32 / sample_rate as f32
    }
}


#[derive(Clone, Serialize, Deserialize)]
pub struct Project {
    pub segments: Vec<Segment>, // ALL chunks in order
    pub sample_rate: u32, // 44100 or 48000 Hz
    pub channels: u16,    // 1: mono, 2: stereo
    pub editing_index: Option<usize>, // which segment we're editing (for retry/insert)
}
// persistent timeline of all segments (that were approved)

// ===== State =====

// tracks the entire app state
#[derive(PartialEq)]
pub enum AppState {
    Idle,
    Recording,
    Reviewing, // keep or retry?
}

// tracks the audio_output thread state
// avoids tangled state with AppState
// e.g. Reviewing + Playing at the same time
#[derive(PartialEq, Clone)]
pub enum PlaybackState {
    Idle,
    Playing, // UI blocks input when playing
}

// separation of event loop and state, the UI dispatches enum commands
// instead of calling methods directly
pub enum Command {
    StartRecording,
    StopRecording,
    Approve,
    Reject,
    RetryCurrentTake,
    PlaySegment(usize),
    PlayAll,
    // play the project starting at the given segment index (0-based)
    // PlayAll is equivalent to PlayFrom(0)
    PlayFrom(usize),
    RetrySegment(usize),
    InsertAfter(usize),
    DeleteSegment(usize),
    // name (or with None / empty text, un-name) the segment at the given index
    RenameSegment(usize, Option<String>),
    // mark / unmark a segment to be re-recorded later
    ToggleNeedsRetry(usize),
    // MoveSegment(from, to), take the segment at `from` and put it at index `to`
    MoveSegment(usize, usize),
    TrimStart(Option<usize>, f32),
    TrimEnd(Option<usize>, f32),   // (index, seconds) - None = current
    // insert a silence segment of `seconds` duration after the given index
    InsertSilenceAfter(usize, f32),
    // Add `seconds` of extra silence to an existing silence segment at the given index
    ExpandSilence(usize, f32),
    // signals the audio thread to stop playback immediately
    StopPlayback,
    Undo,
    Redo,
    Export(Option<String>), // None = use auto-path, Some = use explicit path
    ExportSegments(String), // one WAV per segment, written into this folder (handled in main.rs)
    LoadProject(String),
    SaveProjectAs(String),
}

// *** background saving
// Writing a long project takes seconds, so it happens on its own thread, from a
// snapshot (cheap, the audio is shared) and without holding the recorder lock
struct SaveJob { path: String, project: Project, script: ScriptBlob }

enum SaveMsg {
    Save(SaveJob),
    Flush(mpsc::Sender<()>), // answered once everything queued before it is written
}

struct Saver {
    tx: mpsc::Sender<SaveMsg>,
    error: Arc<Mutex<Option<String>>>, // why the latest write failed, if it did
}

impl Saver {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel::<SaveMsg>();
        let error = Arc::new(Mutex::new(None));
        let worker_error = error.clone();
        std::thread::spawn(move || {
            while let Ok(first) = rx.recv() {
                let mut jobs: Vec<SaveJob> = Vec::new();
                let mut waiting = Vec::new();
                // take everything queued; only the newest snapshot per file needs writing
                for msg in std::iter::once(first).chain(rx.try_iter()) {
                    match msg {
                        SaveMsg::Save(job) => {
                            jobs.retain(|j| j.path != job.path);
                            jobs.push(job);
                        }
                        SaveMsg::Flush(done) => waiting.push(done),
                    }
                }
                for job in jobs {
                    let result = write_project(&job.path, &job.project, &job.script)
                        .map_err(|e| format!("{}: {}", job.path, e));
                    if let Err(e) = &result { eprintln!("save failed: {}", e); }
                    *worker_error.lock().unwrap() = result.err();
                }
                for done in waiting { let _ = done.send(()); }
            }
        });
        Self { tx, error }
    }
}

// header + bincode, streamed straight to the file so a long project isn't copied in RAM twice
// does atomic file save so that a crash doesn't corrupt project save bin
fn write_project(path: &str, project: &Project, script: &ScriptBlob) -> std::io::Result<()> {
    use std::io::Write;
    let tmp_path = format!("{}.tmp", path);
    {
        let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp_path)?);
        w.write_all(PROJECT_MAGIC)?;
        bincode::serialize_into(&mut w, project)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        bincode::serialize_into(&mut w, script)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    std::fs::rename(tmp_path, path)?;
    Ok(())
}

pub struct RecorderState {
    saver: Saver,
    pub state: AppState,
    pub current: Option<Segment>, // current chunk being recorded/reviewed
    pub project: Project, // all chunks
    pub is_insertion: bool, // helps decide between replace vs insert
    pub playback_state: PlaybackState,
    // project history
    // automatically triggered by edit methods
    pub history: Vec<Project>, // backup for commited segments
    pub history_index: usize, // current position in history
    pub previous_current: Option<Segment>, // backup for uncommitted segment
    pub next_current: Option<Segment>, // redo backup for uncommitted segment
    pub save_path: Option<String>, // where the project is saved
    pub pre_rolling: bool, // true while pre-roll cue is playing
    // teleprompter script of this project. Kept outside `Project` so it isn't part of the
    // audio undo history; written into the project file by write_project
    pub script: String,
    pub script_block: usize,
    // bumped whenever a project file is loaded so the GUI knows to swap in its script
    pub script_gen: u64,
}

// holds the the current segment being recorded, the state
// and the project in which it will add the approved recording to
impl RecorderState { // master struct
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let empty_project = Project {
            segments: Vec::new(),
            sample_rate,
            channels,
            editing_index: None,
        };

        Self {
            saver: Saver::new(),
            state: AppState::Idle,
            current: None,
            is_insertion: false,
            playback_state: PlaybackState::Idle,
            project: empty_project.clone(), 
            // capture the initial state to be able to undo back to an empty project
            history: vec![empty_project], 
            history_index: 0,
            previous_current: None,
            next_current: None,
            save_path: None,
            pre_rolling: false,
            script: String::new(),
            script_block: 0,
            script_gen: 0,
        }
    }

    // --Save & Load Functionality ---------------------------------

    pub fn set_save_path(&mut self, path: String) {
        self.save_path = Some(path);
    }

    // *** Project History
    // save current project state to history and auto-save (call AFTER modifying)
    fn save_state(&mut self) {
        // truncate history beyond current index (discard redo branch)
        // check if history is non-empty before subtracting to prevent usize underflow
        if !self.history.is_empty() && self.history_index < self.history.len() - 1 {
            self.history.truncate(self.history_index + 1);
        }
        // clone and push current project state
        self.history.push(self.project.clone());
        self.history_index = self.history.len() - 1;
        
        const MAX_HISTORY: usize = 5; // limit history size
        if self.history.len() > MAX_HISTORY {
            self.history.remove(0); // remove oldest
            if self.history_index > 0 {
                self.history_index -= 1; // reposition one back
            }
        }
        
        self.next_current = None; // clear redo backup for current segment
        self.save_to_disk(); // trigger auto-save to disk
    }

    // queue a snapshot for the background saver; returns immediately
    pub fn save_to_disk(&self) {
        if let Some(path) = &self.save_path {
            let _ = self.saver.tx.send(SaveMsg::Save(SaveJob {
                path: path.clone(),
                project: self.project.clone(),
                script: ScriptBlob { text: self.script.clone(), block: self.script_block as u32 },
            }));
        }
    }

    // wait until every queued save is on disk. Call before quitting or reading the file
    pub fn flush_saves(&self) -> Result<(), String> {
        let (done_tx, done_rx) = mpsc::channel();
        if self.saver.tx.send(SaveMsg::Flush(done_tx)).is_err() || done_rx.recv().is_err() {
            return Err("the background saver stopped".to_string());
        }
        self.save_error().map_or(Ok(()), Err)
    }

    // set when the latest background save failed
    pub fn save_error(&self) -> Option<String> {
        self.saver.error.lock().unwrap().clone()
    }

    fn decode_project(data: &[u8]) -> Result<(Project, ScriptBlob), Box<dyn std::error::Error>> {
        if let Some(body) = data.strip_prefix(PROJECT_MAGIC) {
            let mut cur = std::io::Cursor::new(body);
            let project: Project = bincode::deserialize_from(&mut cur)?;
            // a damaged script must never cost anyone their audio
            let blob: ScriptBlob = bincode::deserialize_from(&mut cur).unwrap_or_default();
            return Ok((project, blob));
        }
        if let Some(body) = data.strip_prefix(PROJECT_MAGIC_V3) {
            let mut cur = std::io::Cursor::new(body);
            let project: ProjectV2 = bincode::deserialize_from(&mut cur)?;
            let blob: ScriptBlob = bincode::deserialize_from(&mut cur).unwrap_or_default();
            return Ok((project.into(), blob));
        }
        if let Some(body) = data.strip_prefix(PROJECT_MAGIC_V2) {
            return Ok((bincode::deserialize::<ProjectV2>(body)?.into(), ScriptBlob::default()));
        }
        // no header: saved before labels existed
        Ok((bincode::deserialize::<ProjectV1>(data)?.into(), ScriptBlob::default()))
    }

    pub fn load_from_disk(&mut self, path: String) -> Result<(), Box<dyn std::error::Error>> {
        let _ = self.flush_saves(); // a queued save could be for this very file
        let data = std::fs::read(&path)?;
        let (project, script) = Self::decode_project(&data)?;
        
        self.project = project.clone();
        self.save_path = Some(path);
        self.script = script.text;
        self.script_block = script.block as usize;
        self.script_gen += 1; // tell the GUI to swap its script
        
        // reset history on load
        self.history = vec![project];
        self.history_index = 0;
        self.previous_current = None;
        self.next_current = None;
        
        Ok(())
    }

    // save the current uncommitted segment to backup (call BEFORE modifying)
    fn push_current_backup(&mut self) {
        self.next_current = None; // clear redo backup when state is changed
        if let Some(seg) = &self.current {
            self.previous_current = Some(seg.clone());
        }
    }

    // this does two things:
    // if there's an uncommited backup segment, switch it
    // if there's a previous project copy, switch to it
    pub fn undo(&mut self) -> bool {
        // case 1: undo uncommitted segment (e.g. trim during Reviewing)
        if let Some(prev) = self.previous_current.take() {
            if let Some(curr) = &self.current {
                self.next_current = Some(curr.clone());
            }
            self.current = Some(prev);
            return true;
        }

        // case 2: undo project state
        if self.history_index > 0 {
            self.history_index -= 1;
            self.project = self.history[self.history_index].clone();
            self.save_to_disk();
            return true;
        }

        false
    }

    pub fn redo(&mut self) -> bool {
        // case 1: redo uncommitted segment
        if let Some(next) = self.next_current.take() {
            if let Some(curr) = &self.current {
                self.previous_current = Some(curr.clone());
            }
            self.current = Some(next);
            return true;
        }

        // case 2: redo project state
        if self.history_index < self.history.len() - 1 {
            self.history_index += 1;
            self.project = self.history[self.history_index].clone();
            self.save_to_disk();
            return true;
        }

        false
    }

    // The last `secs` seconds of audio that will sit directly *before* the take
    // that is about to be recorded, for pre-roll cueing
    pub fn pre_roll_samples(&self, secs: f32) -> Vec<f32> {
        let want = (secs.max(0.0) * self.project.sample_rate as f32) as usize;
        let end = self.project.editing_index
            .unwrap_or(self.project.segments.len())
            .min(self.project.segments.len());
        if want == 0 || end == 0 { return Vec::new(); }

        let mut chunks: Vec<&[f32]> = Vec::new(); // collected newest-first
        let mut got = 0usize;
        for seg in self.project.segments[..end].iter().rev() {
            if got >= want { break; }
            let take = (want - got).min(seg.samples.len());
            chunks.push(&seg.samples[seg.samples.len() - take..]);
            got += take;
        }
        chunks.iter().rev().flat_map(|c| c.iter().copied()).collect()
    }

    // *** Workflow Methods ***

    // create an empty segment and start recording
    pub fn start_recording(&mut self) {
        self.state = AppState::Recording;
        self.is_insertion = false; // append not insert
        self.current = Some(Segment { samples: Samples::default(), is_silence: false, label: None, needs_retry: false });
        self.project.editing_index = None; // None: segment at end default
        // starting a new take invalidates old undo history for the previous take
        self.previous_current = None;
        self.next_current = None;
    }

    pub fn stop_recording(&mut self) {
        if let AppState::Recording = self.state {
            self.state = AppState::Reviewing; // only review if we were recording
        }
    }

    // appends the approved segment into project.segments
    pub fn approve(&mut self) {
        if let Some(seg) = self.current.take() { // if current segment exists
            match self.project.editing_index.take() { // if index is provided
                Some(idx) if idx <= self.project.segments.len() => { // in bound
                    if self.is_insertion { // if insert, slide it in
                        self.project.segments.insert(idx, seg);
                    } else { // if replace, replace (a retake keeps the slot's name)
                        let mut seg = seg;
                        seg.needs_retry = false; // the retake resolves the flag
                        if seg.label.is_none() {
                            seg.label = self.project.segments[idx].label.take();
                        }
                        self.project.segments[idx] = seg;
                    }
                }
                _ => { // default: just append to the end
                    self.project.segments.push(seg);
                }
            }
        }
        self.state = AppState::Idle;
        self.is_insertion = false;
        // once approved, clear current-segment undo buffers when lifecycle ends
        self.previous_current = None;
        self.next_current = None;
    }
    // retry can provide an idx number, which is held in struct
    // so approve accounts for both cases

    pub fn reject(&mut self) {
        self.current = None; // delete current segment
        self.project.editing_index = None;
        self.state = AppState::Idle;
        // once rejected, clear current-segment undo buffers
        self.previous_current = None;
        self.next_current = None;
    }

    // retry the take that was just recorded
    pub fn retry_current_take(&mut self) {
        if self.state == AppState::Reviewing {
            // Create a new empty segment for the retry
            self.current = Some(Segment { samples: Samples::default(), is_silence: false, label: None, needs_retry: false });
            // Switch back to recording from Idle
            self.state = AppState::Recording; // automatically starts recording
            // IMPORTANT: We do NOT reset editing_index or is_insertion here.
            // This ensures we retry the same slot (overwrite/insert/append) 
            // rather than resetting to default append.
        }
    }

    // The take a retake under review would replace, for A/B comparison. It isn't copied:
    // the project keeps it untouched until approve(). None for new takes and insertions
    pub fn retake_original(&self) -> Option<&Segment> {
        if self.state != AppState::Reviewing || self.is_insertion { return None; }
        self.project.editing_index.and_then(|i| self.project.segments.get(i))
    }

    // *** Edit Methods ***
    // re record a specific segment (0-based)
    pub fn retry_segment(&mut self, index: usize) -> bool {
        if index >= self.project.segments.len() { return false; }
        
        self.project.editing_index = Some(index);
        self.is_insertion = false; // overwriting
        self.current = Some(Segment { samples: Samples::default(), is_silence: false, label: None, needs_retry: false });
        self.state = AppState::Recording;
        true
    }

    // insert a new recording after the index
    pub fn insert_segment(&mut self, after_index: usize) -> bool {
        if after_index >= self.project.segments.len() { return false; }
        
        self.project.editing_index = Some(after_index + 1); // index after
        self.is_insertion = true; // inserting
        self.current = Some(Segment { samples: Samples::default(), is_silence: false, label: None, needs_retry: false });
        self.state = AppState::Recording;
        true
    }

    // removes a segment
    pub fn delete_segment(&mut self, index: usize) -> bool {
        if index >= self.project.segments.len() { return false; }
        self.project.segments.remove(index);
        true
    }

    // silence segment of exactly `seconds` duration.
    pub fn make_silence(seconds: f32, sample_rate: u32) -> Segment {
        let count = (seconds * sample_rate as f32) as usize;
        Segment {
            samples: Arc::new(vec![0.0; count]),
            is_silence: true,
            label: None,
            needs_retry: false,
        }
    }

    // insert a silence segment of `seconds` duration after `after_index`
    pub fn insert_silence_after(&mut self, after_index: usize, seconds: f32) -> bool {
        if after_index >= self.project.segments.len() { return false; }
        let sr = self.project.sample_rate;
        let seg = Self::make_silence(seconds, sr);
        self.project.segments.insert(after_index + 1, seg);
        true
    }

    // append `extra_seconds` of additional silence to an existing silence segment
    // return false if the segment at `index` is not a silence segment
    pub fn expand_silence(&mut self, index: usize, extra_seconds: f32) -> bool {
        if index >= self.project.segments.len() { return false; }
        let sr = self.project.sample_rate;
        let seg = &mut self.project.segments[index];
        if !seg.is_silence { return false; }
        let extra = (extra_seconds * sr as f32) as usize;
        let new_len = seg.samples.len() + extra;
        Arc::make_mut(&mut seg.samples).resize(new_len, 0.0);
        true
    }

    // reorder, remove the segment at `from` and re-insert it so it ends up at index `to`
    // only while Idle
    pub fn move_segment(&mut self, from: usize, to: usize) -> bool {
        let len = self.project.segments.len();
        if self.state != AppState::Idle || from >= len || to >= len || from == to {
            return false;
        }
        let seg = self.project.segments.remove(from);
        self.project.segments.insert(to, seg);
        true
    }

    // set or clear a segment's label. Whitespace is trimmed, an empty label clears it
    // returns false (and changes nothing) if the index is invalid or the label is unchanged
    pub fn rename_segment(&mut self, index: usize, label: Option<String>) -> bool {
        let cleaned = label
            .map(|l| l.trim().chars().take(MAX_LABEL_CHARS).collect::<String>())
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty());
        let Some(seg) = self.project.segments.get_mut(index) else { return false };
        if seg.label == cleaned { return false; }
        seg.label = cleaned;
        true
    }

    // flip the "needs retry" flag. Only while Idle, and never on silence
    pub fn toggle_needs_retry(&mut self, index: usize) -> bool {
        if self.state != AppState::Idle { return false; }
        let Some(seg) = self.project.segments.get_mut(index) else { return false };
        if seg.is_silence { return false; }
        seg.needs_retry = !seg.needs_retry;
        true
    }

    pub fn flagged_count(&self) -> usize {
        self.project.segments.iter().filter(|s| s.needs_retry && !s.is_silence).count()
    }

    // first flagged segment after `after`, wrapping around to the start
    pub fn next_flagged(&self, after: Option<usize>) -> Option<usize> {
        let len = self.project.segments.len();
        let start = after.map_or(0, |i| i + 1);
        (0..len)
            .map(|k| (start + k) % len)
            .find(|&i| self.project.segments[i].needs_retry && !self.project.segments[i].is_silence)
    }

    pub fn trim_start(&mut self, segment_index: Option<usize>, seconds: f32) -> bool {
        let sample_rate = self.project.sample_rate;
        let samples_to_trim = (seconds * sample_rate as f32) as usize;

        if samples_to_trim == 0 { return false; }

        match segment_index {
            None => { // current segment
                self.push_current_backup(); // save backup
                if let Some(ref mut seg) = self.current {
                    if samples_to_trim >= seg.samples.len() {
                        seg.samples = Samples::default(); // Trim all if requested >= length
                    } else {
                        seg.samples = Arc::new(seg.samples[samples_to_trim..].to_vec());
                    }
                    return true;
                }
            }
            Some(idx) => {
                if idx < self.project.segments.len() {
                    let seg = &mut self.project.segments[idx];
                    if samples_to_trim >= seg.samples.len() {
                        seg.samples = Samples::default();
                    } else {
                        seg.samples = Arc::new(seg.samples[samples_to_trim..].to_vec());
                    }
                    self.save_state();
                    return true;
                }
            }
        }
        false
    }

    pub fn trim_end(&mut self, segment_index: Option<usize>, seconds: f32) -> bool {
        let sample_rate = self.project.sample_rate;
        let samples_to_trim = (seconds * sample_rate as f32) as usize;

        if samples_to_trim == 0 { return false; }

        match segment_index {
            None => {
                // Trim current segment (during Reviewing)
                self.push_current_backup(); // save backup
                if let Some(ref mut seg) = self.current {
                    if samples_to_trim >= seg.samples.len() {
                        seg.samples = Samples::default();
                    } else {
                        let new_len = seg.samples.len() - samples_to_trim;
                        seg.samples = Arc::new(seg.samples[..new_len].to_vec());
                    }
                    return true;
                }
            }
            Some(idx) => {
                // Trim committed segment in project
                if idx < self.project.segments.len() {
                    let seg = &mut self.project.segments[idx];
                    if samples_to_trim >= seg.samples.len() {
                        seg.samples = Samples::default();
                    } else {
                        let new_len = seg.samples.len() - samples_to_trim;
                        seg.samples = Arc::new(seg.samples[..new_len].to_vec());
                    }
                    self.save_state();
                    return true;
                }
            }
        }
        false
    }

    // *** Helpers ***

    pub fn total_duration(&self) -> String {
        let total_secs: f32 = self.project.segments
            .iter()
            .map(|seg| seg.duration_seconds(self.project.sample_rate))
            .sum();
        let mins = (total_secs / 60.0) as u32;
        let secs = (total_secs % 60.0) as u32;
        format!("{}m:{:02}s", mins, secs)
    }

    pub fn get_segment(&self, index: usize) -> Option<&Segment> {
        self.project.segments.get(index) // 0-based
    }

    pub fn get_segment_count(&self) -> usize {
        self.project.segments.len()
    }

    // is it safe to start recording or playback?
    #[allow(unused)]
    pub fn is_busy(&self) -> bool {
        matches!(self.state, AppState::Recording)
            || self.playback_state == PlaybackState::Playing // PartialEq
    }
}
// write logic for RecorderState without audio
// unit test the entire workflow without needing audio


// -------------------------
// Tests
// -------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn simulate_recording(recorder: &mut RecorderState, data: Vec<f32>) {
        if let Some(ref mut seg) = recorder.current {
            Arc::make_mut(&mut seg.samples).extend(data);
        }
    }

    #[test]
    fn test_full_workflow() {
        let mut rec = RecorderState::new(48000, 1);

        rec.start_recording();
        simulate_recording(&mut rec, vec![1.0, 2.0, 3.0]);
        rec.stop_recording();
        rec.approve();
        assert_eq!(rec.get_segment_count(), 1);

        rec.start_recording();
        simulate_recording(&mut rec, vec![4.0, 5.0]);
        rec.stop_recording();
        rec.approve();
        assert_eq!(rec.get_segment_count(), 2);

        rec.delete_segment(0);
        assert_eq!(rec.get_segment_count(), 1);
        assert_eq!(*rec.project.segments[0].samples, vec![4.0, 5.0]);
    }

    #[test]
    fn test_retry_logic() {
        let mut rec = RecorderState::new(48000, 1);

        rec.start_recording();
        simulate_recording(&mut rec, vec![1.0]);
        rec.stop_recording();
        rec.approve();

        rec.retry_segment(0);
        simulate_recording(&mut rec, vec![9.9]);
        rec.stop_recording();
        rec.approve();

        assert_eq!(*rec.project.segments[0].samples, vec![9.9]);
        assert_eq!(rec.get_segment_count(), 1);
    }

    #[test]
    fn test_insert_logic() {
        let mut rec = RecorderState::new(48000, 1);

        rec.start_recording();
        simulate_recording(&mut rec, vec![1.0]);
        rec.stop_recording();
        rec.approve();

        rec.insert_segment(0);
        simulate_recording(&mut rec, vec![2.0]);
        rec.stop_recording();
        rec.approve();

        assert_eq!(rec.get_segment_count(), 2);
        assert_eq!(*rec.project.segments[0].samples, vec![1.0]);
        assert_eq!(*rec.project.segments[1].samples, vec![2.0]);
    }

    #[test]
    fn test_reject_recording() {
        let mut rec = RecorderState::new(48000, 1);
        rec.start_recording();
        simulate_recording(&mut rec, vec![1.0, 1.0, 1.0]);
        rec.stop_recording();
        rec.reject();

        assert_eq!(rec.get_segment_count(), 0);
        assert!(rec.current.is_none());
    }

    #[test]
    fn test_silence_insert_and_expand() {
        let mut rec = RecorderState::new(48000, 1);

        // record two segments
        rec.start_recording();
        simulate_recording(&mut rec, vec![1.0; 48000]); // 1s
        rec.stop_recording();
        rec.approve();

        rec.start_recording();
        simulate_recording(&mut rec, vec![2.0; 48000]); // 1s
        rec.stop_recording();
        rec.approve();

        // insert 0.5s silence between them
        let ok = rec.insert_silence_after(0, 0.5);
        assert!(ok);
        assert_eq!(rec.get_segment_count(), 3);
        assert!(rec.project.segments[1].is_silence);
        assert_eq!(rec.project.segments[1].samples.len(), 24000); // 0.5 * 48000

        // expand that silence by another 0.5s -> 1s total
        let ok = rec.expand_silence(1, 0.5);
        assert!(ok);
        assert_eq!(rec.project.segments[1].samples.len(), 48000); // 1.0 * 48000

        // expanding a non-silence segment should fail
        let ok = rec.expand_silence(0, 0.5);
        assert!(!ok);
    }

    #[test]
    fn test_silence_is_flagged() {
        let seg = RecorderState::make_silence(2.0, 44100);
        assert!(seg.is_silence);
        assert_eq!(seg.samples.len(), 88200);
        assert!(seg.samples.iter().all(|&s| s == 0.0));
    }

    fn recorded(rec: &mut RecorderState, v: Vec<f32>) {
        rec.start_recording();
        simulate_recording(rec, v);
        rec.stop_recording();
        rec.approve();
    }

    #[test]
    fn test_rename_trims_clears_and_validates() {
        let mut rec = RecorderState::new(48000, 1);
        recorded(&mut rec, vec![1.0]);

        assert!(rec.rename_segment(0, Some("  Intro  ".into())));
        assert_eq!(rec.project.segments[0].label.as_deref(), Some("Intro"));
        assert!(!rec.rename_segment(0, Some("Intro".into()))); // unchanged -> no-op
        assert!(!rec.rename_segment(5, Some("x".into())));     // out of range
        assert!(rec.rename_segment(0, Some("   ".into())));    // blank clears
        assert!(rec.project.segments[0].label.is_none());

        rec.rename_segment(0, Some("é".repeat(200)));
        assert_eq!(rec.project.segments[0].label.as_ref().unwrap().chars().count(), MAX_LABEL_CHARS);
    }

    #[test]
    fn test_label_survives_retry_and_delete_shift() {
        let mut rec = RecorderState::new(48000, 1);
        recorded(&mut rec, vec![1.0]);
        recorded(&mut rec, vec![2.0]);
        rec.rename_segment(1, Some("Chapter 1".into()));

        rec.retry_segment(1);
        simulate_recording(&mut rec, vec![9.0]);
        rec.stop_recording();
        rec.approve();
        assert_eq!(*rec.project.segments[1].samples, vec![9.0]);
        assert_eq!(rec.project.segments[1].label.as_deref(), Some("Chapter 1"));

        rec.delete_segment(0); // label moves with its segment
        assert_eq!(rec.project.segments[0].label.as_deref(), Some("Chapter 1"));
    }

    #[test]
    fn test_move_segment() {
        let mut rec = RecorderState::new(48000, 1);
        for v in [1.0, 2.0, 3.0, 4.0] { recorded(&mut rec, vec![v]); }
        rec.rename_segment(0, Some("A".into()));
        let order = |r: &RecorderState| r.project.segments.iter().map(|s| s.samples[0]).collect::<Vec<_>>();

        assert!(rec.move_segment(0, 1));                       // down one: swap with neighbour
        assert_eq!(order(&rec), vec![2.0, 1.0, 3.0, 4.0]);
        assert_eq!(rec.project.segments[1].label.as_deref(), Some("A")); // label travels
        assert!(rec.move_segment(1, 3));                       // jump to the end
        assert_eq!(order(&rec), vec![2.0, 3.0, 4.0, 1.0]);
        assert!(rec.move_segment(3, 0));                       // and back to the front
        assert_eq!(order(&rec), vec![1.0, 2.0, 3.0, 4.0]);

        assert!(!rec.move_segment(2, 2));                      // same spot
        assert!(!rec.move_segment(0, 4));                      // past the end
        assert!(!rec.move_segment(9, 0));
        rec.start_recording();
        assert!(!rec.move_segment(0, 1));                      // not while recording
    }

    #[test]
    fn test_move_is_undoable() {
        let mut rec = RecorderState::new(48000, 1);
        for v in [1.0, 2.0] {
            dispatch_command(&mut rec, Command::StartRecording);
            simulate_recording(&mut rec, vec![v]);
            dispatch_command(&mut rec, Command::StopRecording);
            dispatch_command(&mut rec, Command::Approve);
        }
        dispatch_command(&mut rec, Command::MoveSegment(0, 1));
        assert_eq!(*rec.project.segments[0].samples, vec![2.0]);
        dispatch_command(&mut rec, Command::Undo);
        assert_eq!(*rec.project.segments[0].samples, vec![1.0]);
        dispatch_command(&mut rec, Command::Redo);
        assert_eq!(*rec.project.segments[0].samples, vec![2.0]);
    }

    #[test]
    fn test_rename_is_undoable() {
        let mut rec = RecorderState::new(48000, 1);
        dispatch_command(&mut rec, Command::StartRecording);
        simulate_recording(&mut rec, vec![1.0]);
        dispatch_command(&mut rec, Command::StopRecording);
        dispatch_command(&mut rec, Command::Approve);
        dispatch_command(&mut rec, Command::RenameSegment(0, Some("Intro".into())));
        assert_eq!(rec.project.segments[0].label.as_deref(), Some("Intro"));
        dispatch_command(&mut rec, Command::Undo);
        assert!(rec.project.segments[0].label.is_none());
        dispatch_command(&mut rec, Command::Redo);
        assert_eq!(rec.project.segments[0].label.as_deref(), Some("Intro"));
    }

    #[test]
    fn test_save_load_roundtrip_and_legacy_files() {
        let dir = std::env::temp_dir();

        // new format keeps labels
        let mut rec = RecorderState::new(48000, 1);
        recorded(&mut rec, vec![0.25, 0.5]);
        rec.rename_segment(0, Some("Take 2".into()));
        let new_path = dir.join("pos_test_new.bin").to_string_lossy().to_string();
        rec.set_save_path(new_path.clone());
        rec.save_to_disk();
        rec.flush_saves().unwrap();
        let mut loaded = RecorderState::new(48000, 1);
        loaded.load_from_disk(new_path).unwrap();
        assert_eq!(loaded.project.segments[0].label.as_deref(), Some("Take 2"));
        assert_eq!(*loaded.project.segments[0].samples, vec![0.25, 0.5]);

        // a file written by the previous version (no header, no label) still opens
        let old = ProjectV1 {
            segments: vec![
                SegmentV1 { samples: vec![1.0; 10], is_silence: false },
                SegmentV1 { samples: vec![0.0; 5], is_silence: true },
            ],
            sample_rate: 44100, channels: 1, editing_index: None,
        };
        let old_path = dir.join("pos_test_old.bin").to_string_lossy().to_string();
        std::fs::write(&old_path, bincode::serialize(&old).unwrap()).unwrap();
        let mut loaded = RecorderState::new(48000, 1);
        loaded.load_from_disk(old_path).unwrap();
        assert_eq!(loaded.get_segment_count(), 2);
        assert_eq!(loaded.project.sample_rate, 44100);
        assert!(loaded.project.segments[1].is_silence);
        assert!(loaded.project.segments.iter().all(|s| s.label.is_none()));
        assert!(loaded.script.is_empty());
    }

    #[test]
    fn test_script_travels_with_project() {
        let dir = std::env::temp_dir();
        let mut rec = RecorderState::new(48000, 1);
        recorded(&mut rec, vec![0.1, 0.2]);
        rec.script = "# Intro\n\nHello **world**.".to_string();
        rec.script_block = 1;
        let path = dir.join("pos_test_script.bin").to_string_lossy().to_string();
        rec.set_save_path(path.clone());
        rec.save_to_disk();
        rec.flush_saves().unwrap(); // saving happens in the background

        let mut other = RecorderState::new(48000, 1);
        other.load_from_disk(path.clone()).unwrap();
        assert_eq!(other.script, "# Intro\n\nHello **world**.");
        assert_eq!(other.script_block, 1);
        assert_eq!(other.script_gen, 1);
        assert_eq!(*other.project.segments[0].samples, vec![0.1, 0.2]);

        // a v2 file (project only, no script) still opens with an empty script
        let v2 = dir.join("pos_test_v2.bin");
        let v2_layout = ProjectV2 {
            segments: vec![SegmentV2 { samples: vec![0.1, 0.2], is_silence: false, label: Some("old".into()) }],
            sample_rate: 48000, channels: 1, editing_index: None,
        };
        let mut bytes = PROJECT_MAGIC_V2.to_vec();
        bytes.extend(bincode::serialize(&v2_layout).unwrap());
        std::fs::write(&v2, bytes).unwrap();
        let mut old = RecorderState::new(48000, 1);
        old.script = "stale".into();
        old.load_from_disk(v2.to_string_lossy().to_string()).unwrap();
        assert_eq!(old.get_segment_count(), 1);
        assert!(old.script.is_empty());
        assert_eq!(old.project.segments[0].label.as_deref(), Some("old"));
        assert!(!old.project.segments[0].needs_retry);

        // a real v3 file (old segment layout + script)
        let mut bytes = PROJECT_MAGIC_V3.to_vec();
        bytes.extend(bincode::serialize(&v2_layout).unwrap());
        bytes.extend(bincode::serialize(&ScriptBlob { text: "v3 script".into(), block: 2 }).unwrap());
        let v3 = dir.join("pos_test_v3.bin");
        std::fs::write(&v3, bytes).unwrap();
        old.load_from_disk(v3.to_string_lossy().to_string()).unwrap();
        assert_eq!((old.script.as_str(), old.script_block), ("v3 script", 2));
        assert_eq!(old.project.segments[0].label.as_deref(), Some("old"));
        assert!(!old.project.segments[0].needs_retry);

        // a v4 file whose script bytes are cut off still gives the audio back
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - 6);
        let cut = dir.join("pos_test_cut.bin");
        std::fs::write(&cut, bytes).unwrap();
        let mut c = RecorderState::new(48000, 1);
        c.load_from_disk(cut.to_string_lossy().to_string()).unwrap();
        assert_eq!(c.get_segment_count(), 1);
        assert!(c.script.is_empty());
    }

    #[test]
    fn test_needs_retry_toggle_undo_retake_and_persist() {
        let mut rec = RecorderState::new(48000, 1);
        for v in [1.0, 2.0, 3.0] { recorded(&mut rec, vec![v]); rec.save_state(); }

        dispatch_command(&mut rec, Command::ToggleNeedsRetry(1));
        assert!(rec.project.segments[1].needs_retry);
        dispatch_command(&mut rec, Command::Undo);
        assert!(!rec.project.segments[1].needs_retry);
        dispatch_command(&mut rec, Command::Redo);
        assert!(rec.project.segments[1].needs_retry);

        assert_eq!(rec.next_flagged(None), Some(1));
        assert_eq!(rec.next_flagged(Some(1)), Some(1)); // wraps back to the only one
        assert_eq!(rec.flagged_count(), 1);

        let path = std::env::temp_dir().join("pos_test_flag.bin").to_string_lossy().to_string();
        rec.set_save_path(path.clone());
        rec.save_to_disk();
        rec.flush_saves().unwrap();
        let mut loaded = RecorderState::new(48000, 1);
        loaded.load_from_disk(path).unwrap();
        assert!(loaded.project.segments[1].needs_retry);

        // a rejected retake keeps the flag, an approved one clears it
        rec.retry_segment(1);
        rec.stop_recording();
        rec.reject();
        assert!(rec.project.segments[1].needs_retry);
        rec.retry_segment(1);
        assert!(!rec.toggle_needs_retry(0)); // not while recording
        rec.stop_recording();
        rec.approve();
        assert!(!rec.project.segments[1].needs_retry);
        assert_eq!(rec.next_flagged(None), None);

        rec.insert_silence_after(0, 0.5);
        assert!(!rec.toggle_needs_retry(1)); // not on silence
        assert!(!rec.toggle_needs_retry(99));
    }

    #[test]
    fn test_trim_and_silence_undo_one_step_and_autosave() {
        let mut rec = RecorderState::new(10, 1);
        let path = std::env::temp_dir().join("pos_test_order.bin").to_string_lossy().to_string();
        rec.set_save_path(path.clone());
        recorded(&mut rec, vec![1.0; 100]);
        rec.save_state();

        let lens = |r: &RecorderState| r.project.segments.iter().map(|s| s.samples.len()).collect::<Vec<_>>();
        for cmd in [
            Command::TrimStart(Some(0), 1.0),
            Command::TrimEnd(Some(0), 1.0),
            Command::InsertSilenceAfter(0, 1.0),
            Command::ExpandSilence(1, 1.0),
        ] {
            let before = lens(&rec);
            dispatch_command(&mut rec, cmd);
            let after = lens(&rec);
            assert_ne!(before, after);

            // the file on disk already has the edit
            rec.flush_saves().unwrap();
            let mut disk = RecorderState::new(10, 1);
            disk.load_from_disk(path.clone()).unwrap();
            assert_eq!(lens(&disk), after);

            // flag, then one undo removes only the flag
            dispatch_command(&mut rec, Command::ToggleNeedsRetry(0));
            dispatch_command(&mut rec, Command::Undo);
            assert!(!rec.project.segments[0].needs_retry);
            assert_eq!(lens(&rec), after);

            // the next undo removes only the edit
            dispatch_command(&mut rec, Command::Undo);
            assert_eq!(lens(&rec), before);
            dispatch_command(&mut rec, Command::Redo);
            assert_eq!(lens(&rec), after);
        }
    }

    #[test]
    fn test_audio_is_shared_and_file_layout_unchanged() {
        let mut rec = RecorderState::new(48000, 1);
        recorded(&mut rec, vec![1.0, 2.0, 3.0]);
        rec.save_state();
        dispatch_command(&mut rec, Command::ToggleNeedsRetry(0));
        // history snapshots point at the same buffer, not a copy
        let live = &rec.project.segments[0].samples;
        assert!(rec.history.iter().filter(|p| !p.segments.is_empty())
            .all(|p| Arc::ptr_eq(&p.segments[0].samples, live)));

        // Arc<Vec<f32>> is written byte for byte like Vec<f32>
        let plain = (vec![1.0_f32, 2.0, 3.0], false, None::<String>, true);
        assert_eq!(bincode::serialize(&rec.project.segments[0]).unwrap(),
                   bincode::serialize(&plain).unwrap());
    }

    #[test]
    fn test_background_save_keeps_latest_and_undo_redo_autosave() {
        let path = std::env::temp_dir().join("pos_test_bg.bin").to_string_lossy().to_string();
        let mut rec = RecorderState::new(48000, 1);
        rec.set_save_path(path.clone());
        recorded(&mut rec, vec![1.0; 1000]);
        rec.save_state();
        for _ in 0..21 { dispatch_command(&mut rec, Command::ToggleNeedsRetry(0)); }

        let on_disk = |rec: &RecorderState| {
            rec.flush_saves().unwrap();
            let mut disk = RecorderState::new(48000, 1);
            disk.load_from_disk(path.clone()).unwrap();
            disk.project.segments[0].needs_retry
        };
        assert!(on_disk(&rec));
        dispatch_command(&mut rec, Command::Undo);
        assert!(!on_disk(&rec));
        dispatch_command(&mut rec, Command::Redo);
        assert!(on_disk(&rec));

        rec.set_save_path("/no/such/dir/x.bin".to_string());
        rec.save_to_disk();
        assert!(rec.flush_saves().is_err());
        assert!(rec.save_error().is_some());
    }

    // test the Command enum dispatch these are only
    // commands that don't involve audio I/O can be tested directly
    #[test]
    fn test_command_dispatch() {
        let mut rec = RecorderState::new(48000, 1);

        dispatch_command(&mut rec, Command::StartRecording);
        simulate_recording(&mut rec, vec![0.5]);
        dispatch_command(&mut rec, Command::StopRecording);
        dispatch_command(&mut rec, Command::Approve);
        assert_eq!(rec.get_segment_count(), 1);

        dispatch_command(&mut rec, Command::DeleteSegment(0));
        assert_eq!(rec.get_segment_count(), 0);
    }
}

// state dispatch, called by main, no audio I/O, no threads
// Note: audio_output commands(PlaySegment, PlayAll, PlayFrom) are handled in main
// because they need hold Arc<Mutex<RecorderState>> + threads and file I/O
pub fn dispatch_command(rec: &mut RecorderState, cmd: Command) {
    match cmd {
        Command::StartRecording           => rec.start_recording(),
        Command::StopRecording            => rec.stop_recording(),
        Command::Approve                  => { rec.approve(); rec.save_state(); }
        Command::Reject                   => rec.reject(),
        Command::RetryCurrentTake         => rec.retry_current_take(), // saved in prev_current
        Command::RetrySegment(i)          => { rec.retry_segment(i); rec.save_state(); }
        Command::InsertAfter(i)           => { rec.insert_segment(i); rec.save_state(); }
        Command::DeleteSegment(i)         => { rec.delete_segment(i); rec.save_state(); }
        Command::TrimStart(idx, secs)     => { rec.trim_start(idx, secs); } // saved in prev_current
        Command::TrimEnd(idx, secs)       => { rec.trim_end(idx, secs); }
        Command::InsertSilenceAfter(i, s) => { if rec.insert_silence_after(i, s) { rec.save_state(); } }
        Command::ExpandSilence(i, s)      => { if rec.expand_silence(i, s) { rec.save_state(); } }
        Command::MoveSegment(from, to)    => {
            if rec.move_segment(from, to) { rec.save_state(); }
            else { eprintln!("[move] rejected {} -> {} (segments: {}, idle: {})",
                             from, to, rec.project.segments.len(), rec.state == AppState::Idle); }
        }
        Command::RenameSegment(i, label)  => { if rec.rename_segment(i, label) { rec.save_state(); } }
        Command::ToggleNeedsRetry(i)      => { if rec.toggle_needs_retry(i) { rec.save_state(); } }
        Command::StopPlayback             => {} // handled in main.rs via AtomicBool
        Command::Undo                     => { rec.undo(); }
        Command::Redo                     => { rec.redo(); }
        _ => {}
    }
}
