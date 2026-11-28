//! Recent transcripts: `~/.local/share/hako/voice/history.jsonl` (one
//! `HistoryEntry` per line, oldest first), with an optional 16 kHz WAV per
//! entry next to it.

use super::sounds::write_wav;
use super::write_bytes_atomic;
use anyhow::{Context, Result};
use hako_core::voice::{HistoryEntry, SAMPLE_RATE};
use std::path::{Path, PathBuf};
use tracing::warn;

const FILE: &str = "history.jsonl";

pub struct History {
    dir: PathBuf,
}

/// A line of the file: an entry, or anything else (kept as it is).
enum Line {
    Entry(HistoryEntry),
    Other(Vec<u8>),
}

fn entries(lines: Vec<Line>) -> Vec<HistoryEntry> {
    lines
        .into_iter()
        .filter_map(|l| match l {
            Line::Entry(e) => Some(e),
            Line::Other(_) => None,
        })
        .collect()
}

impl History {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Every line, oldest first (no file: none). A line that is no entry
    /// (hand edits, a bad byte) is kept, so a rewrite never drops it.
    fn read(&self) -> Result<Vec<Line>> {
        let path = self.dir.join(FILE);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        Ok(bytes
            .split(|&b| b == b'\n')
            .filter(|l| !l.trim_ascii().is_empty())
            .map(
                |l| match serde_json::from_str(&String::from_utf8_lossy(l)) {
                    Ok(e) => Line::Entry(e),
                    Err(_) => Line::Other(l.to_vec()),
                },
            )
            .collect())
    }

    /// Every entry, oldest first; lines that are no entry are skipped.
    pub fn load(&self) -> Result<Vec<HistoryEntry>> {
        self.read().map(entries)
    }

    /// Append a transcript (with its audio when `audio` is given), keeping
    /// the newest `keep`; 0 keeps nothing and deletes the history.
    pub fn add(
        &self,
        mut entry: HistoryEntry,
        audio: Option<(&[f32], u64)>,
        keep: u32,
    ) -> Result<Vec<HistoryEntry>> {
        if keep == 0 {
            self.clear()?;
            return Ok(Vec::new());
        }
        // Read first: an unreadable file is never replaced by this entry alone.
        let mut lines = self.read()?;
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        if let Some((pcm, session)) = audio {
            let name = format!("{}-{session}.wav", entry.at);
            write_wav(&self.dir.join(&name), pcm, SAMPLE_RATE)?;
            entry.audio = Some(name);
        }
        let wav = entry.audio.clone();
        lines.push(Line::Entry(entry));
        let saved = self.save(lines, keep);
        if let (Err(_), Some(name)) = (&saved, wav) {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
        saved
    }

    /// Keep the newest `keep` entries (0: delete the history).
    pub fn trim(&self, keep: u32) -> Result<Vec<HistoryEntry>> {
        if keep == 0 {
            self.clear()?;
            return Ok(Vec::new());
        }
        let lines = self.read()?;
        let count = lines.iter().filter(|l| matches!(l, Line::Entry(_))).count();
        if count <= keep as usize {
            return Ok(entries(lines));
        }
        self.save(lines, keep)
    }

    /// Write `lines` without the oldest entries past `keep` (their audio
    /// goes once the file is written); other lines stay where they are.
    fn save(&self, lines: Vec<Line>, keep: u32) -> Result<Vec<HistoryEntry>> {
        let count = lines.iter().filter(|l| matches!(l, Line::Entry(_))).count();
        let mut drop = count.saturating_sub(keep as usize);
        let (mut text, mut kept, mut dropped) = (Vec::new(), Vec::new(), Vec::new());
        for line in lines {
            match line {
                Line::Entry(e) if drop > 0 => {
                    drop -= 1;
                    dropped.push(e);
                }
                Line::Entry(e) => {
                    text.extend_from_slice(serde_json::to_string(&e)?.as_bytes());
                    text.push(b'\n');
                    kept.push(e);
                }
                Line::Other(raw) => {
                    text.extend_from_slice(&raw);
                    text.push(b'\n');
                }
            }
        }
        let path = self.dir.join(FILE);
        write_bytes_atomic(&path, &text)?;
        for old in &dropped {
            self.remove_audio(old);
        }
        Ok(kept)
    }

    /// Delete every entry and its audio (an unreadable file goes too, its
    /// audio stays).
    pub fn clear(&self) -> Result<()> {
        match self.load() {
            Ok(entries) => entries.iter().for_each(|e| self.remove_audio(e)),
            Err(e) => warn!("voice history: {e:#}"),
        }
        match std::fs::remove_file(self.dir.join(FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("delete {}", self.dir.join(FILE).display()))
            }
            _ => Ok(()),
        }
    }

