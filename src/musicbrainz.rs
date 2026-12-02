//! MusicBrainz disc-ID lookup. Emits candidates already shaped as `--meta` JSON so a
//! caller can cross-check them against the CD case and pass one straight to `rip`.

use crate::toc::Toc;
use anyhow::{Context, Result};
use serde_json::{Value, json};

const UA: &str = concat!("cdrip/", env!("CARGO_PKG_VERSION"), " ( local CLI CD ripper )");

fn get(url: &str) -> Result<Option<Value>> {
    match crate::offsets::http().get(url).header("User-Agent", UA).header("Accept", "application/json").call() {
        Ok(mut r) => Ok(Some(serde_json::from_str(&r.body_mut().read_to_string()?)?)),
        Err(ureq::Error::StatusCode(404)) => Ok(None),
        Err(e) => Err(e).context("MusicBrainz request"),
    }
}

fn credit(v: &Value) -> String {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|c| format!("{}{}", c["name"].as_str().unwrap_or(""), c["joinphrase"].as_str().unwrap_or("")))
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn mmss(ms: Option<i64>) -> Option<String> {
    ms.map(|ms| {
        let s = (ms + 500) / 1000;
        format!("{}:{:02}", s / 60, s % 60)
    })
}

pub fn lookup(toc: &Toc) -> Result<Value> {
    let id = toc.musicbrainz_id();
    let inc = "inc=artist-credits+recordings&cdstubs=no&fmt=json";
    let mut exact = true;
    let mut res = get(&format!("https://musicbrainz.org/ws/2/discid/{id}?{inc}"))?;
    if res.as_ref().map(|r| r["releases"].as_array().map(|a| a.is_empty()).unwrap_or(true)).unwrap_or(true) {
        exact = false;
        res = get(&format!("https://musicbrainz.org/ws/2/discid/-?toc={}&{inc}", toc.musicbrainz_toc()))?;
    }
    let n_audio = toc.audio_tracks().len();
    let mut out = vec![];
    for r in res.as_ref().and_then(|r| r["releases"].as_array()).cloned().unwrap_or_default() {
        let media = r["media"].as_array().cloned().unwrap_or_default();
        let medium = media
            .iter()
            .find(|m| m["discs"].as_array().map(|d| d.iter().any(|d| d["id"] == id.as_str())).unwrap_or(false))
            .or_else(|| media.iter().find(|m| m["track-count"].as_u64() == Some(n_audio as u64)))
            .cloned()
            .unwrap_or(Value::Null);
        let album_artist = credit(&r["artist-credit"]);
        let tracks: Vec<Value> = medium["tracks"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|t| {
                let ta = credit(&t["artist-credit"]);
                let mut o = json!({"title": t["title"], "length": mmss(t["length"].as_i64())});
                if !ta.is_empty() && ta != album_artist {
                    o["artist"] = json!(ta);
                }
                o
            })
            .collect();
        let year = r["date"].as_str().and_then(|d| d.get(0..4)).and_then(|y| y.parse::<i32>().ok());
        out.push(json!({
            "mbid": r["id"],
            "country": r["country"],
            "date": r["date"],
            "barcode": r["barcode"],
            "disc_in_set": medium["position"],
            "discs_in_set": media.len(),
            "cover_art": format!("https://coverartarchive.org/release/{}/front", r["id"].as_str().unwrap_or("")),
            "meta": {
                "artist": album_artist,
                "album": r["title"],
                "year": year,
                "disc": if media.len() > 1 { medium["position"].clone() } else { Value::Null },
                "discs": if media.len() > 1 { json!(media.len()) } else { Value::Null },
                "tracks": tracks,
            }
        }));
    }
    Ok(json!({"musicbrainz_disc_id": id, "exact_match": exact && !out.is_empty(), "releases": out}))
}
