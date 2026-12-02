//! `cdrip songs`: work out which disc tracks belong to which song.
//!
//! Musicals and accompaniment discs split each song into many rehearsal-point tracks, and the
//! label lists songs, not tracks. Steps:
//!  1. Burst-read every audio track (offset-corrected, health-monitored).
//!  2. Song breaks: a boundary is a break when the last 3 s of track A plus the first 3 s of
//!     track B contain a run of ≥ 1 s below −65 dBFS on both channels. Looking 3 s either side
//!     (not just at the seam) catches a song that ends in silence and the next one fading in
//!     *before* its track index — which a seam-only check calls "continuous".
//!  3. Optional `--lyrics`: transcribe each group's guide-vocal channel with a locally cached
//!     faster-whisper model (embedded Python helper), so each song identifies itself.
//!  4. Align the label's titles to the groups in order (dynamic programming): titles keep their
//!     order, each goes to one group, groups left over are "unlisted" (interludes, play-offs).
//!     Lyrics matches score; where the evidence allows more than one placement the title is
//!     flagged `uncertain` with its candidates — never silently guessed.

use crate::scsi::Drive;
use crate::toc::{Toc, Track};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::{Path, PathBuf};

pub const SILENCE_DB: f32 = -65.0;
pub const MIN_BREAK_SECS: f64 = 1.0;
const WIN: usize = 11025; // 250 ms of stereo frames at 44.1 kHz
const EDGE_WINDOWS: usize = 12; // 3 s

/// Loudness (dBFS, louder of the two channels) of consecutive 250 ms windows.
pub fn window_db(pcm: &[u8]) -> Vec<f32> {
    let frames = pcm.len() / 4;
    let mut out = vec![];
    let mut i = 0;
    while i + WIN / 2 <= frames {
        let end = (i + WIN).min(frames);
        let (mut l, mut r) = (0f64, 0f64);
        for f in i..end {
            let a = i16::from_le_bytes([pcm[f * 4], pcm[f * 4 + 1]]) as f64;
            let b = i16::from_le_bytes([pcm[f * 4 + 2], pcm[f * 4 + 3]]) as f64;
            l += a * a;
            r += b * b;
        }
        let n = (end - i) as f64;
        let rms = (l / n).sqrt().max((r / n).sqrt());
        out.push((20.0 * (rms.max(1e-9) / 32768.0).log10()) as f32);
        i += WIN;
    }
    out
}

/// Longest silent run (seconds) across the boundary: tail windows of A then head windows of B.
pub fn boundary_silence(tail_a: &[f32], head_b: &[f32]) -> f64 {
    let mut best = 0usize;
    let mut run = 0usize;
    for &v in tail_a.iter().chain(head_b) {
        run = if v < SILENCE_DB { run + 1 } else { 0 };
        best = best.max(run);
    }
    best as f64 * 0.25
}

#[derive(Debug, Clone, Serialize)]
pub struct Group {
    pub group: usize,
    pub first_track: u8,
    pub last_track: u8,
    pub length: String,
    /// Silence found at the boundary before this group (None for the first group).
    pub break_silence_secs: Option<f64>,
    pub title: Option<String>,
    pub match_score: f64,
    /// True when the title could sit on another group with the same total evidence.
    pub uncertain: bool,
    /// Other groups this title could equally be on.
    pub alternatives: Vec<usize>,
    pub lyrics_excerpt: Option<String>,
    /// Best-matching title by lyrics alone, if any (useful when a song appears twice, e.g.
    /// instrumental and vocal versions).
    pub lyrics_best_title: Option<String>,
}

