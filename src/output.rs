//! Writing WAV and MP3 files, with tags.

use anyhow::{Context, Result};
use id3::{Frame, TagLike, Version};
use mp3lame_encoder::{Bitrate, Builder, FlushNoGap, InterleavedPcm, Quality};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct Tags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track: u32,
    pub total_tracks: u32,
    pub disc: Option<u32>,
    pub total_discs: Option<u32>,
    pub year: Option<i32>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub isrc: Option<String>,
    pub comment: Option<String>,
    pub cover: Option<(String, Vec<u8>)>, // (mime, bytes)
}

/// Windows-safe file name component.
pub fn sanitize(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 32 => '_',
            c => c,
        })
        .collect();
    out = out.trim().trim_end_matches('.').trim().to_string();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
        "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if out.is_empty() {
        out = "_".into();
    }
    if RESERVED.contains(&out.to_uppercase().as_str()) {
        out.push('_');
    }
    if out.chars().count() > 120 {
        out = out.chars().take(120).collect::<String>().trim().to_string();
    }
    out
}

fn info_chunk(t: &Tags) -> Vec<u8> {
    let mut sub = Vec::new();
    let mut put = |id: &[u8; 4], val: &str| {
        if val.is_empty() {
            return;
        }
        let mut b = val.as_bytes().to_vec();
        b.push(0);
        sub.extend_from_slice(id);
        sub.extend_from_slice(&(b.len() as u32).to_le_bytes());
        sub.extend_from_slice(&b);
        if b.len() % 2 == 1 {
            sub.push(0);
        }
    };
    put(b"INAM", &t.title);
    put(b"IART", &t.artist);
    put(b"IPRD", &t.album);
    put(b"ITRK", &if t.track > 0 { t.track.to_string() } else { String::new() });
    put(b"ICRD", &t.year.map(|y| y.to_string()).unwrap_or_default());
    put(b"IGNR", t.genre.as_deref().unwrap_or(""));
    put(b"ICMT", t.comment.as_deref().unwrap_or(""));
    put(b"ISFT", concat!("cdrip ", env!("CARGO_PKG_VERSION")));
    let mut out = b"LIST".to_vec();
    out.extend_from_slice(&((sub.len() + 4) as u32).to_le_bytes());
    out.extend_from_slice(b"INFO");
    out.extend_from_slice(&sub);
    out
}

/// 44.1 kHz / 16-bit / stereo PCM WAV with RIFF LIST/INFO tags, then an ID3v2.3 "id3 "
/// chunk (read by foobar2000, Windows, Mp3tag, etc.).
pub fn write_wav(path: &Path, pcm: &[u8], tags: &Tags) -> Result<()> {
    let info = info_chunk(tags);
    let riff_len = 4 + (8 + 16) + (8 + pcm.len()) + info.len();
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?);
    f.write_all(b"RIFF")?;
    f.write_all(&(riff_len as u32).to_le_bytes())?;
    f.write_all(b"WAVE")?;
    f.write_all(b"fmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&2u16.to_le_bytes())?; // channels
    f.write_all(&44100u32.to_le_bytes())?;
    f.write_all(&(44100u32 * 4).to_le_bytes())?; // byte rate
    f.write_all(&4u16.to_le_bytes())?; // block align
    f.write_all(&16u16.to_le_bytes())?; // bits
    f.write_all(b"data")?;
    f.write_all(&(pcm.len() as u32).to_le_bytes())?;
    f.write_all(pcm)?; // CD sectors are always a multiple of 4 bytes → no pad byte needed
    f.write_all(&info)?;
    f.flush()?;
    drop(f);
    // id3 detects the RIFF container and stores the tag as an "ID3 " chunk.
    id3_tag(tags).write_to_path(path, Version::Id3v23).context("writing WAV id3 chunk")?;
    Ok(())
}

fn id3_tag(t: &Tags) -> id3::Tag {
    let mut tag = id3::Tag::new();
    tag.set_title(&t.title);
    tag.set_artist(&t.artist);
    tag.set_album(&t.album);
    if !t.album_artist.is_empty() {
        tag.set_album_artist(&t.album_artist);
    }
    // 0 = unknown (e.g. a joined gapless file): omit rather than write "0/0".
    if t.track > 0 {
        tag.set_track(t.track);
    }
    if t.total_tracks > 0 {
        tag.set_total_tracks(t.total_tracks);
    }
    if let Some(d) = t.disc {
        tag.set_disc(d);
    }
    if let Some(d) = t.total_discs {
        tag.set_total_discs(d);
    }
    if let Some(y) = t.year {
        tag.set_year(y);
    }
    if let Some(g) = &t.genre {
        tag.set_genre(g);
    }
    if let Some(c) = &t.composer {
        tag.add_frame(Frame::text("TCOM", c));
    }
    if let Some(i) = &t.isrc {
        tag.add_frame(Frame::text("TSRC", i));
    }
    if let Some(c) = &t.comment {
        tag.add_frame(id3::frame::Comment { lang: "eng".into(), description: String::new(), text: c.clone() });
    }
    tag.add_frame(Frame::text("TENC", concat!("cdrip ", env!("CARGO_PKG_VERSION"))));
    if let Some((mime, data)) = &t.cover {
        tag.add_frame(id3::frame::Picture {
            mime_type: mime.clone(),
            picture_type: id3::frame::PictureType::CoverFront,
            description: String::new(),
            data: data.clone(),
        });
    }
    tag
}

