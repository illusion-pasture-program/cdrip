//! Table of contents, disc identifiers (AccurateRip, CDDB, MusicBrainz), CD-TEXT, ISRC/MCN.
//!
//! Disc-ID formulas follow whipper's `whipper/image/table.py` (accuraterip_ids,
//! accuraterip_path, getCDDBValues, _getMusicBrainzValues, getTrackEnd,
//! _getSessionGap) and freedb.py `DiscID.__int__`, which are known to agree with
//! the AccurateRip / freedb / MusicBrainz databases.

use crate::scsi::Drive;
use anyhow::{Result, bail};
use serde::Serialize;

pub const FRAMES_PER_SEC: i64 = 75;
pub const SAMPLES_PER_FRAME: i64 = 588;

#[derive(Debug, Clone, Serialize)]
pub struct Track {
    pub number: u8,
    /// LBA of index 01.
    pub start: i64,
    /// One past the last sector belonging to this track ("gaps appended" convention:
    /// the next track's pregap belongs to this track).
    pub end: i64,
    pub audio: bool,
    pub pre_emphasis: bool,
    pub copy_permitted: bool,
    pub four_channel: bool,
    pub session: u8,
}

impl Track {
    pub fn sectors(&self) -> i64 {
        self.end - self.start
    }
    pub fn length_str(&self) -> String {
        msf_len(self.sectors())
    }
}

pub fn msf_len(sectors: i64) -> String {
    let secs = sectors / FRAMES_PER_SEC;
    format!("{}:{:02}.{:02}", secs / 60, secs % 60, sectors % FRAMES_PER_SEC)
}

#[derive(Debug, Clone, Serialize)]
pub struct Toc {
    pub first: u8,
    pub last: u8,
    pub tracks: Vec<Track>,
    /// Lead-out LBA of the whole disc (last session).
    pub leadout: i64,
    pub sessions: u8,
}

impl Toc {
    pub fn read(drive: &Drive) -> Result<Toc> {
        let d = drive.read_toc_raw(0, 1)?;
        if d.len() < 12 {
            bail!("TOC too short");
        }
        let first = d[2];
        let last = d[3];
        // Session info (format 1): byte 3 = last session number, byte 6 = first track of last session.
        let (sessions, last_sess_first) = match drive.read_toc_raw(1, 0) {
            Ok(s) if s.len() >= 12 => (s[3], s[6]),
            _ => (1, first),
        };
        let mut raw = vec![]; // (number, control, lba)
        let mut leadout = None;
        for desc in d[4..].chunks_exact(8) {
            let control = desc[1] & 0x0F;
            let num = desc[2];
            let lba = i32::from_be_bytes([desc[4], desc[5], desc[6], desc[7]]) as i64;
            if num == 0xAA {
                leadout = Some(lba);
            } else {
                raw.push((num, control, lba));
            }
        }
        let leadout = leadout.ok_or_else(|| anyhow::anyhow!("TOC has no lead-out"))?;
        let mut tracks = vec![];
        for (i, &(num, control, lba)) in raw.iter().enumerate() {
            let session = if sessions > 1 && num >= last_sess_first { sessions } else { 1 };
            let end = if i + 1 < raw.len() {
                let (nnum, _, nlba) = raw[i + 1];
                let nsession = if sessions > 1 && nnum >= last_sess_first { sessions } else { 1 };
                if nsession > session {
                    // whipper _getSessionGap: 11400 for session 2, 6900 for later ones.
                    nlba - if nsession > 2 { 6900 } else { 11400 }
                } else {
                    nlba
                }
            } else {
                leadout
            };
            tracks.push(Track {
                number: num,
                start: lba,
                end,
                audio: control & 0x04 == 0,
                pre_emphasis: control & 0x04 == 0 && control & 0x01 != 0,
                copy_permitted: control & 0x02 != 0,
                four_channel: control & 0x04 == 0 && control & 0x08 != 0,
                session,
            });
        }
        Ok(Toc { first, last, tracks, leadout, sessions })
    }

    pub fn audio_tracks(&self) -> Vec<&Track> {
        self.tracks.iter().filter(|t| t.audio).collect()
    }

    /// Sectors before track 1 index 01 (hidden-track-one-audio candidate region beyond the
    /// standard 2-second pregap, which is not addressable as LBA >= 0).
    pub fn htoa_sectors(&self) -> i64 {
        self.tracks.first().map(|t| if t.audio { t.start } else { 0 }).unwrap_or(0)
    }