fn norm_tokens(s: &str) -> Vec<String> {
    let s = s.to_lowercase().replace(['“', '”', '‘', '’', '\''], "");
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// Title text used for matching: parenthetical qualifiers like "(Reprise)" or "(Finale)"
/// aren't sung, so they're dropped.
fn title_core(t: &str) -> Vec<String> {
    let mut out = String::new();
    let mut depth = 0;
    for c in t.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    norm_tokens(&out)
}

/// Evidence that `text` (lyrics) belongs to the song `title`.
/// Exact in-order occurrences of the title phrase score ≥ 1; otherwise the best partial
/// overlap of a same-length window (≥ 60% of the title's words) scores up to 0.6.
pub fn title_score(title: &str, text: &str) -> f64 {
    let t = title_core(title);
    let x = norm_tokens(text);
    if t.is_empty() || x.len() < t.len() {
        return 0.0;
    }
    let mut exact = 0;
    let mut best_partial = 0f64;
    for w in x.windows(t.len()) {
        if w == t.as_slice() {
            exact += 1;
        } else {
            let hit = t.iter().filter(|tok| w.contains(tok)).count() as f64 / t.len() as f64;
            best_partial = best_partial.max(hit);
        }
    }
    if exact > 0 {
        1.0 + 0.1 * exact.min(5) as f64
    } else if t.len() >= 2 && best_partial >= 0.6 {
        best_partial * 0.6
    } else {
        0.0
    }
}

/// Order-preserving assignment of `m` titles to `n` groups (n ≥ m), maximising total score.
/// Returns, per title, the set of groups it sits on in *some* optimal assignment
/// (len 1 = determined; > 1 = ambiguous), plus the optimal assignment chosen.
pub fn align(scores: &[Vec<f64>]) -> (Vec<usize>, Vec<Vec<usize>>) {
    let m = scores.len();
    let n = if m > 0 { scores[0].len() } else { 0 };
    const NEG: f64 = f64::NEG_INFINITY;
    // f[i][j]: best for first i titles within first j groups
    let mut f = vec![vec![NEG; n + 1]; m + 1];
    for j in 0..=n {
        f[0][j] = 0.0;
    }
    for i in 1..=m {
        for j in 1..=n {
            let skip = f[i][j - 1];
            let take = if f[i - 1][j - 1] > NEG { f[i - 1][j - 1] + scores[i - 1][j - 1] } else { NEG };
            f[i][j] = skip.max(take);
        }
    }
    // b[i][j]: best for titles i.. (0-based i) within groups j.. (0-based j)
    let mut b = vec![vec![NEG; n + 2]; m + 2];
    for j in 0..=n + 1 {
        b[m][j] = 0.0;
    }
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            let skip = b[i][j + 1];
            let take = if b[i + 1][j + 1] > NEG { b[i + 1][j + 1] + scores[i][j] } else { NEG };
            b[i][j] = skip.max(take);
        }
    }
    let best = f[m][n];
    let eps = 1e-9;
    let mut possible = vec![vec![]; m];
    for i in 0..m {
        for j in 0..n {
            if f[i][j] > NEG && b[i + 1][j + 1] > NEG && (f[i][j] + scores[i][j] + b[i + 1][j + 1] - best).abs() < eps {
                possible[i].push(j);
            }
        }
    }
    // One concrete optimal assignment (earliest-feasible backtrack from f).
    let mut assign = vec![0; m];
    let (mut i, mut j) = (m, n);
    while i > 0 {
        if j > 0 && f[i][j] == f[i][j - 1] && j > i {
            j -= 1;
        } else {
            assign[i - 1] = j - 1;
            i -= 1;
            j -= 1;
        }
    }
    (assign, possible)
}

struct TrackRead {
    number: u8,
    head: Vec<f32>,
    tail: Vec<f32>,
    frames: usize,
    wav16k: Option<PathBuf>,
}

