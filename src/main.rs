use cdrip::{accuraterip, health, meta, musicbrainz, offsets, output, ripper, scsi, songs, toc};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "cdrip",
    version,
    about = "Accurate, scriptable audio-CD ripper (secure reads, C2, AccurateRip, WAV + MP3).",
    long_about = "Accurate, scriptable audio-CD ripper.\n\nDesigned to be driven by a person or an AI agent: every command takes --json \
                  for machine-readable stdout; progress goes to stderr.\n\nTypical flow:\n  cdrip info --json            # TOC, lengths, disc IDs, CD-TEXT\n  \
                  cdrip lookup --json          # optional MusicBrainz candidates\n  cdrip rip --meta album.json  # rip, verify, write WAV + 192k MP3"
)]
struct Cli {
    /// Drive letter (e.g. H). Auto-detected when only one optical drive exists.
    #[arg(long, short = 'd', global = true)]
    drive: Option<String>,
    /// Machine-readable JSON on stdout.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List optical drives with model, capabilities, read offset, and disc presence.
    Drives,
    /// Read the disc: TOC, track lengths, AccurateRip/CDDB/MusicBrainz IDs, CD-TEXT, ISRCs.
    Info {
        /// Also read per-track ISRCs from sub-channel (slow on some drives).
        #[arg(long)]
        isrc: bool,
        /// Also query the AccurateRip database for this disc.
        #[arg(long)]
        ar: bool,
    },
    /// Look the disc up on MusicBrainz; candidates are emitted in --meta format.
    Lookup,
    /// Rip the disc (or selected tracks), verify, and write files.
    Rip(RipArgs),
    /// Work out which tracks belong to which song (rehearsal-point discs): finds song breaks
    /// in the audio, optionally reads the guide-vocal lyrics, and maps the label's song list
    /// onto track groups. Can write a ready-made --meta file for `rip`.
    Songs(SongsArgs),
    /// Eject the tray.
    Eject,
    /// Close the tray.
    Load,
    /// Show the drive's read offset, or pin one with --set.
    Offset {
        /// Pin this offset (samples) for the drive, overriding the AccurateRip table.
        #[arg(long, allow_hyphen_values = true)]
        set: Option<i32>,
        /// Re-download the AccurateRip drive offset table.
        #[arg(long)]
        refresh: bool,
    },
}

#[derive(clap::Args)]
struct SongsArgs {
    /// Song title in label order; repeat for each song.
    #[arg(long = "song")]
    songs: Vec<String>,
    /// File with one song title per line, in label order.
    #[arg(long)]
    songs_file: Option<PathBuf>,
    /// Transcribe guide vocals (local faster-whisper, no downloads) to identify each song.
    #[arg(long)]
    lyrics: bool,
    /// faster-whisper model name; must already be in the local Hugging Face cache.
    #[arg(long, default_value = "small.en")]
    whisper_model: String,
    /// Write a metadata JSON for `cdrip rip --meta` with per-track "(pt. N)" titles.
    #[arg(long)]
    write_meta: Option<PathBuf>,
    #[arg(long)]
    artist: Option<String>,
    #[arg(long)]
    album: Option<String>,
    #[arg(long)]
    year: Option<i32>,
    #[arg(long)]
    genre: Option<String>,
    /// Read offset in samples (overrides pinned / AccurateRip-table value).
    #[arg(long, allow_hyphen_values = true)]
    offset: Option<i32>,
    /// Analyse already-ripped "NN - *.wav" files in this folder instead of the disc.
    #[arg(long)]
    from_dir: Option<PathBuf>,
}

#[derive(clap::Args)]
struct RipArgs {
    /// Metadata JSON file ("-" = stdin). See README for the shape.
    #[arg(long)]
    meta: Option<String>,
    /// Album artist (overrides --meta).
    #[arg(long)]
    artist: Option<String>,
    /// Album title (overrides --meta).
    #[arg(long)]
    album: Option<String>,
    #[arg(long)]
    year: Option<i32>,
    #[arg(long)]
    genre: Option<String>,
    /// Track title, repeatable: --title "3=Song Name" (3 = position among audio tracks).
    #[arg(long = "title", value_name = "N=TITLE")]
    titles: Vec<String>,
    /// Cover image to embed in MP3/WAV tags and save as cover.<ext>.
    #[arg(long)]
    cover: Option<PathBuf>,
    /// Output root. Files go to <out>/<artist>/<album (year)>/{wav,mp3}/.
    /// Default: $CDRIP_OUT or %USERPROFILE%\Music\CD Rips.
    #[arg(long, short = 'o')]
    out: Option<PathBuf>,
    /// Write files directly into --out (no <artist>/<album>/{wav,mp3} subfolders).
    #[arg(long)]
    flat: bool,
    /// Output formats, comma separated.
    #[arg(long, default_value = "wav,mp3", value_delimiter = ',')]
    formats: Vec<String>,
    /// MP3 CBR bitrate in kbps.
    #[arg(long, default_value_t = 192)]
    bitrate: u32,
    /// Only these tracks, e.g. "1-3,7".
    #[arg(long)]
    tracks: Option<String>,
    /// Read offset in samples (overrides pinned / AccurateRip-table value).
    #[arg(long, allow_hyphen_values = true)]
    offset: Option<i32>,
    /// Always do the full two-pass secure read even when AccurateRip already matches.
    #[arg(long)]
    paranoid: bool,
    /// One pass only, no re-reads (fast, unverified unless AccurateRip matches).
    #[arg(long, conflicts_with = "paranoid")]
    burst: bool,
    /// Max re-read rounds for suspect sectors.
    #[arg(long, default_value_t = 16)]
    max_retries: u32,
    /// Identical clean reads required to settle a suspect sector.
    #[arg(long, default_value_t = 3)]
    min_agree: u32,
    /// Don't use C2 error pointers even if the drive supports them.
    #[arg(long)]
    no_c2: bool,
    /// What to do when the disc reads badly (C2 flood, unreadable sectors, crawling
    /// reads, re-reads not converging): stop and report (exit 3, finished tracks kept),
    /// adapt (C2 off / slower drive, announced; stops if it recurs), or continue.
    #[arg(long, value_enum, default_value_t = health::Policy::Stop)]
    on_trouble: health::Policy,
    /// Read speed as a multiple of 1x (176.4 KB/s). Default: drive maximum.
    #[arg(long)]
    speed: Option<u32>,
    /// Proceed even if the metadata's track count or lengths disagree with the disc.
    #[arg(long)]
    force: bool,
    /// Print the plan (paths, tags, offset) without reading audio.
    #[arg(long)]
    dry_run: bool,
    /// Eject when done.
    #[arg(long)]
    eject: bool,
    /// Skip AccurateRip lookup (offline).
    #[arg(long)]
    no_accuraterip: bool,
}