pub fn bitrate(kbps: u32) -> Result<Bitrate> {
    Ok(match kbps {
        8 => Bitrate::Kbps8,
        16 => Bitrate::Kbps16,
        24 => Bitrate::Kbps24,
        32 => Bitrate::Kbps32,
        40 => Bitrate::Kbps40,
        48 => Bitrate::Kbps48,
        64 => Bitrate::Kbps64,
        80 => Bitrate::Kbps80,
        96 => Bitrate::Kbps96,
        112 => Bitrate::Kbps112,
        128 => Bitrate::Kbps128,
        160 => Bitrate::Kbps160,
        192 => Bitrate::Kbps192,
        224 => Bitrate::Kbps224,
        256 => Bitrate::Kbps256,
        320 => Bitrate::Kbps320,
        _ => anyhow::bail!("unsupported MP3 bitrate {kbps} (use 128/160/192/224/256/320)"),
    })
}

/// CBR MP3 via libmp3lame (-q 2, joint stereo default), with the LAME/Xing "Info" frame
/// rewritten at the end so players know encoder delay/padding (gapless playback).
pub fn write_mp3(path: &Path, pcm: &[u8], kbps: u32, tags: &Tags) -> Result<()> {
    let mut b = Builder::new().context("creating LAME encoder")?;
    b.set_num_channels(2).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    b.set_sample_rate(44_100).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    b.set_brate(bitrate(kbps)?).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    b.set_quality(Quality::NearBest).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    b.set_to_write_vbr_tag(true).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut enc = b.build().map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let samples: Vec<i16> = pcm.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
    let mut out = Vec::with_capacity(mp3lame_encoder::max_required_buffer_size(samples.len() / 2) + 7200);
    for chunk in samples.chunks(1152 * 2 * 64) {
        out.reserve(mp3lame_encoder::max_required_buffer_size(chunk.len() / 2));
        enc.encode_to_vec(InterleavedPcm(chunk), &mut out).map_err(|e| anyhow::anyhow!("mp3 encode: {e:?}"))?;
    }
    out.reserve(7200);
    enc.flush_to_vec::<FlushNoGap>(&mut out).map_err(|e| anyhow::anyhow!("mp3 flush: {e:?}"))?;
    // Replace LAME's placeholder first frame with the final Info/LAME tag.
    let mut lametag = Vec::with_capacity(enc.lame_tag_size().max(1));
    if enc.lame_tag_encode_to_vec(&mut lametag).is_some() && lametag.len() <= out.len() {
        out[..lametag.len()].copy_from_slice(&lametag);
    }
    std::fs::write(path, &out).with_context(|| format!("writing {}", path.display()))?;
    id3_tag(tags).write_to_path(path, Version::Id3v23).context("writing MP3 id3 tag")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Writes a 3 s 440 Hz tone as WAV + MP3 into $CDRIP_TEST_OUT (if set) for inspection
    /// with ffprobe; checks the WAV data round-trips bit-exactly.
    #[test]
    fn write_files() {
        let dir = std::env::var_os("CDRIP_TEST_OUT").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let n = 44100 * 3;
        let pcm: Vec<u8> = (0..n)
            .flat_map(|i| {
                let v = ((i as f64 * 440.0 * std::f64::consts::TAU / 44100.0).sin() * 12000.0) as i16;
                [v.to_le_bytes(), (-v).to_le_bytes()].concat()
            })
            .collect();
        let tags = super::Tags {
            title: "Tøne: test?".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            album_artist: "Artist".into(),
            track: 1,
            total_tracks: 9,
            year: Some(1999),
            isrc: Some("USABC9900001".into()),
            ..Default::default()
        };
        let w = dir.join("cdrip-test.wav");
        super::write_wav(&w, &pcm, &tags).unwrap();
        super::write_mp3(&dir.join("cdrip-test.mp3"), &pcm, 192, &tags).unwrap();
        let bytes = std::fs::read(&w).unwrap();
        let pos = bytes.windows(4).position(|x| x == b"data").unwrap();
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        assert_eq!(&bytes[pos + 8..pos + 8 + len], &pcm[..]);
    }
}

pub fn image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}
