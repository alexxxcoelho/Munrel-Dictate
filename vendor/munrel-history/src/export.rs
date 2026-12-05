// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Copy / export formats of a record version (the record page's ⋯ menu),
//! and the files written to the Downloads folder.

use std::fs;
use std::path::{Path, PathBuf};

use crate::{err, Error, Record, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Plain,
    Markdown,
    Timecodes,
    Srt,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Plain | Format::Timecodes => "txt",
            Format::Markdown => "md",
            Format::Srt => "srt",
        }
    }
}

fn srt_clock(secs: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},000",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// The text of `version_id` in `format`. Turns (who, time) apply to the
/// Original of a diarized record only.
pub fn render(record: &Record, version_id: &str, format: Format) -> Result<String> {
    let version = record
        .versions
        .iter()
        .find(|v| v.id == version_id)
        .ok_or_else(|| Error(format!("version inconnue : {version_id}")))?;
    let timed = version.timed && version.id == "raw" && record.turns.len() == version.blocks.len();
    let turns = || record.turns.iter().zip(&version.blocks);
    Ok(match format {
        Format::Plain if timed => turns()
            .map(|(t, b)| format!("{}: {b}", t.who))
            .collect::<Vec<_>>()
            .join("\n\n"),
        Format::Plain => version.blocks.join("\n\n"),
        Format::Markdown => {
            let body = if timed {
                turns()
                    .map(|(t, b)| format!("**{}** · {}\n{b}", t.who, t.time))
                    .collect::<Vec<_>>()
                    .join("\n\n")
            } else {
                version.blocks.join("\n\n")
            };
            format!("# {}\n\n{body}\n", record.title)
        }
        Format::Timecodes if timed => turns()
            .map(|(t, b)| format!("[{}] {}: {b}", t.time, t.who))
            .collect::<Vec<_>>()
            .join("\n"),
        Format::Timecodes => return err("cette version n’a pas d’horodatage"),
        Format::Srt => {
            let total = record.duration_ms / 1000;
            let cues: Vec<(u64, u64, String)> = if timed {
                record
                    .turns
                    .iter()
                    .enumerate()
                    .zip(&version.blocks)
                    .map(|((i, t), b)| {
                        let end = record.turns.get(i + 1).map_or(total, |n| n.at_secs as u64);
                        (
                            t.at_secs as u64,
                            end.max(t.at_secs as u64 + 1),
                            format!("{}: {b}", t.who),
                        )
                    })
                    .collect()
            } else {
                vec![(0, total.max(1), version.blocks.join(" "))]
            };
            cues.iter()
                .enumerate()
                .map(|(i, (s, e, t))| {
                    format!("{}\n{} --> {}\n{t}\n", i + 1, srt_clock(*s), srt_clock(*e))
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
    })
}

/// `~/Downloads`.
pub fn downloads_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Downloads")
}

fn file_stem(title: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim().trim_end_matches('…').trim();
    if clean.is_empty() {
        "Enregistrement".into()
    } else {
        clean.chars().take(80).collect()
    }
}

/// Writes `bytes` as `<title>.<ext>` in `dir` (« (2) », « (3) »… when taken).
pub fn write_file(dir: &Path, title: &str, ext: &str, bytes: &[u8]) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let stem = file_stem(title);
    let mut path = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    fs::write(&path, bytes)?;
    Ok(path)
}

/// The record's audio, decrypted, in `dir`. One track: the file in its own
/// format. Several (a meeting's microphone and system tracks, a multi-file
/// import): every track as `<title> · <track>.<ext>`, plus their mix as
/// `<title>.flac` — the path returned.
pub fn export_audio(record: &Record, dir: &Path) -> Result<PathBuf> {
    let part = record
        .audio
        .as_ref()
        .ok_or_else(|| Error("aucun audio pour cet enregistrement".into()))?;
    let tracks = part.playback_tracks();
    if let [one] = tracks.as_slice() {
        let (bytes, ext) = crate::audio::plain_track_bytes(one)?;
        return write_file(dir, &record.title, &ext, &bytes);
    }
    for (i, track) in tracks.iter().enumerate() {
        let (bytes, ext) = crate::audio::plain_track_bytes(track)?;
        let name = track
            .label
            .clone()
            .unwrap_or_else(|| match track.role.as_str() {
                "microphone" => "micro".into(),
                "system" => "système".into(),
                _ => format!("piste {}", i + 1),
            });
        write_file(dir, &format!("{} · {name}", record.title), &ext, &bytes)?;
    }
    let mixed = crate::audio::playable_wav(&record.id, part)?;
    let flac = mixed.with_extension("export.flac");
    let status = std::process::Command::new("/usr/bin/afconvert")
        .args(["-f", "flac", "-d", "flac"])
        .arg(&mixed)
        .arg(&flac)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return err("encodage FLAC du mixage impossible");
    }
    let bytes = fs::read(&flac)?;
    let _ = fs::remove_file(&flac);
    write_file(dir, &record.title, "flac", &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Turn, Version};

    fn record() -> Record {
        Record {
            id: "1".into(),
            title: "Réunion".into(),
            kind: "meeting".into(),
            ask: false,
            words: 4,
            duration_ms: 60_000,
            transcription_ms: None,
            delivery_ms: None,
            created_at: String::new(),
            when: String::new(),
            audio: None,
            turns: vec![
                Turn {
                    time: "00:00".into(),
                    at_secs: 0,
                    who: "Sam".into(),
                    slot: 1,
                },
                Turn {
                    time: "00:30".into(),
                    at_secs: 30,
                    who: "Claire".into(),
                    slot: 2,
                },
            ],
            shares: vec![],
            versions: vec![Version {
                id: "raw".into(),
                label: "Original".into(),
                kind: "raw",
                meta: String::new(),
                text: String::new(),
                timed: true,
                blocks: vec!["Bonjour.".into(), "Salut.".into()],
                duration_ms: None,
            }],
            suggestion: None,
        }
    }

    #[test]
    fn formats() {
        let r = record();
        assert_eq!(
            render(&r, "raw", Format::Timecodes).unwrap(),
            "[00:00] Sam: Bonjour.\n[00:30] Claire: Salut."
        );
        let srt = render(&r, "raw", Format::Srt).unwrap();
        assert!(srt.starts_with("1\n00:00:00,000 --> 00:00:30,000\nSam: Bonjour.\n"));
        assert!(srt.contains("00:00:30,000 --> 00:01:00,000"));
    }
}