fn drive_letter(s: &Option<String>) -> Option<char> {
    s.as_ref().and_then(|s| s.chars().next())
}

fn main() {
    let cli = Cli::parse();
    let json_mode = cli.json;
    match run(cli) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            if json_mode {
                println!("{}", json!({"ok": false, "error": format!("{e:#}")}));
            } else {
                eprintln!("error: {e:#}");
            }
            std::process::exit(1);
        }
    }
}

fn emit(json_mode: bool, v: &Value, human: impl FnOnce()) {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(v).unwrap());
    } else {
        human();
    }
}

fn run(cli: Cli) -> Result<i32> {
    let letter = drive_letter(&cli.drive);
    match cli.cmd {
        Cmd::Drives => cmd_drives(cli.json),
        Cmd::Info { isrc, ar } => cmd_info(letter, cli.json, isrc, ar),
        Cmd::Lookup => {
            let d = scsi::open_auto(letter)?;
            d.wait_ready(20)?;
            let toc = toc::Toc::read(&d)?;
            let v = musicbrainz::lookup(&toc)?;
            emit(cli.json, &v, || {
                println!("MusicBrainz disc ID: {}", v["musicbrainz_disc_id"].as_str().unwrap_or(""));
                for r in v["releases"].as_array().unwrap() {
                    println!(
                        "\n{} — {} ({}, {})  mbid {}",
                        r["meta"]["artist"].as_str().unwrap_or(""),
                        r["meta"]["album"].as_str().unwrap_or(""),
                        r["date"].as_str().unwrap_or("?"),
                        r["country"].as_str().unwrap_or("?"),
                        r["mbid"].as_str().unwrap_or("")
                    );
                    for (i, t) in r["meta"]["tracks"].as_array().unwrap().iter().enumerate() {
                        println!("  {:02}. {}  {}", i + 1, t["title"].as_str().unwrap_or(""), t["length"].as_str().unwrap_or(""));
                    }
                }
                if v["releases"].as_array().unwrap().is_empty() {
                    println!("no MusicBrainz release found for this disc");
                }
            });
            Ok(0)
        }
        Cmd::Eject | Cmd::Load => {
            let load = matches!(cli.cmd, Cmd::Load);
            let d = scsi::open_auto(letter)?;
            d.eject(load)?;
            emit(cli.json, &json!({"ok": true, "drive": format!("{}:", d.letter)}), || {
                eprintln!("{} {}:", if load { "loaded" } else { "ejected" }, d.letter)
            });
            Ok(0)
        }
        Cmd::Offset { set, refresh } => {
            let d = scsi::open_auto(letter)?;
            let inq = d.inquiry()?;
            if refresh {
                let _ = std::fs::remove_file(offsets::data_dir().join("driveoffsets.htm"));
            }
            if let Some(o) = set {
                offsets::pin(&inq.vendor, &inq.product, o)?;
            }
            let info = offsets::resolve(&inq.vendor, &inq.product, None);
            emit(cli.json, &json!({"drive": inq, "offset": info}), || {
                println!("{} {} {}: read offset {:+} ({})", inq.vendor, inq.product, inq.revision, info.samples, info.source);
                if let Some(n) = &info.db_name {
                    println!(
                        "  AccurateRip table: \"{n}\", {} submissions, {} agree",
                        info.db_submissions.unwrap_or(0),
                        info.db_agree.clone().unwrap_or_default()
                    );
                }
            });
            Ok(0)
        }
        Cmd::Rip(a) => cmd_rip(letter, cli.json, a),
        Cmd::Songs(a) => cmd_songs(letter, cli.json, a),
    }
}