    /// whipper `accuraterip_ids`: data tracks are excluded from the sums, but the
    /// lead-out used is the end of the disc's last track (+1), and the multiplier for it is
    /// audio_count + 1. Each track's multiplier is its real track number.
    pub fn accuraterip_ids(&self) -> (u32, u32) {
        let mut id1: u32 = 0;
        let mut id2: u32 = 0;
        for t in self.tracks.iter().filter(|t| t.audio) {
            id1 = id1.wrapping_add(t.start as u32);
            id2 = id2.wrapping_add((t.start.max(1) as u32).wrapping_mul(t.number as u32));
        }
        let leadout = self.tracks.last().map(|t| t.end).unwrap_or(self.leadout) as u32;
        let n = self.audio_tracks().len() as u32;
        id1 = id1.wrapping_add(leadout);
        id2 = id2.wrapping_add(leadout.wrapping_mul(n + 1));
        (id1, id2)
    }

    /// whipper getCDDBValues + freedb DiscID.__int__: includes data tracks.
    pub fn cddb_id(&self) -> u32 {
        let digit_sum = |mut i: i64| {
            let mut s = 0;
            while i > 0 {
                s += i % 10;
                i /= 10;
            }
            s
        };
        let n: i64 = self.tracks.iter().map(|t| digit_sum((t.start + 150) / FRAMES_PER_SEC)).sum();
        let leadout = self.tracks.last().map(|t| t.end).unwrap_or(self.leadout);
        let t = leadout / FRAMES_PER_SEC - self.tracks[0].start / FRAMES_PER_SEC;
        (((n % 255) as u32) << 24) | (((t as u32) & 0xFFFF) << 8) | (self.tracks.len() as u32 & 0xFF)
    }

    pub fn accuraterip_url(&self) -> String {
        let (id1, id2) = self.accuraterip_ids();
        let h = format!("{id1:08x}");
        let c: Vec<char> = h.chars().collect();
        format!(
            "http://www.accuraterip.com/accuraterip/{}/{}/{}/dBAR-{:03}-{}-{:08x}-{:08x}.bin",
            c[7],
            c[6],
            c[5],
            self.audio_tracks().len(),
            h,
            id2,
            self.cddb_id()
        )
    }

    /// whipper `_getMusicBrainzValues` → libdiscid `put` → SHA-1 of
    /// "%02X first" "%02X last" then 100 × "%08X" (index 0 = lead-out), base64 with
    /// '+'→'.', '/'→'_', '='→'-'.
    pub fn musicbrainz_id(&self) -> String {
        let audio: Vec<&Track> = self.audio_tracks();
        let last = audio.len();
        let mut offsets = [0u32; 100];
        let mut leadout_sec = None;
        let mut additional = 0;
        for (i, t) in self.tracks.iter().enumerate() {
            if !t.audio {
                if i < self.tracks.len() - 1 {
                    additional += 1;
                } else {
                    leadout_sec = Some(t.start - 11400 + 150);
                }
            }
        }
        let leadout = leadout_sec.unwrap_or_else(|| {
            // getTrackEnd(lastTrack + additional) + 1 + 150
            let idx = (last + additional).min(self.tracks.len()) - 1;
            self.tracks[idx].end + 150
        });
        offsets[0] = leadout as u32;
        for (i, t) in audio.iter().enumerate() {
            offsets[i + 1] = (t.start + 150) as u32;
        }
        let mut s = format!("{:02X}{:02X}", 1, last);
        for o in offsets {
            s.push_str(&format!("{o:08X}"));
        }
        let digest = sha1_smol::Sha1::from(s.as_bytes()).digest().bytes();
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .encode(digest)
            .replace('+', ".")
            .replace('/', "_")
            .replace('=', "-")
    }

    /// MusicBrainz TOC string for the `toc=` lookup fallback: first last leadout offsets...
    pub fn musicbrainz_toc(&self) -> String {
        let audio = self.audio_tracks();
        let last_end = audio.last().map(|t| t.end).unwrap_or(0);
        let mut v = vec![1.to_string(), audio.len().to_string(), (last_end + 150).to_string()];
        v.extend(audio.iter().map(|t| (t.start + 150).to_string()));
        v.join("+")
    }
}

/// CD-TEXT, block 0, single-byte (ISO-8859-1 / ASCII) packs only.
#[derive(Debug, Clone, Serialize, Default)]
pub struct CdText {
    pub album_title: Option<String>,
    pub album_performer: Option<String>,
    pub genre: Option<String>,
    pub disc_id: Option<String>,
    pub upc: Option<String>,
    /// Indexed by track number.
    pub titles: std::collections::BTreeMap<u8, String>,
    pub performers: std::collections::BTreeMap<u8, String>,
    pub songwriters: std::collections::BTreeMap<u8, String>,
    pub composers: std::collections::BTreeMap<u8, String>,
}

impl CdText {
    pub fn is_empty(&self) -> bool {
        self.album_title.is_none() && self.album_performer.is_none() && self.titles.is_empty() && self.performers.is_empty()
    }