    fn remove_audio(&self, e: &HistoryEntry) {
        // A plain file name only: the file may have been edited by hand.
        if let Some(name) = e.audio.as_deref().filter(|n| plain_name(n)) {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
    }
}

fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && Path::new(name).file_name() == Some(name.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(at: u64, text: &str) -> HistoryEntry {
        HistoryEntry {
            at,
            text: text.into(),
            model: "m".into(),
            audio: None,
        }
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hako-voice-hist-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn keeps_the_newest_entries_and_their_audio() {
        let d = dir("keep");
        let h = History::new(d.clone());
        h.add(entry(1, "one"), Some((&[0.0; 160], 1)), 2).unwrap();
        h.add(entry(2, "two"), None, 2).unwrap();
        let got = h.add(entry(3, "three"), Some((&[0.5; 160], 3)), 2).unwrap();
        assert_eq!(
            got.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            ["two", "three"]
        );
        assert_eq!(h.load().unwrap(), got);
        // The dropped entry's WAV went with it; the kept one is there.
        assert!(!d.join("1-1.wav").exists());
        assert!(d.join("3-3.wav").exists());
        assert_eq!(&std::fs::read(d.join("3-3.wav")).unwrap()[0..4], b"RIFF");

        assert_eq!(h.trim(1).unwrap().len(), 1);
        assert_eq!(h.load().unwrap()[0].text, "three");
        // 0 = off: everything goes.
        assert!(h.trim(0).unwrap().is_empty());
        assert!(!d.join(FILE).exists());
        assert!(!d.join("3-3.wav").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn bad_lines_are_skipped_and_audio_paths_stay_inside() {
        let d = dir("bad");
        std::fs::create_dir_all(&d).unwrap();
        let outside = d.with_extension("keep");
        std::fs::write(&outside, "x").unwrap();
        let mut evil = entry(1, "evil");
        evil.audio = Some(format!(
            "../{}",
            outside.file_name().unwrap().to_string_lossy()
        ));
        std::fs::write(
            d.join(FILE),
            format!("not json\n{}\n", serde_json::to_string(&evil).unwrap()),
        )
        .unwrap();
        let h = History::new(d.clone());
        assert_eq!(h.load().unwrap(), [evil]);
        h.clear().unwrap();
        assert!(outside.exists());
        let _ = std::fs::remove_file(outside);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn lines_that_are_no_entry_survive_a_rewrite() {
        let d = dir("other");
        std::fs::create_dir_all(&d).unwrap();
        let mut file = b"not json\n\xff\xfe bad bytes\n".to_vec();
        file.extend_from_slice(serde_json::to_string(&entry(1, "one")).unwrap().as_bytes());
        file.push(b'\n');
        std::fs::write(d.join(FILE), &file).unwrap();
        let h = History::new(d.clone());
        assert_eq!(h.load().unwrap(), [entry(1, "one")]);
        let got = h.add(entry(2, "two"), None, 1).unwrap();
        assert_eq!(got, [entry(2, "two")]);
        let text = std::fs::read(d.join(FILE)).unwrap();
        assert!(text.starts_with(b"not json\n\xff\xfe bad bytes\n"));
        assert_eq!(h.load().unwrap(), got);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn an_unreadable_history_is_never_saved_over() {
        let d = dir("unreadable");
        // A directory where the file goes: reading it fails.
        std::fs::create_dir_all(d.join(FILE)).unwrap();
        let h = History::new(d.clone());
        assert!(h.load().is_err());
        assert!(h.add(entry(1, "one"), Some((&[0.0; 160], 1)), 5).is_err());
        assert!(h.trim(1).is_err());
        assert!(d.join(FILE).is_dir());
        assert!(!d.join("1-1.wav").exists(), "no WAV without its entry");
        let _ = std::fs::remove_dir_all(d);
    }
}