fn cmd_songs(letter: Option<char>, json_mode: bool, a: SongsArgs) -> Result<i32> {
    let mut titles = a.songs.clone();
    if let Some(p) = &a.songs_file {
        let text = std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
        titles.extend(text.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from));
    }
    // C2 off: this is an analysis read; a C2 flood (seen on some discs) would only slow it down.
    let mut health = health::Health::new(health::Policy::Stop, false);
    let mut args = songs::SongsArgs { titles: titles.clone(), lyrics: a.lyrics, whisper_model: a.whisper_model.clone(), offset: 0 };
    let r = match &a.from_dir {
        Some(dir) => songs::analyze_dir(dir, &args, &|m| status(m))?,
        None => {
            let d = scsi::open_auto(letter)?;
            let inq = d.inquiry()?;
            let caps = d.capabilities().ok();
            let di = read_disc(&d)?;
            args.offset = offsets::resolve(&inq.vendor, &inq.product, a.offset).samples;
            let flush = caps.as_ref().map(|c| (c.buffer_kib as i64 * 1024 * 3 / 2) / 2352).unwrap_or(0).max(1000);
            songs::analyze(&d, &di.toc, &args, &|m| status(m), flush, &mut health)?
        }
    };
    let n_tracks: usize = r.groups.iter().map(|g| (g.last_track - g.first_track + 1) as usize).sum();

    let mut meta_written = None;
    if let Some(p) = &a.write_meta {
        let m = json!({
            "artist": a.artist, "album": a.album, "year": a.year, "genre": a.genre,
            "comment": "Track titles mapped by `cdrip songs` from song breaks in the audio{}.".replace(
                "{}", if a.lyrics { " and the guide-vocal lyrics" } else { "" }),
            "tracks": songs::track_titles(&r.groups),
        });
        std::fs::write(p, serde_json::to_string_pretty(&m)?)?;
        meta_written = Some(p.clone());
    }
    let any_uncertain = r.groups.iter().any(|g| g.uncertain);
    let out = json!({
        "audio_track_count": n_tracks,
        "groups": r.groups,
        "song_titles_given": titles.len(),
        "vocal_channel": r.vocal_channel,
        "uncertain": any_uncertain || !r.notes.is_empty(),
        "notes": r.notes,
        "meta_written": meta_written,
        "alerts": health.alerts,
    });
    emit(json_mode, &out, || {
        println!("{} audio tracks → {} groups{}", n_tracks, r.groups.len(),
            r.vocal_channel.as_ref().map(|c| format!(" (guide vocals on {c})")).unwrap_or_default());
        for g in &r.groups {
            let tracks = if g.first_track == g.last_track { format!("{}", g.first_track) } else { format!("{}-{}", g.first_track, g.last_track) };
            let evidence = match (&g.title, a.lyrics) {
                (Some(_), true) if g.match_score >= 1.0 => "  [title heard in lyrics]",
                (Some(_), true) => "  [placed by order between confirmed songs]",
                (Some(_), false) => "  [placed by order]",
                _ => "",
            };
            println!(
                "  {:>2}. tracks {:<7} {:>5}  {}{}{}",
                g.group,
                tracks,
                g.length,
                g.title.clone().unwrap_or_else(|| "(unlisted)".into()),
                evidence,
                if g.uncertain { format!("   ?? could also be group(s) {:?}", g.alternatives) } else { String::new() }
            );
            if let Some(l) = &g.lyrics_excerpt {
                let l: String = l.chars().take(90).collect();
                println!("      {}", if l.is_empty() { "[no vocals]".to_string() } else { format!("\"{l}…\"") });
            }
        }
        for n in &r.notes {
            println!("NOTE: {n}");
        }
        if let Some(p) = &meta_written {
            println!("Wrote {}", p.display());
        }
    });
    Ok(if any_uncertain || !r.notes.is_empty() { 2 } else { 0 })
}

fn cmd_drives(json_mode: bool) -> Result<i32> {
    let mut list = vec![];
    for l in scsi::list_cd_letters() {
        let mut v = json!({"drive": format!("{l}:")});
        match scsi::Drive::open(l) {
            Ok(d) => {
                if let Ok(i) = d.inquiry() {
                    v["offset"] = serde_json::to_value(offsets::resolve(&i.vendor, &i.product, None))?;
                    v["inquiry"] = serde_json::to_value(&i)?;
                }
                if let Ok(c) = d.capabilities() {
                    v["capabilities"] = serde_json::to_value(c)?;
                }
                v["max_transfer_bytes"] = json!(d.max_transfer);
                v["disc_present"] = json!(d.test_unit_ready().is_ok());
            }
            Err(e) => v["error"] = json!(format!("{e:#}")),
        }
        list.push(v);
    }
    let out = json!({"drives": list});
    emit(json_mode, &out, || {
        if list.is_empty() {
            println!("no optical drives found");
        }
        for v in &list {
            println!(
                "{}  {} {} {}  offset {:+} ({})  C2:{}  buffer {} KiB  disc:{}",
                v["drive"].as_str().unwrap_or(""),
                v["inquiry"]["vendor"].as_str().unwrap_or("?"),
                v["inquiry"]["product"].as_str().unwrap_or("?"),
                v["inquiry"]["revision"].as_str().unwrap_or(""),
                v["offset"]["samples"].as_i64().unwrap_or(0),
                v["offset"]["source"].as_str().unwrap_or("?"),
                v["capabilities"]["c2_pointers"].as_bool().map(|b| if b { "yes" } else { "no" }).unwrap_or("?"),
                v["capabilities"]["buffer_kib"].as_u64().unwrap_or(0),
                if v["disc_present"].as_bool().unwrap_or(false) { "yes" } else { "no" },
            );
            if let Some(e) = v["error"].as_str() {
                println!("    {e}");
            }
        }
    });
    Ok(0)
}

struct DiscInfo {
    toc: toc::Toc,
    cdtext: toc::CdText,
    mcn: Option<String>,
    isrcs: std::collections::BTreeMap<u8, String>,
}

/// Timestamped status line on stderr (seconds since process start).
fn status(msg: impl AsRef<str>) {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let t = START.get_or_init(Instant::now).elapsed().as_secs_f64();
    eprintln!("[{t:7.1}s] {}", msg.as_ref());
}

/// Run `f`, logging the step and how long it took.
fn step<T>(what: &str, f: impl FnOnce() -> T) -> T {
    status(format!("{what}..."));
    let t0 = Instant::now();
    let r = f();
    status(format!("{what}: done in {:.1}s", t0.elapsed().as_secs_f64()));
    r
}

