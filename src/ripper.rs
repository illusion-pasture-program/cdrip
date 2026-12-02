//! Secure extraction engine.
//!
//! Per track:
//!  1. Pass 1: sequential READ CD of the track's sectors (offset-corrected, plus a
//!     ±2940-sample margin used for AccurateRip pressing-offset search), with C2 error
//!     pointers when the drive supports them.
//!  2. If AccurateRip confirms the track (v1 or v2 crc match) we stop: an independent
//!     population of rips produced the same bits. (`--paranoid` continues anyway.)
//!  3. Otherwise pass 2: cache flushed, every sector re-read; sectors that differ between
//!     passes, carried C2 flags, or failed to read become *suspects*.
//!  4. Suspects are re-read in rounds (cache flushed before each) and voted on: a sector
//!     is settled when one exact 2352-byte version has been seen `min_agree` times in
//!     clean reads (no C2 flag, no read error). Unsettled sectors after `max_retries`
//!     rounds take their most frequent version and are reported by LBA.
//!
//! Cache defeat: the drive's read-ahead cache would otherwise hand back the same (possibly
//! wrong) bytes on a re-read. Before every re-read we read a block of sectors far away
//! that is ≥1.5× the drive's reported buffer size, evicting the target from cache.

use crate::accuraterip::{self, ArResponse, Checksums, TrackVerdict};
use crate::health::{self, Decision, Health, Kind, Policy, Trip, Trouble};
use crate::scsi::{C2_BYTES, CmdError, Drive, SECTOR_AUDIO};
use crate::toc::{SAMPLES_PER_FRAME, Toc, Track};
use anyhow::{Result, bail};
use serde::Serialize;
use std::collections::HashMap;

pub const MARGIN_SAMPLES: i64 = 2940;