/// 44.1 kHz stereo PCM → 16 kHz stereo WAV for the lyrics helper: 5-tap moving average
/// (first null ≈ 8.8 kHz, i.e. at the new Nyquist) then linear interpolation.
fn write_16k(path: &Path, pcm: &[u8]) -> Result<()> {
    let frames = pcm.len() / 4;
    let get = |f: usize, c: usize| i16::from_le_bytes([pcm[f * 4 + c * 2], pcm[f * 4 + c * 2 + 1]]) as f32;
    let smooth = |f: isize, c: usize| {
        let mut s = 0.0;
        for k in -2..=2isize {
            let idx = (f + k).clamp(0, frames as isize - 1) as usize;
            s += get(idx, c);
        }
        s / 5.0
    };
    let out_frames = (frames as u64 * 16000 / 44100) as usize;
    let mut data = Vec::with_capacity(out_frames * 4);
    for k in 0..out_frames {
        let t = k as f64 * 44100.0 / 16000.0;
        let i0 = t.floor() as isize;
        let fr = (t - i0 as f64) as f32;
        for c in 0..2 {
            let v = smooth(i0, c) * (1.0 - fr) + smooth(i0 + 1, c) * fr;
            data.extend_from_slice(&(v.round().clamp(-32768.0, 32767.0) as i16).to_le_bytes());
        }
    }
    let mut f = Vec::with_capacity(44 + data.len());
    f.extend_from_slice(b"RIFF");
    f.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    f.extend_from_slice(b"WAVEfmt ");
    f.extend_from_slice(&16u32.to_le_bytes());
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&2u16.to_le_bytes());
    f.extend_from_slice(&16000u32.to_le_bytes());
    f.extend_from_slice(&(16000u32 * 4).to_le_bytes());
    f.extend_from_slice(&4u16.to_le_bytes());
    f.extend_from_slice(&16u16.to_le_bytes());
    f.extend_from_slice(b"data");
    f.extend_from_slice(&(data.len() as u32).to_le_bytes());
    f.extend_from_slice(&data);
    std::fs::write(path, f)?;
    Ok(())
}

pub struct SongsArgs {
    pub titles: Vec<String>,
    pub lyrics: bool,
    pub whisper_model: String,
    pub offset: i32,
}

pub struct SongsResult {
    pub groups: Vec<Group>,
    pub vocal_channel: Option<String>,
    pub notes: Vec<String>,
}

const HELPER: &str = include_str!("../tools/lyrics_helper.py");