fn read_disc(d: &scsi::Drive) -> Result<DiscInfo> {
    step("waiting for drive ready (max 30s)", || d.wait_ready(30))?;
    let toc = step("reading TOC", || toc::Toc::read(d))?;
    status(format!("TOC: {} tracks ({} audio), {} session(s)", toc.tracks.len(), toc.audio_tracks().len(), toc.sessions));
    if toc.audio_tracks().is_empty() {
        bail!("disc has no audio tracks");
    }
    let cdtext = step("reading CD-TEXT", || toc::CdText::read(d));
    status(if cdtext.is_empty() { "CD-TEXT: none".to_string() } else { "CD-TEXT: present".to_string() });
    let mcn = step("reading media catalog number", || toc::read_mcn(d));
    Ok(DiscInfo { toc, cdtext, mcn, isrcs: Default::default() })
}

/// Sub-channel ISRC reads make the drive scan Q-subchannel and can take seconds each, so
/// they're opt-in for `info`, limited to the selected tracks for `rip`, and bounded:
/// 20 s total, and the scan stops at the first slow (≥3 s) miss — a disc without ISRCs.
fn read_isrcs(d: &scsi::Drive, di: &mut DiscInfo, tracks: &[u8]) {
    if tracks.is_empty() {
        return;
    }
    status(format!("reading ISRCs for {} track(s) (20s budget)...", tracks.len()));
    let budget = Instant::now();
    for &n in tracks {
        if budget.elapsed().as_secs() >= 20 {
            status("ISRC scan: time budget used up, skipping the rest");
            break;
        }
        let t0 = Instant::now();
        let r = toc::read_isrc(d, n);
        let dt = t0.elapsed().as_secs_f64();
        match r {
            Some(i) => {
                status(format!("  track {n:02}: ISRC {i} ({dt:.1}s)"));
                di.isrcs.insert(n, i);
            }
            None => {
                status(format!("  track {n:02}: no ISRC ({dt:.1}s)"));
                if dt >= 3.0 {
                    status("ISRC scan: slow miss, disc likely has no ISRCs; stopping");
                    break;
                }
            }
        }
    }
}

fn disc_json(di: &DiscInfo) -> Value {
    let (id1, id2) = di.toc.accuraterip_ids();
    let tracks: Vec<Value> = di
        .toc
        .tracks
        .iter()
        .map(|t| {
            json!({
                "number": t.number, "audio": t.audio, "start_lba": t.start, "sectors": t.sectors(),
                "length": t.length_str(), "seconds": (t.sectors() as f64 / 75.0 * 100.0).round() / 100.0,
                "pre_emphasis": t.pre_emphasis, "session": t.session,
                "isrc": di.isrcs.get(&t.number),
                "cdtext_title": di.cdtext.titles.get(&t.number), "cdtext_performer": di.cdtext.performers.get(&t.number),
            })
        })
        .collect();
    let total: i64 = di.toc.audio_tracks().iter().map(|t| t.sectors()).sum();
    json!({
        "audio_track_count": di.toc.audio_tracks().len(),
        "total_length": toc::msf_len(total),
        "leadout_lba": di.toc.leadout,
        "sessions": di.toc.sessions,
        "hidden_track_one_audio_sectors": di.toc.htoa_sectors(),
        "ids": {
            "musicbrainz": di.toc.musicbrainz_id(),
            "cddb": format!("{:08x}", di.toc.cddb_id()),
            "accuraterip": format!("{:03}-{id1:08x}-{id2:08x}-{:08x}", di.toc.audio_tracks().len(), di.toc.cddb_id()),
        },
        "mcn": di.mcn,
        "cdtext": if di.cdtext.is_empty() { Value::Null } else { serde_json::to_value(&di.cdtext).unwrap() },
        "tracks": tracks,
    })
}

fn cmd_info(letter: Option<char>, json_mode: bool, isrc: bool, ar: bool) -> Result<i32> {
    let d = scsi::open_auto(letter)?;
    let mut di = read_disc(&d)?;
    if isrc {
        let nums: Vec<u8> = di.toc.audio_tracks().iter().map(|t| t.number).collect();
        read_isrcs(&d, &mut di, &nums);
    }
    let mut v = disc_json(&di);
    v["drive"] = json!(format!("{}:", d.letter));
    if ar {
        let db = accuraterip::fetch(&di.toc.accuraterip_url());
        v["accuraterip"] = accuraterip::db_summary(&db);
        if let accuraterip::ArDb::Found(r) = &db {
            v["accuraterip"]["max_confidence_per_track"] = json!(
                (0..di.toc.audio_tracks().len())
                    .map(|i| r.iter().filter_map(|x| x.tracks.get(i)).map(|e| e.confidence).max().unwrap_or(0))
                    .collect::<Vec<_>>()
            );
        }
    }
    emit(json_mode, &v, || {
        println!(
            "Drive {}:  {} audio tracks, {}   MusicBrainz {}  CDDB {}",
            d.letter,
            v["audio_track_count"],
            v["total_length"].as_str().unwrap(),
            v["ids"]["musicbrainz"].as_str().unwrap(),
            v["ids"]["cddb"].as_str().unwrap()
        );
        if let Some(t) = &di.cdtext.album_title {
            println!("CD-TEXT: {} — {}", di.cdtext.album_performer.clone().unwrap_or_default(), t);
        }
        for t in &di.toc.tracks {
            println!(
                "  {:02}  {:>9}  lba {:>6}  {}{}{}{}",
                t.number,
                t.length_str(),
                t.start,
                if t.audio { "" } else { "[data] " },
                if t.pre_emphasis { "[pre-emphasis] " } else { "" },
                di.isrcs.get(&t.number).map(|i| format!("ISRC {i} ")).unwrap_or_default(),
                di.cdtext.titles.get(&t.number).cloned().unwrap_or_default()
            );
        }
        if ar {
            println!("AccurateRip: {}", v["accuraterip"]);
        }
    });
    Ok(0)
}

