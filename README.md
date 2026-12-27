>**Talkback** is the term for when a producer or engineer communicates with a musician in the recording booth, typically via headphones, to give immediate feedback on a take like approving it as good or directing a redo with specific advice.

`Parts-Of-Speech` is a voice-recording application that implements the *talkback* workflow missing in most Audio editors. I built this out of frustration of doing long post-production editing inside Audacity and most video editors.


---

<p align="center">
    <img src="screenshots/demo1.png" alt="Full app demo" width="100%" />
</p>

<p align="center">
    <img src="screenshots/demo2.png" alt="UI detail 1" width="40%" />
    <img src="screenshots/demo3.png" alt="UI detail 2" width="40%" />
</p>


## The problem this solves

This tool is designed for recording long-form content like narration, podcasts, or voice-overs without the pressure of getting everything perfect in a single continuous take, similar to being in a 'recording booth' at a studio:

Traditional recording software forces you to choose between two frustrating workflows: either record everything in one giant file and edit out the mistakes later(which can take hours), or repeatedly stop and start and edit the recording repeatedly, which becomes tedious. This project offers a middle path. You record in short segments, review each one immediately, and decide on the spot whether to keep or redo the segment(including previous takes) with a single keypress. The good takes get appended to your project automatically. No need to mess around with the audio timeline.

You then just throw the exported output into your preferred editor and apply your effects in one go without further editing.


---

## Quick Start
Either download from [releases](https://github.com/vmargb/parts-of-speech/releases) or:

**Compile from source**
```bash
git clone https://github.com/vmargb/parts-of-speech.git
cd parts-of-speech
cargo run
```
and `cargo run -- --cli` for the CLI version.

## Dependencies

If compiling from source, install Rust with your package-manager or from [rustup.rs](https://rustup.rs)

**Linux**: Install ALSA development libraries (required for audio):

| Distro          | Command                                      |
|-----------------|----------------------------------------------|
| Ubuntu/Debian   | `sudo apt install libasound2-dev pkg-config` |
| Fedora          | `sudo dnf install alsa-lib-devel pkgconf`    |
| Arch            | `sudo pacman -S alsa-lib pkgconf`            |

**macOS**: Install Xcode Command Line Tools: `xcode-select --install` *(Uses CoreAudio)*

**Windows**: Install [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/#build-tools-for-visual-studio-2022) *(Uses WASAPI)*


---

## Script / Teleprompter

Paste your written script and read it right next to the recorder so that you don't have to keep jumping between applications. The script is autosaved and restored (including where you were up to).

**Writing a script** (plain text, with a little markdown):

| Syntax | Meaning |
| --- | --- |
| blank line | splits paragraphs. **One paragraph = one take** |
| `# Chapter 1` | section marker: shown, not read, skipped by auto-advance |
| `> smile, slower` | note to self: shown dim and italic, not read |
| `**word**` | emphasis (tinted) |
| `<!-- ... -->` | hidden comment |

You can also drop a `.txt` / `.md` file onto the window, or use **OPEN FILE…** in the editor.

**How it scrolls.** Text glides past a fixed reading line at your chosen **WPM** (default 150). Words you have already spoken dim, and the current word is highlighted.

- **ON REC** (default): scrolls only while a take is recording. It stays still during the pre-roll cue, and pauses when you stop.
- **MANUAL**: never moves by itself. Use the arrows, click a paragraph, or scroll the mouse wheel.
- **FREE-RUN**: scrolls continuously, for rehearsing.

**It follows your takes.** A new take always starts at the top of the current paragraph. **CONFIRM** moves on to the next paragraph, and **REJECT** / **TRY AGAIN** snap the script back to the start of the one you just flubbed, so a retake is a single keypress. Optionally (Settings -> Script) confirmed segments can be named after the line they read, so a 200-segment project is navigable by name. Both behaviours can be turned off in Settings.

| Key | Action |
| --- | --- |
| `Tab` | show / hide the script panel |
| `Up` / `Down` | previous / next paragraph (`PgUp` / `PgDn` = 3) |
| `[` / `]` | slower / faster (10 WPM) |
| `A` | auto-scroll on / off (run / pause in FREE-RUN) |
| `E` | edit the script (`Esc` to finish) |

The script is stored next to your settings as `script.md`.

---

## What about `noise-reduction`, `noise-gate`, `eq` etc.?
Parts of Speech is not intended to replace existing audio editors. Instead,
it is a **workflow** tool that lets you get the audio *right*, before
you drop it into something like Audacity. This creates a clear separation of concerns:
- Parts of speech: Complete your voice over
- Audacity/Audition: Apply effects

However, if some basic noise-reduction is strongly desired, then I may
consider implementing it in a future update.

---

## Command Summary (CLI)

| Key / Command    | Action       | Description                                       |
| -------------    | ------------ | ------------------------------------------------- |
| `r`              | Record       | Record a new segment                              |
| `s`              | Stop         | Stop recording to review the segment.             |
| `c`              | Confirm      | Approve the current segment.                      |
| `x`              | Reject       | Reject the current segment.                       |
| `t`              | Try again    | Reject the current segment and try again          |
| `p`              | Play         | Play the last recorded segment.                   |
| `p <n>`          | Play segment | Play segment number n.                            |
| `pa`             | Play all     | Play all segments in sequence (the full project). |
| `pa <n>`         | Play from    | Play from segment number n through to the end.    |
| `retry <n>`      | Retry        | Re-record segment number n.                       |
| `delete <n>`     | Delete       | Delete segment number n.                          |
| `insert <n>`     | Insert       | Insert a new segment after position n.            |
| `trim s/e <secs>`| Trim         | Trims the start and end of the segment by <secs>. |
| `label <n> [text]`| Label       | Name segment n (e.g. `label 3 Chapter 1`); no text clears it. |
| `q`              | List         | List all segments (with their labels).            |
| `e`              | Export       | Export all confirmed segments and exit.           |
| `es`             | Export split | Export every segment as its own numbered WAV into `./segments` (keeps running). |


### Workflow

1. **Record a Segment**:
   - Use the `r` command to start recording a new segment.

2. **Review the Segment**:
   - While recording, you have several options:
     - Press `c` to **confirm** the segment if you are satisfied with it.
     - Press `x` to **reject** the segment if you know it was bad.
     - Press `t` to **reject and try again** if you want to reject the current segment and instantly record a new one.

3. **Stop and Review (To listen again before deciding):**
   - Use the `s` command to stop recording which auto-plays the recorded segment for you. This allows you to perform the actions listed in step 2.

4. **Repeat:**
   - Repeat steps 1-3 until you have recorded all the necessary segments.

5. **Playback:**
   - Use `pa` to listen to the entire project, `pa <n>` to listen from segment n onward, or `p <n>` to play a single segment.
   - In the GUI, the segment that is currently playing is highlighted. Click a segment to select it and the PLAY ALL button becomes PLAY FROM #n (click the segment again to deselect).

6. **Edit Segments:**
   - Use `retry <n>`, `delete <n>`, and `insert <n>` to make any necessary adjustments to your segments.
   - Give segments names so long projects are easy to navigate: double-click a segment in the GUI (Enter saves, Esc cancels, blank clears) or use `label <n> <text>` in the CLI. A retake keeps its segment's name.

7. **Export:**
   - Once you are satisfied with all segments, use the `e` command to export all confirmed segments and exit the application.