fn run_helper(job: &serde_json::Value, workdir: &Path) -> Result<serde_json::Value> {
    let helper = crate::offsets::data_dir().join("lyrics_helper.py");
    std::fs::write(&helper, HELPER)?;
    let job_path = workdir.join("job.json");
    std::fs::write(&job_path, serde_json::to_string(job)?)?;
    let out = std::process::Command::new("python")
        .arg(&helper)
        .arg(&job_path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .context("running the lyrics helper (needs `python` with faster-whisper on PATH)")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or("");
    let v: serde_json::Value = serde_json::from_str(line)
        .with_context(|| format!("lyrics helper gave no result (exit {:?})", out.status.code()))?;
    if let Some(e) = v["error"].as_str() {
        bail!("{e}");
    }
    Ok(v)
}

#[allow(clippy::too_many_arguments)]
pub fn analyze(
    drive: &Drive,
    toc: &Toc,
    args: &SongsArgs,
    status: &dyn Fn(String),
    flush_sectors: i64,
    health: &mut crate::health::Health,
) -> Result<SongsResult> {
    let audio: Vec<&Track> = toc.audio_tracks();
    let n_audio = audio.len();
    let opts = crate::ripper::RipOptions {
        offset: args.offset,
        paranoid: false,
        burst: true,
        max_retries: 0,
        min_agree: 2,
        flush_sectors,
    };
    let work = crate::offsets::data_dir().join(format!("songs-{:08x}", toc.cddb_id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    let mut reads = vec![];
    let mut noop = |_: &str, _: i64, _: i64| {};
    for (i, t) in audio.iter().enumerate() {
        status(format!("reading track {:02}/{n_audio:02} ({})", t.number, t.length_str()));
        let ta = crate::ripper::rip_track(drive, toc, t, i, n_audio, &[], &opts, health, &mut noop)?;
        reads.push(track_read(t.number, &ta.pcm, args.lyrics, &work)?);
    }
    process(reads, args, status, &work)
}

/// Same analysis over already-ripped WAVs named "NN - *.wav" (e.g. a cdrip album folder):
/// no disc needed. Tracks must be consecutive and complete for break detection to be valid.
pub fn analyze_dir(dir: &Path, args: &SongsArgs, status: &dyn Fn(String)) -> Result<SongsResult> {
    let mut files: Vec<(u8, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let num: u8 = name.get(0..2)?.parse().ok()?;
            (name.get(2..5) == Some(" - ") && name.to_lowercase().ends_with(".wav")).then_some((num, e.path()))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        bail!("no \"NN - *.wav\" files in {}", dir.display());
    }
    for w in files.windows(2) {
        if w[1].0 != w[0].0 + 1 {
            bail!("tracks {} and {} are not consecutive — break detection needs every track", w[0].0, w[1].0);
        }
    }
    let work = crate::offsets::data_dir().join("songs-dir");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    let mut reads = vec![];
    for (n, p) in &files {
        status(format!("loading {}", p.file_name().unwrap().to_string_lossy()));
        let pcm = read_wav_pcm(p)?;
        reads.push(track_read(*n, &pcm, args.lyrics, &work)?);
    }
    process(reads, args, status, &work)
}

/// 16-bit stereo 44.1 kHz PCM from a RIFF/WAVE file's "data" chunk.
pub fn read_wav_pcm(p: &Path) -> Result<Vec<u8>> {
    let b = std::fs::read(p)?;
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        bail!("{} is not a WAV file", p.display());
    }
    let mut i = 12;
    let mut fmt_ok = false;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let len = u32::from_le_bytes(b[i + 4..i + 8].try_into().unwrap()) as usize;
        let body = &b[i + 8..(i + 8 + len).min(b.len())];
        if id == b"fmt " && body.len() >= 16 {
            let ch = u16::from_le_bytes([body[2], body[3]]);
            let rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            let bits = u16::from_le_bytes([body[14], body[15]]);
            fmt_ok = ch == 2 && rate == 44100 && bits == 16;
        }
        if id == b"data" {
            if !fmt_ok {
                bail!("{}: need 44.1 kHz 16-bit stereo PCM", p.display());
            }
            return Ok(body.to_vec());
        }
        i += 8 + len + (len & 1);
    }
    bail!("{}: no data chunk", p.display())
}

fn track_read(number: u8, pcm: &[u8], lyrics: bool, work: &Path) -> Result<TrackRead> {
    let w = window_db(pcm);
    let head = w[..w.len().min(EDGE_WINDOWS)].to_vec();
    let tail = w[w.len().saturating_sub(EDGE_WINDOWS)..].to_vec();
    let wav16k = if lyrics {
        let p = work.join(format!("{number:02}.wav"));
        write_16k(&p, pcm)?;
        Some(p)
    } else {
        None
    };
    Ok(TrackRead { number, head, tail, frames: pcm.len() / 4, wav16k })
}

fn process(reads: Vec<TrackRead>, args: &SongsArgs, status: &dyn Fn(String), work: &Path) -> Result<SongsResult> {
    // ---- group by breaks
    let mut groups: Vec<(usize, usize, Option<f64>)> = vec![]; // (first idx, last idx, silence before)
    let mut start = 0;
    let mut before: Option<f64> = None;
    for i in 1..reads.len() {
        let s = boundary_silence(&reads[i - 1].tail, &reads[i].head);
        if s >= MIN_BREAK_SECS {
            groups.push((start, i - 1, before));
            start = i;
            before = Some(s);
        }
    }
    groups.push((start, reads.len() - 1, before));
    status(format!("{} tracks form {} groups (song breaks = ≥{MIN_BREAK_SECS:.0} s of silence)", reads.len(), groups.len()));

    // ---- lyrics
    let mut notes = vec![];
    let mut texts: Vec<Option<String>> = vec![None; groups.len()];
    let mut vocal_channel = None;
    if args.lyrics {
        status(format!("transcribing guide vocals with faster-whisper '{}' (CPU; ~1 min per 3 min of audio)...", args.whisper_model));
        let job = serde_json::json!({
            "model": args.whisper_model,
            "groups": groups.iter().enumerate().map(|(g, &(a, b, _))| serde_json::json!({
                "id": g,
                "files": (a..=b).map(|i| reads[i].wav16k.as_ref().unwrap().to_string_lossy().to_string()).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        });
        let v = run_helper(&job, work)?;
        vocal_channel = v["channel"].as_str().map(String::from);
        status(format!("vocals found on channel {}", vocal_channel.clone().unwrap_or_default()));
        for g in v["groups"].as_array().into_iter().flatten() {
            if let Some(id) = g["id"].as_u64() {
                let t = g["text"].as_str().unwrap_or("").trim().to_string();
                let t = t.replace("Thank you.", "").trim().to_string();
                texts[id as usize] = Some(t);
            }
        }
    }
    let _ = std::fs::remove_dir_all(work);

    // ---- align titles
    let m = args.titles.len();
    let n = groups.len();
    let mut assigned: Vec<Option<(usize, bool, Vec<usize>, f64)>> = vec![None; n]; // (title idx, uncertain, alts, score)
    if m > 0 {
        if m > n {
            notes.push(format!(
                "{m} titles but only {n} groups: some songs run into each other with no break. \
                 Titles could not be placed reliably."
            ));
        } else if !args.lyrics && m != n {
            notes.push(format!(
                "{m} titles for {n} groups and no lyrics to tell them apart: placement is ambiguous \
                 (unlisted interludes/play-offs shift everything). Re-run with --lyrics."
            ));
        } else {
            let scores: Vec<Vec<f64>> = args
                .titles
                .iter()
                .map(|t| {
                    (0..n)
                        .map(|g| {
                            let text = texts[g].as_deref().unwrap_or("");
                            // tiny preference for groups that have any vocals at all over
                            // instrumental ones, to break ties toward real songs
                            title_score(t, text) + if text.split_whitespace().count() >= 8 { 0.01 } else { 0.0 }
                        })
                        .collect()
                })
                .collect();
            let (assign, possible) = align(&scores);
            for (ti, &g) in assign.iter().enumerate() {
                let alts: Vec<usize> = possible[ti].iter().copied().filter(|&x| x != g).collect();
                assigned[g] = Some((ti, !alts.is_empty(), alts, scores[ti][g]));
            }
        }
    }

    let out: Vec<Group> = groups
        .iter()
        .enumerate()
        .map(|(g, &(a, b, before))| {
            let frames: usize = (a..=b).map(|i| reads[i].frames).sum();
            let secs = frames as f64 / 44100.0;
            let text = texts[g].clone();
            let lyrics_best_title = text.as_deref().and_then(|tx| {
                args.titles
                    .iter()
                    .map(|t| (title_score(t, tx), t))
                    .filter(|(s, _)| *s >= 1.0)
                    .max_by(|x, y| x.0.partial_cmp(&y.0).unwrap())
                    .map(|(_, t)| t.clone())
            });
            let (title, uncertain, alternatives, score) = match &assigned[g] {
                Some((ti, u, alts, s)) => (Some(args.titles[*ti].clone()), *u, alts.iter().map(|x| x + 1).collect(), *s),
                None => (None, false, vec![], 0.0),
            };
            Group {
                group: g + 1,
                first_track: reads[a].number,
                last_track: reads[b].number,
                length: format!("{}:{:02}", secs as u64 / 60, secs as u64 % 60),
                break_silence_secs: before,
                title,
                match_score: (score * 100.0).round() / 100.0,
                uncertain,
                alternatives,
                lyrics_excerpt: text.map(|t| t.chars().take(160).collect()),
                lyrics_best_title,
            }
        })
        .collect();
    Ok(SongsResult { groups: out, vocal_channel, notes })
}

/// Track titles for `rip --meta`: "(pt. N)" for multi-track songs. Unassigned groups with no
/// vocals are named by position — before the first titled song "Prelude", after the last
/// "Play-off", otherwise "Interlude" (all "(instrumental)"); unassigned vocal groups become
/// "Unlisted N".
pub fn track_titles(groups: &[Group]) -> Vec<String> {
    let mut out = vec![];
    let mut unlisted = 0;
    let first_titled = groups.iter().position(|g| g.title.is_some());
    let last_titled = groups.iter().rposition(|g| g.title.is_some());
    for (gi, g) in groups.iter().enumerate() {
        let base = match &g.title {
            Some(t) => t.clone(),
            None => {
                let vocal = g.lyrics_excerpt.as_deref().map(|t| t.split_whitespace().count() >= 8).unwrap_or(true);
                if vocal {
                    unlisted += 1;
                    format!("Unlisted {unlisted}")
                } else if first_titled.is_some_and(|f| gi < f) {
                    "Prelude (instrumental)".to_string()
                } else if last_titled.is_some_and(|l| gi > l) {
                    "Play-off (instrumental)".to_string()
                } else {
                    "Interlude (instrumental)".to_string()
                }
            }
        };
        let count = (g.last_track - g.first_track + 1) as usize;
        for p in 1..=count {
            out.push(if count == 1 { base.clone() } else { format!("{base} (pt. {p})") });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_in_before_index_is_a_break() {
        // Measured on a real rehearsal-point disc: 2 s of −72 dB at the end of 10, then a fade-in from −61 dB that
        // starts before the index. Seam-only checks call this continuous.
        let tail = [-72.0, -72.0, -72.0, -72.0, -72.0, -72.0, -72.0, -72.0, -61.0, -65.0, -62.0, -60.0];
        let head = [-59.0, -58.0, -55.0, -52.0, -50.0, -47.0, -45.0, -44.0, -42.0, -41.0, -41.0, -40.0];
        assert!(boundary_silence(&tail, &head) >= MIN_BREAK_SECS);
    }

    #[test]
    fn breath_inside_a_song_is_not_a_break() {
        // Measured on the same disc: loud music with a half-second dip.
        let tail = [-18.0, -20.0, -20.0, -21.0, -21.0, -16.0, -17.0, -17.0, -19.0, -31.0, -49.0, -26.0];
        let head = [-26.0, -25.0, -26.0, -28.0, -19.0, -20.0, -18.0, -22.0, -22.0, -25.0, -23.0, -24.0];
        assert!(boundary_silence(&tail, &head) < MIN_BREAK_SECS);
    }

    #[test]
    fn title_scoring() {
        assert!(title_score("Morning Train", "morning train, the morning train is pulling out") >= 1.0);
        assert!(title_score("“I” Spy (Reprise)", "we play eye spy, I spy all day") >= 1.0);
        assert_eq!(title_score("Morning Train", "snow is falling on the town"), 0.0);
        assert!(title_score("If It Were Up To Me", "if it were up to me, we'd stay out late") >= 1.0);
    }

    #[test]
    fn alignment_skips_unlisted_interlude() {
        // The real case in miniature: titles A B C, groups A, (instrumental), B, C.
        // The interlude must be skipped, not given title B.
        let scores = vec![
            vec![1.2, 0.0, 0.0, 0.0], // A
            vec![0.0, 0.0, 1.3, 0.0], // B
            vec![0.0, 0.0, 0.0, 1.1], // C
        ];
        let (assign, possible) = align(&scores);
        assert_eq!(assign, vec![0, 2, 3]);
        assert!(possible.iter().all(|p| p.len() == 1));
    }

    #[test]
    fn alignment_flags_ambiguity_without_evidence() {
        // Title B has no lyric evidence and two empty groups between anchors: ambiguous.
        let scores = vec![
            vec![1.2, 0.0, 0.0, 0.0], // A
            vec![0.0, 0.0, 0.0, 0.0], // B (no evidence)
            vec![0.0, 0.0, 0.0, 1.1], // C
        ];
        let (_, possible) = align(&scores);
        assert_eq!(possible[1], vec![1, 2]);
    }

    #[test]
    fn meta_titles() {
        let g = |t: Option<&str>, a: u8, b: u8, lyr: Option<&str>| Group {
            group: 0,
            first_track: a,
            last_track: b,
            length: String::new(),
            break_silence_secs: None,
            title: t.map(String::from),
            match_score: 0.0,
            uncertain: false,
            alternatives: vec![],
            lyrics_excerpt: lyr.map(String::from),
            lyrics_best_title: None,
        };
        let titles = track_titles(&[
            g(None, 1, 1, Some("")),
            g(Some("Song"), 2, 3, None),
            g(None, 4, 4, Some("")),
            g(Some("Other"), 5, 5, None),
            g(None, 6, 6, Some("")),
        ]);
        assert_eq!(
            titles,
            vec![
                "Prelude (instrumental)",
                "Song (pt. 1)",
                "Song (pt. 2)",
                "Interlude (instrumental)",
                "Other",
                "Play-off (instrumental)"
            ]
        );
    }
}