fn parse_track_sel(s: &str, max: usize) -> Result<Vec<usize>> {
    let mut out = vec![];
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a.trim().parse::<usize>()?, b.trim().parse::<usize>()?),
            None => {
                let n = part.parse::<usize>()?;
                (n, n)
            }
        };
        if a == 0 || b > max || a > b {
            bail!("track selection {part} out of range 1-{max}");
        }
        out.extend(a..=b);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn default_out() -> PathBuf {
    if let Some(p) = std::env::var_os("CDRIP_OUT") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join("Music").join("CD Rips")
}

struct Progress {
    tty: bool,
    last_pct: i64,
    label: String,
}
impl Progress {
    fn update(&mut self, label: &str, done: i64, total: i64) {
        let pct = if total > 0 { done * 100 / total } else { 100 };
        if self.tty {
            eprint!("\r  {label:<34} {pct:>3}%   ");
            let _ = std::io::stderr().flush();
        } else if label != self.label || pct / 25 != self.last_pct / 25 {
            status(format!("  {label} {pct}%"));
        }
        self.last_pct = pct;
        self.label = label.to_string();
    }
    fn done(&mut self) {
        if self.tty {
            eprint!("\r{:60}\r", "");
        }
        self.label.clear();
        self.last_pct = -1;
    }
}

