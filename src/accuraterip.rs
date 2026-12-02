//! AccurateRip: database fetch/parse, v1/v2 track checksums, and pressing-offset search.
//!
//! Checksum: whipper src/accuraterip-checksum.c `compute_checksums` — multiplier MulBy
//! runs 1..N over 32-bit stereo words; first track counts only MulBy >= 2940
//! ((2352*5)/4), last track only MulBy <= N - 2940; v1 = Σ lo32(word*MulBy),
//! v2 = v1 + Σ hi32(word*MulBy), all mod 2^32.
//!
//! Response format: whipper common/accurip.py `_split_responses`/`_AccurateRipResponse`:
//! repeated chunks of [u8 track_count][u32le id1][u32le id2][u32le cddb] then per track
//! [u8 confidence][u32le crc][u32le crc450]. A track matches when its v1 or v2 equals the
//! stored crc; the disc is verified when every track matches (all-v1 or all-v2).

use serde::Serialize;

pub const SKIP: u32 = 2940; // (2352 * 5) / 4

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct Checksums {
    pub v1: u32,
    pub v2: u32,
}

/// `words`: track audio as little-endian 32-bit stereo words (L | R << 16).
pub fn checksums(words: &[u32], first: bool, last: bool) -> Checksums {
    let n = words.len() as u32;
    let from = if first { SKIP } else { 0 };
    let to = if last { n.saturating_sub(SKIP) } else { n };
    let mut lo: u32 = 0;
    let mut hi: u32 = 0;
    for (i, &w) in words.iter().enumerate() {
        let mul = i as u32 + 1;
        if mul >= from && mul <= to {
            let p = w as u64 * mul as u64;
            lo = lo.wrapping_add(p as u32);
            hi = hi.wrapping_add((p >> 32) as u32);
        }
    }
    Checksums { v1: lo, v2: lo.wrapping_add(hi) }
}

