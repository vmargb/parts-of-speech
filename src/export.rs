use hound; // write wav files
use crate::state::Project;

// iterate through every segment in the project
// then convert the internal f32 samples to i16 (standard WAV format)
// Write them sequentially to output.wav, which "appends" every chunk into one file

pub fn export_wav(project: &Project, path: &str) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: project.channels,
        sample_rate: project.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let fail = |e: &dyn std::fmt::Display| format!("{}: {}", path, e);
    let mut writer = hound::WavWriter::create(path, spec).map_err(|e| fail(&e))?;

    for seg in &project.segments {
        for &sample in seg.samples.iter() {
            let s = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            writer.write_sample(s).map_err(|e| fail(&e))?;
        }
    }

    writer.finalize().map_err(|e| fail(&e))?;
    Ok(())
}

// per-segment export

use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct SegmentExport {
    pub dir: PathBuf,
    pub written: usize,
    pub skipped_empty: usize,
}

// make a segment label safe to use in a file name on Windows, macOS and Linux
pub fn sanitize_label(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    // collapse runs of whitespace, then drop trailing dots / spaces (not allowed on Windows)
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c: char| c == '.' || c == ' ');
    trimmed.chars().take(80).collect::<String>().trim_end().to_string()
}

// `index` is 0-based, the file number is 1-based like the numbers shown in the app
pub fn segment_file_name(index: usize, total: usize, label: Option<&str>) -> String {
    let width = total.to_string().len().max(3);
    let num = format!("{:0width$}", index + 1, width = width);
    match label.map(sanitize_label).filter(|l| !l.is_empty()) {
        Some(l) => format!("{} - {}.wav", num, l),
        None => format!("{}.wav", num),
    }
}

pub fn export_segments(project: &Project, dir: &Path) -> Result<SegmentExport, String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("could not create {}: {}", dir.display(), e))?;

    let spec = hound::WavSpec {
        channels: project.channels,
        sample_rate: project.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let total = project.segments.len();
    let (mut written, mut skipped_empty) = (0, 0);
    for (i, seg) in project.segments.iter().enumerate() {
        if seg.samples.is_empty() { skipped_empty += 1; continue; }
        let path = dir.join(segment_file_name(i, total, seg.label.as_deref()));
        let fail = |e: &dyn std::fmt::Display| format!("{}: {}", path.display(), e);

        let mut writer = hound::WavWriter::create(&path, spec).map_err(|e| fail(&e))?;
        for &sample in seg.samples.iter() {
            let s = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            writer.write_sample(s).map_err(|e| fail(&e))?;
        }
        writer.finalize().map_err(|e| fail(&e))?;
        written += 1;
    }
    Ok(SegmentExport { dir: dir.to_path_buf(), written, skipped_empty })
}