#[derive(Debug, Clone)]
pub struct RipOptions {
    pub offset: i32,
    pub paranoid: bool,
    pub burst: bool,
    pub max_retries: u32,
    pub min_agree: u32,
    pub flush_sectors: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackStats {
    pub number: u8,
    pub method: String,
    pub sectors: i64,
    pub pass1_c2_sectors: usize,
    pub pass1_read_errors: usize,
    pub pass2_mismatch_sectors: usize,
    pub suspect_sectors: usize,
    pub retry_rounds: u32,
    pub unresolved_lbas: Vec<i64>,
    /// Samples zero-filled because the corrected range reaches before LBA 0 or past the
    /// end of the audio session (drive cannot overread). Normal for offset correction.
    pub zero_filled_samples: i64,
    /// CRC32 of the final track audio (EAC "Copy CRC" equivalent).
    pub copy_crc: String,
    /// CRC32 of the pass-2 read of the track, if a second pass ran ("Test CRC").
    pub test_crc: Option<String>,
    pub accuraterip: Option<TrackVerdict>,
    pub secure: bool,
}

pub struct TrackAudio {
    /// Final, offset-corrected 16-bit stereo PCM for the track (little endian).
    pub pcm: Vec<u8>,
    pub stats: TrackStats,
}

struct Read {
    data: Vec<u8>,
    c2: Vec<u16>, // number of C2-flagged bytes per sector
    err: Vec<bool>,
    /// The per-chunk callback asked to stop (health monitor tripped).
    aborted: bool,
}

/// Per-chunk callback: (sectors done so far, C2 flag per sector of this chunk,
/// error flag per sector of this chunk, seconds the chunk took) → keep going?
type OnChunk<'a> = &'a mut dyn FnMut(i64, &[bool], &[bool], f64) -> bool;

fn no_watch(_: i64, _: &[bool], _: &[bool], _: f64) -> bool {
    true
}

fn chunk_sectors(drive: &Drive, c2: bool) -> u32 {
    let per = SECTOR_AUDIO + if c2 { C2_BYTES } else { 0 };
    ((drive.max_transfer / per) as u32).clamp(1, 26)
}

/// Read [lba, lba+n) as robustly as possible: whole chunks, falling back to single
/// sectors when a chunk errors so one bad sector doesn't poison its neighbours.
fn read_range(drive: &Drive, lba: i64, n: i64, c2: bool, on_chunk: OnChunk) -> Result<Read> {
    let mut r = Read {
        data: vec![0; n as usize * SECTOR_AUDIO],
        c2: vec![0; n as usize],
        err: vec![false; n as usize],
        aborted: false,
    };
    let chunk = chunk_sectors(drive, c2) as i64;
    let per = SECTOR_AUDIO + if c2 { C2_BYTES } else { 0 };
    let mut i = 0;
    while i < n {
        let cnt = chunk.min(n - i);
        let t0 = std::time::Instant::now();
        match read_retry(drive, lba + i, cnt as u32, c2) {
            Ok(buf) => {
                for s in 0..cnt as usize {
                    let src = &buf[s * per..s * per + per];
                    let dst = (i as usize + s) * SECTOR_AUDIO;
                    r.data[dst..dst + SECTOR_AUDIO].copy_from_slice(&src[..SECTOR_AUDIO]);
                    if c2 {
                        r.c2[i as usize + s] = src[SECTOR_AUDIO..].iter().map(|b| b.count_ones() as u16).sum();
                    }
                }
            }
            Err(CmdError::Os(e)) => bail!("drive I/O failed (Win32 error {e}) — disc ejected or drive disconnected?"),
            Err(_) if cnt > 1 => {
                for s in 0..cnt {
                    let idx = (i + s) as usize;
                    match read_retry(drive, lba + i + s, 1, c2) {
                        Ok(buf) => {
                            r.data[idx * SECTOR_AUDIO..(idx + 1) * SECTOR_AUDIO].copy_from_slice(&buf[..SECTOR_AUDIO]);
                            if c2 {
                                r.c2[idx] = buf[SECTOR_AUDIO..].iter().map(|b| b.count_ones() as u16).sum();
                            }
                        }
                        Err(CmdError::Os(e)) => bail!("drive I/O failed (Win32 error {e})"),
                        Err(_) => r.err[idx] = true,
                    }
                }
            }
            Err(_) => r.err[i as usize] = true,
        }
        let range = i as usize..(i + cnt) as usize;
        let c2f: Vec<bool> = r.c2[range.clone()].iter().map(|&c| c > 0).collect();
        let keep_going = on_chunk(i + cnt, &c2f, &r.err[range], t0.elapsed().as_secs_f64());
        i += cnt;
        if !keep_going {
            r.aborted = true;
            break;
        }
    }
    Ok(r)
}

/// One retry on UNIT ATTENTION / NOT READY (spin-down, power management).
fn read_retry(drive: &Drive, lba: i64, n: u32, c2: bool) -> std::result::Result<Vec<u8>, CmdError> {
    match drive.read_cd(lba as i32, n, c2) {
        Err(CmdError::Check(s)) if s.key == 0x06 || s.key == 0x02 => {
            std::thread::sleep(std::time::Duration::from_millis(500));
            drive.read_cd(lba as i32, n, c2)
        }
        r => r,
    }
}

/// Probe whether READ CD with C2 pointers works on this drive/disc.
pub fn probe_c2(drive: &Drive, lba: i64) -> bool {
    drive.read_cd(lba as i32, 1, true).is_ok()
}

/// End (exclusive LBA) of the readable audio area of the session containing `t`.
fn session_end(toc: &Toc, t: &Track) -> i64 {
    toc.tracks.iter().filter(|x| x.audio && x.session == t.session).map(|x| x.end).max().unwrap_or(t.end)
}

fn flush_cache(drive: &Drive, toc: &Toc, near: i64, sectors: i64) {
    let audio_end = toc.audio_tracks().iter().map(|t| t.end).max().unwrap_or(0);
    let audio_start = toc.audio_tracks().first().map(|t| t.start).unwrap_or(0);
    let sectors = sectors.min((audio_end - audio_start) / 3).max(1);
    let start = if near - audio_start < (audio_end - audio_start) / 2 { audio_end - sectors } else { audio_start };
    let _ = read_range(drive, start, sectors, false, &mut no_watch);
}

fn crc32(b: &[u8]) -> String {
    format!("{:08X}", crc32fast::hash(b))
}

fn floor_div(a: i64, b: i64) -> i64 {
    a.div_euclid(b)
}

enum Next {
    Proceed,
    Restart,
}

/// Apply the health policy's decision for a trip.
fn act(drive: &Drive, health: &mut Health, track: u8, trip: Trip) -> Result<Next> {
    match health.decide(track, &trip) {
        Decision::Proceed => Ok(Next::Proceed),
        Decision::RestartWithoutC2 => Ok(Next::Restart),
        Decision::SlowDown => {
            // 4x = 4 × 176.4 KB/s
            let _ = drive.set_speed(706);
            Ok(Next::Restart)
        }
        Decision::Stop => {
            let suggestions = health::suggestions(trip.kind, health.c2_enabled);
            Err(Trouble { track, trip, suggestions }.into())
        }
    }
}

/// Rip one track, restarting it when the health policy changes strategy mid-track
/// (C2 off / slower drive). Each adaptation is one-shot, so this terminates.
#[allow(clippy::too_many_arguments)]
pub fn rip_track(
    drive: &Drive,
    toc: &Toc,
    track: &Track,
    audio_idx: usize,
    n_audio: usize,
    db: &[ArResponse],
    opts: &RipOptions,
    health: &mut Health,
    progress: &mut dyn FnMut(&str, i64, i64),
) -> Result<TrackAudio> {
    for _ in 0..4 {
        if let Some(t) = rip_track_once(drive, toc, track, audio_idx, n_audio, db, opts, health, progress)? {
            return Ok(t);
        }
        progress("restarting track with the new strategy", 0, 1);
    }
    bail!("track {} restarted too many times", track.number)
}

/// Run a monitored sequential pass. Returns the read, or None when the policy says restart.
#[allow(clippy::too_many_arguments)]
fn monitored_pass(
    drive: &Drive,
    lba: i64,
    n: i64,
    c2: bool,
    label: &str,
    track_no: u8,
    health: &mut Health,
    progress: &mut dyn FnMut(&str, i64, i64),
) -> Result<Option<Read>> {
    health.reset_window();
    let mut trip: Option<Trip> = None;
    let r = {
        let mut cb = |d: i64, c2f: &[bool], ef: &[bool], secs: f64| -> bool {
            progress(label, d, n);
            health.observe(c2f, ef, secs);
            match health.check() {
                Some(t) if health.policy == Policy::Continue => {
                    health.decide(track_no, &t);
                    true
                }
                Some(t) => {
                    trip = Some(t);
                    false
                }
                None => true,
            }
        };
        read_range(drive, lba, n, c2, &mut cb)?
    };
    if let Some(t) = trip {
        return match act(drive, health, track_no, t)? {
            Next::Restart => Ok(None),
            Next::Proceed => Ok(Some(r)), // not reached: Proceed only under Continue, handled above
        };
    }
    Ok(Some(r))
}

#[allow(clippy::too_many_arguments)]
fn rip_track_once(
    drive: &Drive,
    toc: &Toc,
    track: &Track,
    audio_idx: usize,
    n_audio: usize,
    db: &[ArResponse],
    opts: &RipOptions,
    health: &mut Health,
    progress: &mut dyn FnMut(&str, i64, i64),
) -> Result<Option<TrackAudio>> {
    let c2 = health.c2_enabled;
    let spf = SAMPLES_PER_FRAME;
    let s0 = track.start * spf; // corrected sample range [s0, s1)
    let s1 = track.end * spf;
    let n_words = (s1 - s0) as usize;
    let m = MARGIN_SAMPLES;
    // Corrected sample k comes from raw drive sample k + offset.
    let raw_lo = s0 + opts.offset as i64 - m;
    let raw_hi = s1 + opts.offset as i64 + m;
    let sec_lo = floor_div(raw_lo, spf);
    let sec_hi = floor_div(raw_hi + spf - 1, spf);
    let readable_lo = 0i64;
    let readable_hi = session_end(toc, track);
    let rd_lo = sec_lo.max(readable_lo);
    let rd_hi = sec_hi.min(readable_hi);
    let n_read = rd_hi - rd_lo;
    let total_secs = sec_hi - sec_lo;

    // Zero-filled samples inside the track proper (not the search margin).
    let core_lo = s0 + opts.offset as i64;
    let core_hi = s1 + opts.offset as i64;
    let zero_filled = (readable_lo * spf - core_lo).max(0) + (core_hi - readable_hi * spf).max(0);

    let first = audio_idx == 0;
    let last = audio_idx + 1 == n_audio;

    // Assemble [sec_lo, sec_hi) from a read of [rd_lo, rd_hi), zero elsewhere.
    let assemble = |data: &[u8]| -> Vec<u8> {
        let mut full = vec![0u8; total_secs as usize * SECTOR_AUDIO];
        let off = (rd_lo - sec_lo) as usize * SECTOR_AUDIO;
        full[off..off + data.len()].copy_from_slice(data);
        full
    };
    // Extract offset-corrected words (with margin) from an assembled buffer.
    let extract = |full: &[u8]| -> Vec<u32> {
        let start = (raw_lo - sec_lo * spf) as usize * 4;
        accuraterip::bytes_to_words(&full[start..start + (n_words + 2 * m as usize) * 4])
    };
    let ar_eval = |ext: &[u32]| -> (Checksums, Option<TrackVerdict>) {
        let core = &ext[m as usize..m as usize + n_words];
        let sums = accuraterip::checksums(core, first, last);
        if db.is_empty() {
            return (sums, None);
        }
        let mut v = accuraterip::verdict(db, audio_idx, sums);
        if !v.accurate() {
            v.offset_matches = accuraterip::search_offsets(ext, m as usize, n_words, first, last, db, audio_idx);
        }
        (sums, Some(v))
    };

    // ---- Pass 1
    let Some(p1) = monitored_pass(drive, rd_lo, n_read, c2, "read", track.number, health, progress)? else {
        return Ok(None);
    };
    let p1_c2 = p1.c2.iter().filter(|&&c| c > 0).count();
    let p1_err = p1.err.iter().filter(|&&e| e).count();
    let full1 = assemble(&p1.data);
    let ext1 = extract(&full1);
    let (_, v1) = ar_eval(&ext1);

    let mut stats = TrackStats {
        number: track.number,
        method: String::new(),
        sectors: track.sectors(),
        pass1_c2_sectors: p1_c2,
        pass1_read_errors: p1_err,
        pass2_mismatch_sectors: 0,
        suspect_sectors: 0,
        retry_rounds: 0,
        unresolved_lbas: vec![],
        zero_filled_samples: zero_filled,
        copy_crc: String::new(),
        test_crc: None,
        accuraterip: None,
        secure: false,
    };

    // A match at a pressing offset proves the bits as strongly as a direct match: the same
    // audio, positioned differently on this pressing.
    let ar_ok = v1.as_ref().map(|v| v.accurate() || !v.offset_matches.is_empty()).unwrap_or(false);
    let finish = |full: &[u8], mut stats: TrackStats, verdict: Option<TrackVerdict>| -> TrackAudio {
        let ext = extract(full);
        let pcm: Vec<u8> = ext[m as usize..m as usize + n_words].iter().flat_map(|w| w.to_le_bytes()).collect();
        stats.copy_crc = crc32(&pcm);
        stats.accuraterip = verdict;
        TrackAudio { pcm, stats }
    };

    progress(
        &format!(
            "pass 1 done: {p1_c2} C2-flagged, {p1_err} unreadable sectors; AccurateRip {}",
            match &v1 {
                Some(v) if v.accurate() => format!("match (confidence {})", v.confidence().unwrap()),
                Some(v) if !v.offset_matches.is_empty() => format!(
                    "match at pressing offset {:+} (confidence {})",
                    v.offset_matches[0].0, v.offset_matches[0].1
                ),
                Some(_) => "no match".into(),
                None => "n/a".into(),
            }
        ),
        1,
        1,
    );
    if (ar_ok && !opts.paranoid && p1_err == 0) || opts.burst {
        stats.method = if ar_ok { "pass1+accuraterip".into() } else { "burst".into() };
        stats.secure = ar_ok;
        return Ok(Some(finish(&full1, stats, v1)));
    }

    // ---- Pass 2 (cache flushed first)
    progress("flush", 0, 1);
    flush_cache(drive, toc, rd_lo, opts.flush_sectors);
    let Some(p2) = monitored_pass(drive, rd_lo, n_read, c2, "verify", track.number, health, progress)? else {
        return Ok(None);
    };
    let full2 = assemble(&p2.data);
    let ext2 = extract(&full2);
    stats.test_crc = Some(crc32(
        &ext2[m as usize..m as usize + n_words].iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>(),
    ));

    // Versions per suspect sector: (data, clean reads, total reads)
    struct Version {
        data: Vec<u8>,
        clean: u32,
        total: u32,
    }
    let mut votes: HashMap<usize, Vec<Version>> = HashMap::new();
    let add = |votes: &mut HashMap<usize, Vec<Version>>, idx: usize, data: &[u8], clean: bool| {
        let v = votes.entry(idx).or_default();
        if let Some(x) = v.iter_mut().find(|x| x.data == data) {
            x.total += 1;
            x.clean += clean as u32;
        } else {
            v.push(Version { data: data.to_vec(), clean: clean as u32, total: 1 });
        }
    };
    fn sec(r: &Read, i: usize) -> &[u8] {
        &r.data[i * SECTOR_AUDIO..(i + 1) * SECTOR_AUDIO]
    }
    for i in 0..n_read as usize {
        let same = sec(&p1, i) == sec(&p2, i);
        let clean1 = p1.c2[i] == 0 && !p1.err[i];
        let clean2 = p2.c2[i] == 0 && !p2.err[i];
        if !same {
            stats.pass2_mismatch_sectors += 1;
        }
        if !(same && clean1 && clean2) {
            add(&mut votes, i, sec(&p1, i), clean1);
            add(&mut votes, i, sec(&p2, i), clean2);
        }
    }
    stats.suspect_sectors = votes.len();
    if let Some(t) = health.check_suspects(votes.len(), n_read as usize) {
        if let Next::Restart = act(drive, health, track.number, t)? {
            return Ok(None);
        }
    }

    let settled = |v: &Vec<Version>| v.iter().any(|x| x.clean >= opts.min_agree);
    let mut round = 0;
    let mut last_pending = usize::MAX;
    let mut stalled = 0;
    loop {
        let mut pending: Vec<usize> = votes.iter().filter(|(_, v)| !settled(v)).map(|(&i, _)| i).collect();
        if pending.is_empty() || round >= opts.max_retries {
            break;
        }
        // No-progress cut-off: re-reading that settles nothing for several rounds in a row
        // will not start working on round 16.
        stalled = if pending.len() >= last_pending { stalled + 1 } else { 0 };
        last_pending = pending.len();
        if stalled >= health::NO_PROGRESS_ROUNDS {
            let t = Trip {
                kind: Kind::RetriesStalled,
                sectors_observed: pending.len(),
                c2_sectors: 0,
                error_sectors: pending.len(),
                speed_x: 0.0,
                message: format!(
                    "{} sectors are still unsettled after {round} re-read rounds, with no progress in the last {} — \
                     more re-reading won't fix them",
                    pending.len(),
                    health::NO_PROGRESS_ROUNDS
                ),
            };
            match act(drive, health, track.number, t)? {
                Next::Restart => return Ok(None),
                Next::Proceed => break,
            }
        }
        round += 1;
        pending.sort_unstable();
        progress(&format!("retry {round}/{} ({} sectors)", opts.max_retries, pending.len()), 0, 1);
        flush_cache(drive, toc, rd_lo + pending[0] as i64, opts.flush_sectors);
        // contiguous runs
        let mut j = 0;
        while j < pending.len() {
            let mut k = j;
            while k + 1 < pending.len() && pending[k + 1] == pending[k] + 1 && k - j < 25 {
                k += 1;
            }
            let start = pending[j];
            let cnt = (pending[k] - start + 1) as i64;
            let r = read_range(drive, rd_lo + start as i64, cnt, c2, &mut no_watch)?;
            for s in 0..cnt as usize {
                let clean = r.c2[s] == 0 && !r.err[s];
                add(&mut votes, start + s, sec(&r, s), clean);
            }
            j = k + 1;
        }
    }
    stats.retry_rounds = round;

    // Build final: pass-1 data, with each suspect replaced by its winning version.
    let mut data = p1.data.clone();
    let mut unresolved = vec![];
    for (&i, v) in votes.iter() {
        let best = v.iter().max_by_key(|x| (x.clean, x.total)).unwrap();
        data[i * SECTOR_AUDIO..(i + 1) * SECTOR_AUDIO].copy_from_slice(&best.data);
        if best.clean < opts.min_agree {
            unresolved.push(rd_lo + i as i64);
        }
    }
    unresolved.sort_unstable();
    let full = assemble(&data);
    let (_, vfinal) = ar_eval(&extract(&full));
    let ar_final = vfinal.as_ref().map(|v| v.accurate() || !v.offset_matches.is_empty()).unwrap_or(false);
    // Unresolved sectors in the search margin only (outside this track) don't count.
    let core_sec_lo = floor_div(core_lo, spf);
    let core_sec_hi = floor_div(core_hi + spf - 1, spf);
    stats.unresolved_lbas = unresolved.into_iter().filter(|&l| l >= core_sec_lo && l < core_sec_hi).collect();
    stats.secure = ar_final || stats.unresolved_lbas.is_empty();
    stats.method = if ar_final { "secure+accuraterip".into() } else { "secure".into() };
    Ok(Some(finish(&full, stats, vfinal)))
}