pub fn bytes_to_words(b: &[u8]) -> Vec<u32> {
    b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct ArTrackEntry {
    pub confidence: u8,
    pub crc: u32,
    pub crc450: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArResponse {
    pub track_count: u8,
    pub id1: u32,
    pub id2: u32,
    pub cddb: u32,
    pub tracks: Vec<ArTrackEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub enum ArDb {
    /// Disc present: one response per submitted pressing/variant.
    Found(Vec<ArResponse>),
    /// HTTP 404: disc not in the database.
    NotFound,
    /// Network or parse failure.
    Error(String),
}

pub fn parse(mut data: &[u8]) -> Vec<ArResponse> {
    let mut out = vec![];
    while !data.is_empty() {
        let tc = data[0] as usize;
        let nbytes = 1 + 12 + tc * 9;
        if data.len() < nbytes {
            break;
        }
        let u = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
        let mut tracks = vec![];
        for i in 0..tc {
            let p = 13 + i * 9;
            tracks.push(ArTrackEntry { confidence: data[p], crc: u(p + 1), crc450: u(p + 5) });
        }
        out.push(ArResponse { track_count: tc as u8, id1: u(1), id2: u(5), cddb: u(9), tracks });
        data = &data[nbytes..];
    }
    out
}

pub fn fetch(url: &str) -> ArDb {
    let r = crate::offsets::http().get(url).call();
    match r {
        Ok(mut resp) => match resp.body_mut().read_to_vec() {
            Ok(b) => {
                let p = parse(&b);
                if p.is_empty() { ArDb::Error("empty/unparseable response".into()) } else { ArDb::Found(p) }
            }
            Err(e) => ArDb::Error(e.to_string()),
        },
        Err(ureq::Error::StatusCode(404)) => ArDb::NotFound,
        Err(e) => ArDb::Error(e.to_string()),
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct TrackVerdict {
    pub v1: u32,
    pub v2: u32,
    /// Highest confidence among responses whose crc equals our v1 (None = no match).
    pub v1_confidence: Option<u8>,
    pub v2_confidence: Option<u8>,
    /// Highest confidence of any entry for this track (how popular the top pressing is).
    pub db_max_confidence: u8,
    /// Total submissions across all entries for this track.
    pub db_total: u32,
    /// v1 matches found at a non-zero sample shift (different pressing) — (shift, confidence).
    pub offset_matches: Vec<(i32, u8)>,
}

impl TrackVerdict {
    pub fn confidence(&self) -> Option<u8> {
        match (self.v1_confidence, self.v2_confidence) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
    pub fn accurate(&self) -> bool {
        self.confidence().is_some()
    }
}

/// `idx` = 0-based position of this track among the disc's audio tracks.
pub fn verdict(db: &[ArResponse], idx: usize, sums: Checksums) -> TrackVerdict {
    let mut v = TrackVerdict { v1: sums.v1, v2: sums.v2, ..Default::default() };
    for r in db {
        if let Some(e) = r.tracks.get(idx) {
            v.db_max_confidence = v.db_max_confidence.max(e.confidence);
            v.db_total += e.confidence as u32;
            if e.crc == sums.v1 && e.confidence > v.v1_confidence.unwrap_or(0) {
                v.v1_confidence = Some(e.confidence);
            }
            if e.crc == sums.v2 && e.confidence > v.v2_confidence.unwrap_or(0) {
                v.v2_confidence = Some(e.confidence);
            }
        }
    }
    v
}

/// The per-track "frame 450" CRC stored in the database: Σ_{i=1..588} i·w[450·588 + i − 1]
/// (mod 2^32) over the 588 stereo words of the track's 451st sector. Determined
/// empirically against the database: on two discs it matched at exactly the sample shift
/// where the full v2 track checksum also matched, and the lo+hi (v2-style) variant did not.
fn frame450(words: &[u32]) -> u32 {
    let base = 450 * 588;
    let mut c: u32 = 0;
    for i in 0..588 {
        c = c.wrapping_add(words[base + i].wrapping_mul(i as u32 + 1));
    }
    c
}

/// Find pressing offsets: sample shifts d ≠ 0 within ±margin at which this track matches a
/// database entry. Two detectors, results merged:
///  1. frame-450 CRC search (cheap: 588 words per shift), each hit confirmed by the full
///     v1/v2 checksum — catches entries stored as v2, which can't be slid;
///  2. sliding v1 search over the whole track (below).
pub fn search_offsets(ext: &[u32], margin: usize, n: usize, first: bool, last: bool, db: &[ArResponse], idx: usize) -> Vec<(i32, u8)> {
    let entries: Vec<&ArTrackEntry> = db.iter().filter_map(|r| r.tracks.get(idx)).collect();
    if entries.is_empty() || ext.len() < n + 2 * margin {
        return vec![];
    }
    let mut out: Vec<(i32, u8)> = search_offsets_v1(ext, margin, n, first, last, db, idx);
    if n >= 451 * 588 {
        let m = margin as i64;
        for d in -m..=m {
            if d == 0 || out.iter().any(|&(x, _)| x as i64 == d) {
                continue;
            }
            let start = (m + d) as usize;
            let f = frame450(&ext[start..start + n]);
            if !entries.iter().any(|e| e.crc450 == f) {
                continue;
            }
            let sums = checksums(&ext[start..start + n], first, last);
            if let Some(conf) = entries.iter().filter(|e| e.crc == sums.v1 || e.crc == sums.v2).map(|e| e.confidence).max() {
                out.push((d as i32, conf));
            }
        }
    }
    // Most-confident first.
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.abs().cmp(&b.0.abs())));
    out
}

/// Search v1 checksum over sample shifts d ∈ [-margin, margin] in O(N + margin) using the
/// sliding identity for C(d) = Σ_{i=a..b} i·x(d+i):
///   S(d+1) = S(d) − x(d+a) + x(d+b+1)
///   C(d+1) = C(d) − a·x(d+a) + (b+1)·x(d+b+1) − S(d+1)
/// `ext` holds the track's words with `margin` extra words on each side
/// (x(k) = ext[margin + k − 1]). Returns shifts (≠0) whose v1 matches a DB crc.
fn search_offsets_v1(ext: &[u32], margin: usize, n: usize, first: bool, last: bool, db: &[ArResponse], idx: usize) -> Vec<(i32, u8)> {
    let crcs: Vec<(u32, u8)> = db.iter().filter_map(|r| r.tracks.get(idx)).map(|e| (e.crc, e.confidence)).collect();
    if crcs.is_empty() || n < 2 * SKIP as usize + 2 || ext.len() < n + 2 * margin {
        return vec![];
    }
    let m = margin as i64;
    let a = if first { SKIP as i64 } else { 1 };
    let b = if last { n as i64 - SKIP as i64 } else { n as i64 };
    let x = |k: i64| ext[(m + k - 1) as usize];
    let mut d = -m;
    let mut s: u32 = 0;
    let mut c: u32 = 0;
    for i in a..=b {
        let w = x(d + i);
        s = s.wrapping_add(w);
        c = c.wrapping_add(w.wrapping_mul(i as u32));
    }
    let mut out = vec![];
    loop {
        if d != 0 {
            if let Some(best) = crcs.iter().filter(|(crc, _)| *crc == c).map(|(_, conf)| *conf).max() {
                out.push((d as i32, best));
            }
        }
        if d == m {
            break;
        }
        let xa = x(d + a);
        let xb = x(d + b + 1);
        s = s.wrapping_sub(xa).wrapping_add(xb);
        c = c.wrapping_sub(xa.wrapping_mul(a as u32)).wrapping_add(xb.wrapping_mul((b + 1) as u32)).wrapping_sub(s);
        d += 1;
    }
    out
}

pub fn db_summary(db: &ArDb) -> serde_json::Value {
    match db {
        ArDb::Found(r) => serde_json::json!({"status": "found", "entries": r.len()}),
        ArDb::NotFound => serde_json::json!({"status": "not_in_database"}),
        ArDb::Error(e) => serde_json::json!({"status": "error", "error": e}),
    }
}

pub fn responses(db: &ArDb) -> &[ArResponse] {
    match db {
        ArDb::Found(r) => r,
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(n: usize, seed: u32) -> Vec<u32> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                s
            })
            .collect()
    }

    #[test]
    fn sliding_matches_direct() {
        let n = 20_000;
        let margin = 300;
        let ext = lcg(n + 2 * margin, 7);
        for &(first, last) in &[(false, false), (true, false), (false, true), (true, true)] {
            for &d in &[-300i64, -17, 1, 5, 299, 300] {
                let start = (margin as i64 + d) as usize;
                let direct = checksums(&ext[start..start + n], first, last).v1;
                let db = vec![ArResponse {
                    track_count: 1,
                    id1: 0,
                    id2: 0,
                    cddb: 0,
                    tracks: vec![ArTrackEntry { confidence: 9, crc: direct, crc450: 0 }],
                }];
                let found = search_offsets(&ext, margin, n, first, last, &db, 0);
                assert!(found.contains(&(d as i32, 9)), "first={first} last={last} d={d} found={found:?}");
            }
        }
    }

    /// Regression: a database entry stored as a v2 crc at a shifted position (pressing offset)
    /// must be found. v2 isn't slidable, so this exercises the frame-450 detector.
    #[test]
    fn finds_v2_entry_at_pressing_offset() {
        let n = 460 * 588;
        let margin = 2940;
        let ext = lcg(n + 2 * margin, 3);
        for &d in &[66i64, -12, 12, -2940, 2940] {
            let start = (margin as i64 + d) as usize;
            let seg = &ext[start..start + n];
            let s = checksums(seg, false, false);
            assert_ne!(s.v1, s.v2);
            let db = vec![ArResponse {
                track_count: 1,
                id1: 0,
                id2: 0,
                cddb: 0,
                tracks: vec![ArTrackEntry { confidence: 25, crc: s.v2, crc450: frame450(seg) }],
            }];
            let found = search_offsets(&ext, margin, n, false, false, &db, 0);
            assert_eq!(found.first(), Some(&(d as i32, 25)), "d={d}");
        }
    }

    #[test]
    fn checksum_bounds() {
        // Only words at MulBy 2940..=N-2940 count for a single-track disc.
        let n = 10_000usize;
        let mut w = vec![0u32; n];
        w[2938] = 1; // MulBy 2939: excluded
        w[2939] = 1; // MulBy 2940: included → +2940
        w[n - 2940] = 1; // MulBy n-2939: excluded
        w[n - 2941] = 1; // MulBy n-2940: included → +(n-2940)
        let c = checksums(&w, true, true);
        assert_eq!(c.v1, 2940 + (n as u32 - 2940));
    }
}