    /// Parse READ TOC format 5 output: 4-byte header then 18-byte packs
    /// [type, track, seq, block/charpos, 12 text bytes, 2 CRC bytes].
    pub fn parse(d: &[u8]) -> CdText {
        let mut out = CdText::default();
        if d.len() < 4 + 18 {
            return out;
        }
        use std::collections::BTreeMap;
        // per pack type: (first track number, concatenated text)
        let mut streams: BTreeMap<u8, (u8, Vec<u8>)> = BTreeMap::new();
        for p in d[4..].chunks_exact(18) {
            let ty = p[0];
            let block = (p[3] >> 4) & 0x07;
            let dbcc = p[3] & 0x80 != 0;
            if block != 0 || dbcc || !(0x80..=0x8F).contains(&ty) {
                continue;
            }
            let e = streams.entry(ty).or_insert((p[1] & 0x7F, vec![]));
            e.1.extend_from_slice(&p[4..16]);
        }
        for (ty, (first_track, bytes)) in streams {
            let mut strings: Vec<String> = vec![];
            for part in bytes.split(|&b| b == 0) {
                let s: String = part.iter().map(|&b| b as char).collect();
                // A lone TAB means "same as previous" (MMC Annex J).
                if s == "\t" {
                    let prev = strings.last().cloned().unwrap_or_default();
                    strings.push(prev);
                } else {
                    strings.push(s);
                }
            }
            for (i, s) in strings.into_iter().enumerate() {
                let s = s.trim().to_string();
                if s.is_empty() {
                    continue;
                }
                let tn = first_track as usize + i;
                if tn > 99 {
                    break;
                }
                let tn = tn as u8;
                match (ty, tn) {
                    (0x80, 0) => out.album_title = Some(s),
                    (0x80, n) => {
                        out.titles.insert(n, s);
                    }
                    (0x81, 0) => out.album_performer = Some(s),
                    (0x81, n) => {
                        out.performers.insert(n, s);
                    }
                    (0x82, n) if n > 0 => {
                        out.songwriters.insert(n, s);
                    }
                    (0x83, n) if n > 0 => {
                        out.composers.insert(n, s);
                    }
                    (0x86, 0) => out.disc_id = Some(s),
                    (0x8E, 0) => out.upc = Some(s),
                    _ => {}
                }
            }
        }
        out
    }

    pub fn read(drive: &Drive) -> CdText {
        match drive.read_toc_raw(5, 0) {
            Ok(d) => CdText::parse(&d),
            Err(_) => CdText::default(),
        }
    }
}

/// Media Catalog Number (UPC/EAN) from sub-channel Q, if the disc carries one.
pub fn read_mcn(drive: &Drive) -> Option<String> {
    let d = drive.read_subchannel(2, 0).ok()?;
    // header(4) + format(1) + reserved(3) + MCVal bit7 of byte 8 + 13 ASCII bytes 9..22
    if d.len() < 22 || d[8] & 0x80 == 0 {
        return None;
    }
    let s: String = d[9..22].iter().map(|&b| b as char).collect();
    let s = s.trim_matches(char::from(0)).trim().to_string();
    if s.is_empty() || s.chars().all(|c| c == '0') { None } else { Some(s) }
}

/// ISRC of a track from sub-channel Q.
pub fn read_isrc(drive: &Drive, track: u8) -> Option<String> {
    let d = drive.read_subchannel(3, track).ok()?;
    // header(4) + format(1) + adr/ctl(1) + track(1) + reserved(1) + TCVal bit7 of byte 8 + 12 bytes 9..21
    if d.len() < 21 || d[8] & 0x80 == 0 {
        return None;
    }
    let s: String = d[9..21].iter().map(|&b| b as char).collect();
    let s = s.trim_matches(char::from(0)).trim().to_string();
    if s.len() == 12 && s.chars().all(|c| c.is_ascii_alphanumeric()) { Some(s) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toc(starts: &[i64], leadout: i64) -> Toc {
        let tracks = starts
            .iter()
            .enumerate()
            .map(|(i, &s)| Track {
                number: i as u8 + 1,
                start: s,
                end: if i + 1 < starts.len() { starts[i + 1] } else { leadout },
                audio: true,
                pre_emphasis: false,
                copy_permitted: false,
                four_channel: false,
                session: 1,
            })
            .collect();
        Toc { first: 1, last: starts.len() as u8, tracks, leadout, sessions: 1 }
    }

    /// Reference vector from libdiscid's test suite (test_put.c):
    /// first=1 last=22 lead-out=303602, offsets below → "xUp1F2NkfP8s8jaeFn_Av3jNEI4-".
    #[test]
    fn musicbrainz_id_libdiscid_vector() {
        let starts = [
            150, 9700, 25887, 39297, 53795, 63735, 77517, 94877, 107270, 123552, 135522, 148422, 161197, 174790, 192022,
            205545, 218010, 228700, 239590, 255470, 266932, 288750,
        ];
        let t = toc(&starts.iter().map(|s| s - 150).collect::<Vec<_>>(), 303602 - 150);
        assert_eq!(t.musicbrainz_id(), "xUp1F2NkfP8s8jaeFn_Av3jNEI4-");
    }
}
