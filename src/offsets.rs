//! Drive read-offset lookup.
//!
//! Source of truth: AccurateRip's community table at http://www.accuraterip.com/driveoffsets.htm
//! (rows of <td>Vendor - Model</td><td>+N</td><td>submissions</td><td>agree%</td>).
//! The page is cached under %LOCALAPPDATA%\cdrip\. A user-pinned offset (`cdrip offset --set`)
//! overrides it, and `--offset` on the command line overrides both.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const URL: &str = "http://www.accuraterip.com/driveoffsets.htm";

/// Shared HTTP client: every network call is bounded (15 s total per request).
pub fn http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .user_agent(concat!("cdrip/", env!("CARGO_PKG_VERSION"), " ( local CLI CD ripper )"))
        .build()
        .into()
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let d = base.join("cdrip");
    let _ = std::fs::create_dir_all(&d);
    d
}

#[derive(Debug, Clone, Serialize)]
pub struct OffsetInfo {
    pub samples: i32,
    /// "cli", "pinned", "accuraterip-db", or "unknown".
    pub source: String,
    pub db_name: Option<String>,
    pub db_submissions: Option<u32>,
    pub db_agree: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Pinned {
    /// key: normalized "VENDOR|PRODUCT"
    offsets: std::collections::BTreeMap<String, i32>,
}

fn pin_path() -> PathBuf {
    data_dir().join("drive-offsets.json")
}

fn key(vendor: &str, product: &str) -> String {
    format!("{}|{}", vendor.trim().to_uppercase(), product.trim().to_uppercase())
}

fn load_pins() -> Pinned {
    std::fs::read_to_string(pin_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn pin(vendor: &str, product: &str, offset: i32) -> Result<()> {
    let mut p = load_pins();
    p.offsets.insert(key(vendor, product), offset);
    std::fs::write(pin_path(), serde_json::to_string_pretty(&p)?)?;
    Ok(())
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase()
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&").replace("&nbsp;", " ").trim().to_string()
}

struct Row {
    name: String,
    offset: i32,
    submissions: u32,
    agree: String,
}

fn parse_table(html: &str) -> Vec<Row> {
    let mut rows = vec![];
    for tr in html.split("<tr>").skip(1) {
        let cells: Vec<String> = tr.split("<td").skip(1).map(|c| strip_tags(&format!("<td{c}"))).collect();
        if cells.len() < 4 {
            continue;
        }
        let Ok(offset) = cells[1].replace('+', "").trim().parse::<i32>() else { continue };
        let submissions = cells[2].trim().parse().unwrap_or(0);
        rows.push(Row { name: cells[0].clone(), offset, submissions, agree: cells[3].clone() });
    }
    rows
}

fn load_table(refresh: bool) -> Result<String> {
    let p = data_dir().join("driveoffsets.htm");
    let fresh = std::fs::metadata(&p)
        .and_then(|m| m.modified())
        .map(|t| t.elapsed().map(|e| e.as_secs() < 30 * 86400).unwrap_or(false))
        .unwrap_or(false);
    if fresh && !refresh {
        return Ok(std::fs::read_to_string(&p)?);
    }
    match http().get(URL).call() {
        Ok(mut r) => {
            let body = r.body_mut().with_config().limit(16 << 20).read_to_string()?;
            std::fs::write(&p, &body)?;
            Ok(body)
        }
        Err(e) => {
            if p.exists() {
                Ok(std::fs::read_to_string(&p)?)
            } else {
                Err(e).context("downloading AccurateRip drive offset table")
            }
        }
    }
}

/// Resolve the read offset for a drive identified by its INQUIRY vendor/product.
/// Matching is on the model (INQUIRY product) only, alphanumerics normalized, because
/// AccurateRip lists drives under marketing vendor names (e.g. "LG Electronics" for
/// INQUIRY vendor "HL-DT-ST"). Among equal-model rows the one with most submissions wins.
pub fn resolve(vendor: &str, product: &str, cli: Option<i32>) -> OffsetInfo {
    if let Some(o) = cli {
        return OffsetInfo { samples: o, source: "cli".into(), db_name: None, db_submissions: None, db_agree: None };
    }
    if let Some(&o) = load_pins().offsets.get(&key(vendor, product)) {
        return OffsetInfo { samples: o, source: "pinned".into(), db_name: None, db_submissions: None, db_agree: None };
    }
    if let Ok(html) = load_table(false) {
        let want = norm(product);
        let best = parse_table(&html)
            .into_iter()
            .filter(|r| {
                let model = r.name.split_once(" - ").map(|(_, m)| m).unwrap_or(&r.name);
                norm(model) == want
            })
            .max_by_key(|r| r.submissions);
        if let Some(r) = best {
            return OffsetInfo {
                samples: r.offset,
                source: "accuraterip-db".into(),
                db_name: Some(r.name),
                db_submissions: Some(r.submissions),
                db_agree: Some(r.agree),
            };
        }
    }
    OffsetInfo { samples: 0, source: "unknown".into(), db_name: None, db_submissions: None, db_agree: None }
}