fn cmd_rip(letter: Option<char>, json_mode: bool, a: RipArgs) -> Result<i32> {
    let t_start = Instant::now();
    let d = scsi::open_auto(letter)?;
    let inq = d.inquiry()?;
    let caps = d.capabilities().ok();
    status(format!(
        "drive {}: {} {} {} (C2 {}, buffer {} KiB, max transfer {} bytes)",
        d.letter,
        inq.vendor,
        inq.product,
        inq.revision,
        caps.as_ref().map(|c| if c.c2_pointers { "yes" } else { "no" }).unwrap_or("?"),
        caps.as_ref().map(|c| c.buffer_kib).unwrap_or(0),
        d.max_transfer
    ));
    let mut di = read_disc(&d)?;
    let selected = match &a.tracks {
        Some(s) => parse_track_sel(s, di.toc.audio_tracks().len())?,
        None => (1..=di.toc.audio_tracks().len()).collect(),
    };
    let sel_nums: Vec<u8> = selected.iter().map(|&n| di.toc.audio_tracks()[n - 1].number).collect();
    read_isrcs(&d, &mut di, &sel_nums);
    let toc = &di.toc;
    let audio: Vec<&toc::Track> = toc.audio_tracks();
    let n_audio = audio.len();

    // ---- metadata
    let mut m = match &a.meta {
        Some(p) => meta::load(p)?,
        None => meta::Meta::default(),
    };
    if a.artist.is_some() {
        m.artist = a.artist.clone();
    }
    if a.album.is_some() {
        m.album = a.album.clone();
    }
    if a.year.is_some() {
        m.year = a.year;
    }
    if a.genre.is_some() {
        m.genre = a.genre.clone();
    }
    for t in &a.titles {
        let (n, title) = t.split_once('=').context("--title must look like N=Title")?;
        let n: usize = n.trim().parse().context("--title N must be a number")?;
        if n == 0 || n > n_audio {
            bail!("--title {n} out of range (disc has {n_audio} audio tracks)");
        }
        while m.tracks.len() < n_audio {
            m.tracks.push(meta::TrackMeta::Title(String::new()));
        }
        m.tracks[n - 1] = meta::TrackMeta::Title(title.trim().to_string());
    }
    let mut warnings: Vec<String> = vec![];
    if !m.tracks.is_empty() && m.tracks.len() != n_audio {
        let msg = format!("metadata lists {} tracks but the disc has {n_audio} audio tracks", m.tracks.len());
        if !a.force {
            bail!("{msg} (wrong disc? use --force to proceed)");
        }
        warnings.push(msg);
    }
    let mut len_mismatch = 0;
    for (i, t) in m.tracks.iter().enumerate().take(n_audio) {
        if let Some(secs) = t.length_secs() {
            let disc_secs = audio[i].sectors() / 75;
            if (secs - disc_secs).abs() > 3 {
                len_mismatch += 1;
                warnings.push(format!(
                    "track {}: case says {}:{:02}, disc says {}",
                    i + 1,
                    secs / 60,
                    secs % 60,
                    audio[i].length_str()
                ));
            }
        }
    }
    let with_len = m.tracks.iter().filter(|t| t.length_secs().is_some()).count();
    if with_len > 0 && len_mismatch * 2 > with_len && !a.force {
        bail!("most track lengths disagree with the disc ({}) — wrong disc? use --force", warnings.join("; "));
    }

    let artist = m.artist.clone().or(di.cdtext.album_performer.clone()).unwrap_or_else(|| "Unknown Artist".into());
    let album = m.album.clone().or(di.cdtext.album_title.clone()).unwrap_or_else(|| format!("Unknown Album {}", toc.musicbrainz_id()));
    let title_of = |i: usize| -> String {
        let n = audio[i].number;
        m.tracks
            .get(i)
            .map(|t| t.title().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| di.cdtext.titles.get(&n).cloned())
            .unwrap_or_else(|| format!("Track {:02}", i + 1))
    };

    let cover_path = a.cover.clone().or(m.cover.as_ref().map(PathBuf::from));
    let cover = match &cover_path {
        Some(p) => {
            let b = std::fs::read(p).with_context(|| format!("reading cover {}", p.display()))?;
            Some((output::image_mime(&b).to_string(), b))
        }
        None => None,
    };

    let formats: Vec<String> = a.formats.iter().map(|f| f.trim().to_lowercase()).filter(|f| !f.is_empty()).collect();
    for f in &formats {
        if f != "wav" && f != "mp3" {
            bail!("unknown format {f} (supported: wav, mp3)");
        }
    }
    if formats.iter().any(|f| f == "mp3") {
        output::bitrate(a.bitrate)?;
    }

    let mut album_dir = a.out.clone().unwrap_or_else(default_out);
    if !a.flat {
        album_dir = album_dir.join(output::sanitize(&artist)).join(output::sanitize(&match m.year {
            Some(y) => format!("{album} ({y})"),
            None => album.clone(),
        }));
        if let (Some(dn), Some(dt)) = (m.disc, m.discs) {
            if dt > 1 {
                album_dir = album_dir.join(format!("Disc {dn}"));
            }
        }
    }
    let file_stem = |i: usize| format!("{:02} - {}", i + 1, output::sanitize(&title_of(i)));

    // ---- offset, C2, AccurateRip
    let off = offsets::resolve(&inq.vendor, &inq.product, a.offset);
    if off.source == "unknown" {
        warnings.push(format!(
            "read offset for {} {} unknown — using 0; AccurateRip results will reveal the real one",
            inq.vendor, inq.product
        ));
    }
    let c2 = !a.no_c2
        && caps.as_ref().map(|c| c.c2_pointers).unwrap_or(false)
        && step("probing C2 error pointer reads", || ripper::probe_c2(&d, audio[0].start));
    let ar_url = toc.accuraterip_url();
    let db = if a.no_accuraterip {
        accuraterip::ArDb::Error("disabled".into())
    } else {
        step(&format!("querying AccurateRip ({ar_url}, 15s timeout)"), || accuraterip::fetch(&ar_url))
    };
    let db_r = accuraterip::responses(&db);
    for t in &audio {
        if t.pre_emphasis {
            warnings.push(format!("track {} has pre-emphasis; audio is stored as on disc (not de-emphasized)", t.number));
        }
    }

    let plan = json!({
        "drive": format!("{}:", d.letter), "drive_model": format!("{} {}", inq.vendor, inq.product),
        "offset": off, "c2": c2, "accuraterip": accuraterip::db_summary(&db),
        "album_dir": album_dir, "artist": artist, "album": album, "year": m.year, "genre": m.genre,
        "formats": formats, "mp3_bitrate": a.bitrate,
        "tracks": selected.iter().map(|&n| json!({"n": n, "title": title_of(n-1), "length": audio[n-1].length_str(), "file": file_stem(n-1)})).collect::<Vec<_>>(),
        "warnings": warnings,
    });
    if a.dry_run {
        emit(json_mode, &plan, || println!("{}", serde_json::to_string_pretty(&plan).unwrap()));
        return Ok(0);
    }

    for w in &warnings {
        eprintln!("warning: {w}");
    }
    eprintln!(
        "{artist} — {album}: {} tracks → {}\nOffset {:+} ({}), C2 {}, AccurateRip: {}",
        selected.len(),
        album_dir.display(),
        off.samples,
        off.source,
        if c2 { "on" } else { "off" },
        match &db {
            accuraterip::ArDb::Found(r) => format!("in database ({} entries)", r.len()),
            accuraterip::ArDb::NotFound => "disc not in database — full secure read".into(),
            accuraterip::ArDb::Error(e) => format!("unavailable ({e}) — full secure read"),
        }
    );

    if let Some(x) = a.speed {
        let _ = d.set_speed((x * 1764 / 10).min(0xFFFF) as u16);
    } else {
        let _ = d.set_speed(0xFFFF);
    }

    std::fs::create_dir_all(&album_dir)?;
    let (wav_dir, mp3_dir) = if a.flat { (album_dir.clone(), album_dir.clone()) } else { (album_dir.join("wav"), album_dir.join("mp3")) };
    if formats.iter().any(|f| f == "wav") {
        std::fs::create_dir_all(&wav_dir)?;
    }
    if formats.iter().any(|f| f == "mp3") {
        std::fs::create_dir_all(&mp3_dir)?;
    }
    if let (Some((mime, bytes)), Some(_)) = (&cover, &cover_path) {
        let ext = match mime.as_str() {
            "image/png" => "png",
            "image/webp" => "webp",
            _ => "jpg",
        };
        std::fs::write(album_dir.join(format!("cover.{ext}")), bytes)?;
    }

    let mut health = health::Health::new(a.on_trouble, c2);
    let opts = ripper::RipOptions {
        offset: off.samples,
        paranoid: a.paranoid,
        burst: a.burst,
        max_retries: a.max_retries,
        min_agree: a.min_agree.max(2),
        flush_sectors: caps.as_ref().map(|c| (c.buffer_kib as i64 * 1024 * 3 / 2) / 2352).unwrap_or(0).max(1000),
    };

    let mut prog = Progress { tty: std::io::stderr().is_terminal(), last_pct: -1, label: String::new() };
    let mut results = vec![];
    let mut stopped: Option<(health::Trouble, Vec<usize>)> = None;
    for &n in &selected {
        let i = n - 1;
        let t = audio[i];
        let title = title_of(i);
        status(format!(
            "track {n:02}/{n_audio:02}  {}  \"{title}\"  (LBA {}..{}, {} sectors)",
            t.length_str(),
            t.start,
            t.end,
            t.sectors()
        ));
        let mut cb = |label: &str, done: i64, total: i64| prog.update(label, done, total);
        let ta = match ripper::rip_track(&d, toc, t, i, n_audio, db_r, &opts, &mut health, &mut cb) {
            Ok(ta) => ta,
            Err(e) => {
                prog.done();
                match e.downcast::<health::Trouble>() {
                    Ok(trouble) => {
                        let remaining: Vec<usize> = selected.iter().copied().filter(|&x| x >= n).collect();
                        stopped = Some((trouble, remaining));
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        prog.done();
        let tm = m.tracks.get(i);
        let tags = output::Tags {
            title: title.clone(),
            artist: tm.and_then(|x| x.artist()).map(String::from).or(di.cdtext.performers.get(&t.number).cloned()).unwrap_or(artist.clone()),
            album: album.clone(),
            album_artist: artist.clone(),
            track: n as u32,
            total_tracks: n_audio as u32,
            disc: m.disc,
            total_discs: m.discs,
            year: m.year,
            genre: m.genre.clone(),
            composer: tm.and_then(|x| x.composer()).map(String::from),
            isrc: di.isrcs.get(&t.number).cloned(),
            comment: m.comment.clone(),
            cover: cover.clone(),
        };
        let stem = file_stem(i);
        let mut files = vec![];
        if formats.iter().any(|f| f == "wav") {
            let p = wav_dir.join(format!("{stem}.wav"));
            output::write_wav(&p, &ta.pcm, &tags)?;
            files.push(p);
        }
        if formats.iter().any(|f| f == "mp3") {
            prog.update("encode mp3", 0, 1);
            let p = mp3_dir.join(format!("{stem}.mp3"));
            output::write_mp3(&p, &ta.pcm, a.bitrate, &tags)?;
            prog.done();
            files.push(p);
        }
        let s = &ta.stats;
        let ar_txt = match &s.accuraterip {
            Some(v) if v.accurate() => format!("AccurateRip ✓ (confidence {})", v.confidence().unwrap()),
            Some(v) if !v.offset_matches.is_empty() => {
                format!("AccurateRip ✓ at pressing offset {:+} (confidence {})", v.offset_matches[0].0, v.offset_matches[0].1)
            }
            Some(v) if v.db_total > 0 => format!("AccurateRip ✗ (db has {} submissions)", v.db_total),
            _ => "AccurateRip n/a".into(),
        };
        eprintln!(
            "  {}  CRC {}  {}{}{}",
            ar_txt,
            s.copy_crc,
            s.method,
            if s.suspect_sectors > 0 {
                format!(", {} suspect sectors / {} retry rounds", s.suspect_sectors, s.retry_rounds)
            } else {
                String::new()
            },
            if s.unresolved_lbas.is_empty() { String::new() } else { format!(", {} UNRESOLVED", s.unresolved_lbas.len()) }
        );
        results.push(json!({"track": n, "title": title, "files": files, "stats": s}));
    }

    // ---- verdict
    let all_ar = results.iter().all(|r| r["stats"]["accuraterip"]["v1_confidence"].is_u64() || r["stats"]["accuraterip"]["v2_confidence"].is_u64());
    let ar_offset_ok = results.iter().all(|r| {
        r["stats"]["accuraterip"]["v1_confidence"].is_u64()
            || r["stats"]["accuraterip"]["v2_confidence"].is_u64()
            || r["stats"]["accuraterip"]["offset_matches"].as_array().map(|a| !a.is_empty()).unwrap_or(false)
    });
    let all_secure = results.iter().all(|r| r["stats"]["secure"].as_bool().unwrap_or(false));
    let any_unresolved = results.iter().any(|r| r["stats"]["unresolved_lbas"].as_array().map(|a| !a.is_empty()).unwrap_or(false));
    // Drive-offset sanity: if nothing matched at our offset but every track matched at one shift.
    let mut suggestion = Value::Null;
    if !all_ar && ar_offset_ok {
        let shifts: Vec<i64> = results
            .iter()
            .filter_map(|r| r["stats"]["accuraterip"]["offset_matches"][0][0].as_i64())
            .collect();
        if !shifts.is_empty() && shifts.iter().all(|&x| x == shifts[0]) {
            suggestion = json!({
                "shift": shifts[0],
                "note": format!("All tracks match AccurateRip when shifted {:+} samples. Either this disc is a different pressing (rip is still accurate), or the drive offset is wrong — if this happens on several discs, run `cdrip offset --set {}`.", shifts[0], off.samples as i64 + shifts[0])
            });
        }
    }
    let verdict = if stopped.is_some() {
        "stopped_disc_trouble"
    } else if all_ar {
        "accurate"
    } else if ar_offset_ok {
        "accurate_with_pressing_offset"
    } else if all_secure && !any_unresolved {
        "secure_unverified"
    } else if !any_unresolved {
        // e.g. --burst with no AccurateRip match: nothing failed, nothing was checked.
        "unverified"
    } else {
        "errors"
    };

    let report = json!({
        "ok": verdict != "errors",
        "verdict": verdict,
        "album_dir": album_dir,
        "elapsed_seconds": t_start.elapsed().as_secs(),
        "drive": {"letter": format!("{}:", d.letter), "inquiry": inq, "capabilities": caps, "max_transfer": d.max_transfer},
        "offset": off,
        "c2": c2,
        "accuraterip_url": ar_url,
        "accuraterip": accuraterip::db_summary(&db),
        "offset_hint": suggestion,
        "disc": disc_json(&di),
        "metadata": {"artist": artist, "album": album, "year": m.year, "genre": m.genre, "disc": m.disc, "discs": m.discs},
        "warnings": warnings,
        "on_trouble": a.on_trouble,
        "alerts": health.alerts,
        "c2_at_end": health.c2_enabled,
        "slowed_to_4x": health.slowed,
        "stopped": stopped.as_ref().map(|(t, remaining)| json!({
            "track": t.track,
            "kind": t.trip.kind,
            "reason": t.trip.message,
            "evidence": t.trip,
            "suggestions": t.suggestions,
            "tracks_not_ripped": remaining,
            "resume_with": format!("--tracks {}", fmt_track_sel(remaining)),
        })),
        "tracks": results,
    });
    // Partial runs get their own log names so re-running a few tracks never overwrites the
    // log of an earlier run in the same folder.
    let log_stem = match &a.tracks {
        Some(_) => format!("rip (tracks {})", fmt_track_sel(&selected)),
        None => "rip".to_string(),
    };
    std::fs::write(album_dir.join(format!("{log_stem}.json")), serde_json::to_string_pretty(&report)?)?;
    std::fs::write(album_dir.join(format!("{log_stem}.log")), human_log(&report))?;

    if a.eject {
        let _ = d.eject(false);
    }
    emit(json_mode, &report, || {
        println!("\n{}", human_log(&report));
    });
    Ok(match verdict {
        "stopped_disc_trouble" => 3,
        "errors" => 2,
        _ => 0,
    })
}

/// [1,2,3,5,7,8] → "1-3,5,7-8"
fn fmt_track_sel(v: &[usize]) -> String {
    let mut out: Vec<String> = vec![];
    let mut i = 0;
    while i < v.len() {
        let mut j = i;
        while j + 1 < v.len() && v[j + 1] == v[j] + 1 {
            j += 1;
        }
        out.push(if i == j { v[i].to_string() } else { format!("{}-{}", v[i], v[j]) });
        i = j + 1;
    }
    out.join(",")
}

fn human_log(r: &Value) -> String {
    let mut s = String::new();
    let p = |s: &mut String, l: String| {
        s.push_str(&l);
        s.push('\n');
    };
    p(&mut s, format!("cdrip {} rip log", env!("CARGO_PKG_VERSION")));
    p(&mut s, format!("{} — {}", r["metadata"]["artist"].as_str().unwrap_or(""), r["metadata"]["album"].as_str().unwrap_or("")));
    p(
        &mut s,
        format!(
            "Drive: {} {} {} ({})",
            r["drive"]["inquiry"]["vendor"].as_str().unwrap_or(""),
            r["drive"]["inquiry"]["product"].as_str().unwrap_or(""),
            r["drive"]["inquiry"]["revision"].as_str().unwrap_or(""),
            r["drive"]["letter"].as_str().unwrap_or("")
        ),
    );
    p(&mut s, format!("Read offset: {:+} ({})   C2 pointers: {}", r["offset"]["samples"].as_i64().unwrap_or(0), r["offset"]["source"].as_str().unwrap_or(""), r["c2"]));
    p(&mut s, format!("Disc IDs: MusicBrainz {}  CDDB {}  AccurateRip {}", r["disc"]["ids"]["musicbrainz"].as_str().unwrap_or(""), r["disc"]["ids"]["cddb"].as_str().unwrap_or(""), r["disc"]["ids"]["accuraterip"].as_str().unwrap_or("")));
    p(&mut s, format!("AccurateRip database: {}", r["accuraterip"]));
    for w in r["warnings"].as_array().into_iter().flatten() {
        p(&mut s, format!("WARNING: {}", w.as_str().unwrap_or("")));
    }
    p(&mut s, String::new());
    p(&mut s, "Trk  Copy CRC  Test CRC  AR v1     AR v2     Conf  Method               Suspect  Unresolved  Title".into());
    for t in r["tracks"].as_array().into_iter().flatten() {
        let st = &t["stats"];
        let ar = &st["accuraterip"];
        let conf = ar["v1_confidence"]
            .as_u64()
            .max(ar["v2_confidence"].as_u64())
            .map(|c| c.to_string())
            .or_else(|| ar["offset_matches"][0][1].as_u64().map(|c| format!("{c}*")))
            .unwrap_or_else(|| if ar.is_null() { "-".into() } else { "0".into() });
        p(
            &mut s,
            format!(
                "{:>3}  {}  {:8}  {:08x}  {:08x}  {:>4}  {:<20} {:>7}  {:>10}  {}",
                t["track"],
                st["copy_crc"].as_str().unwrap_or(""),
                st["test_crc"].as_str().unwrap_or("-"),
                ar["v1"].as_u64().unwrap_or(0),
                ar["v2"].as_u64().unwrap_or(0),
                conf,
                st["method"].as_str().unwrap_or(""),
                st["suspect_sectors"],
                st["unresolved_lbas"].as_array().map(|a| a.len()).unwrap_or(0),
                t["title"].as_str().unwrap_or("")
            ),
        );
    }
    if !r["offset_hint"].is_null() {
        p(&mut s, format!("\n* {}", r["offset_hint"]["note"].as_str().unwrap_or("")));
    }
    let alerts = r["alerts"].as_array().cloned().unwrap_or_default();
    if !alerts.is_empty() {
        p(&mut s, String::new());
        for al in alerts {
            p(
                &mut s,
                format!(
                    "ALERT track {}: {} → {}",
                    al["track"],
                    al["message"].as_str().unwrap_or(""),
                    al["action"].as_str().unwrap_or("")
                ),
            );
        }
    }
    if !r["stopped"].is_null() {
        let st = &r["stopped"];
        p(&mut s, format!("\nSTOPPED on track {}: {}", st["track"], st["reason"].as_str().unwrap_or("")));
        p(&mut s, format!("Not ripped yet: {}", st["resume_with"].as_str().unwrap_or("")));
        for sug in st["suggestions"].as_array().into_iter().flatten() {
            p(&mut s, format!("  - {}", sug.as_str().unwrap_or("")));
        }
    }
    p(&mut s, format!("\nVerdict: {}   ({} s)", r["verdict"].as_str().unwrap_or(""), r["elapsed_seconds"]));
    p(&mut s, format!("Output: {}", r["album_dir"].as_str().unwrap_or("")));
    s
}
