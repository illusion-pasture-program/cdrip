//! Album metadata supplied by the caller (typically an AI reading the CD case).
//!
//! JSON shape (all fields optional except tracks for a tagged rip):
//! {
//!   "artist": "Album Artist", "album": "Title", "year": 1997, "genre": "Rock",
//!   "disc": 1, "discs": 2, "comment": "...", "cover": "C:/path/front.jpg",
//!   "tracks": [ "Plain Title", {"title": "T", "artist": "Guest", "composer": "C", "length": "3:45"} ]
//! }
//! `tracks[i]` describes the i-th *audio* track on the disc.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Meta {
    #[serde(default, alias = "album_artist", alias = "albumartist")]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub disc: Option<u32>,
    #[serde(default)]
    pub discs: Option<u32>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub tracks: Vec<TrackMeta>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum TrackMeta {
    Title(String),
    Full {
        title: String,
        #[serde(default)]
        artist: Option<String>,
        #[serde(default)]
        composer: Option<String>,
        /// "m:ss" as printed on the case; checked against the TOC.
        #[serde(default)]
        length: Option<String>,
    },
}

impl TrackMeta {
    pub fn title(&self) -> &str {
        match self {
            TrackMeta::Title(t) => t,
            TrackMeta::Full { title, .. } => title,
        }
    }
    pub fn artist(&self) -> Option<&str> {
        match self {
            TrackMeta::Full { artist: Some(a), .. } => Some(a),
            _ => None,
        }
    }
    pub fn composer(&self) -> Option<&str> {
        match self {
            TrackMeta::Full { composer: Some(c), .. } => Some(c),
            _ => None,
        }
    }
    pub fn length_secs(&self) -> Option<i64> {
        match self {
            TrackMeta::Full { length: Some(l), .. } => parse_len(l),
            _ => None,
        }
    }
}

pub fn parse_len(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    let mut secs = 0i64;
    for p in parts {
        secs = secs * 60 + p.trim().split('.').next()?.parse::<i64>().ok()?;
    }
    Some(secs)
}

pub fn load(path: &str) -> Result<Meta> {
    let text = if path == "-" {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
        s
    } else {
        std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?
    };
    // Accept UTF-8 with BOM (PowerShell's default for Out-File).
    let text = text.trim_start_matches('\u{feff}');
    serde_json::from_str(text).with_context(|| format!("parsing metadata JSON {path}"))
}
