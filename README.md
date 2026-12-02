# cdrip

An audio-CD ripper written in Rust, built for accuracy and for being driven by scripts or an AI agent.

The intended workflow: hand an agent (for example Claude Code, which reads the included
[`CLAUDE.md`](CLAUDE.md)) a photo of a CD case and say which tracks you want. The agent reads
the disc with `cdrip info --json`, checks the case against the disc's track count and lengths,
writes a small metadata file, and runs `cdrip rip`. Every command speaks JSON, refuses to
continue when the metadata doesn't match the disc, and stops with a plain-language reason when
the disc reads badly. It works just as well typed by hand.

**Status:** Windows only (drive access uses Windows SCSI pass-through). It has been used on
one drive so far, an LG GP65NB60 (USB), so reports from other drives are welcome.

- **Raw drive access.** cdrip sends MMC commands straight to the drive through Windows SCSI
  pass-through (READ CD with C2 error pointers, READ TOC, READ SUB-CHANNEL). It doesn't
  use the OS's audio-CD layer. Admin rights aren't required.
- **Read-offset correction.** The drive's offset comes from AccurateRip's drive table,
  matched on the model the drive itself reports. You can pin your own offset or pass
  `--offset`.
- **Secure reading:**
  1. Pass 1 reads each track. If AccurateRip confirms it, cdrip moves on to the next track.
  2. Otherwise pass 2 clears the drive's cache and re-reads every sector. A sector becomes
     a suspect if the two passes disagree, the drive flagged a C2 error, or the read failed.
  3. cdrip re-reads suspect sectors (clearing the cache each time) until one exact version
     shows up in 3 clean reads.
  4. Any sector that never settles is reported by LBA.
- **AccurateRip v1 and v2 verification.** cdrip also searches nearby sample shifts, so a rip
  of a different pressing is still recognised as accurate.
- **Disc IDs:** MusicBrainz, CDDB and AccurateRip. It also reads CD-TEXT, the catalog number
  (MCN) and per-track ISRCs. You can look the disc up on MusicBrainz with `cdrip lookup`.
- **Output:**
  - WAV with RIFF INFO and ID3 tags.
  - 192 kbps CBR MP3, encoded with LAME at `-q 2` and carrying a gapless Info tag.
  - `rip.log` (EAC-style) and `rip.json` (a full machine-readable report).
- **JSON everywhere.** Pass `--json` to any command for JSON on stdout. Progress goes to stderr.

## Commands

```
cdrip drives                 # drives, model, offset, C2 support, disc present
cdrip info [--ar]            # TOC, lengths, IDs, CD-TEXT, ISRCs (and AccurateRip status)
cdrip lookup                 # MusicBrainz candidates, already in --meta format
cdrip rip --meta album.json  # rip + verify + write files
cdrip rip --artist A --album B --year 1999 --title "1=First" --title "2=Second"
cdrip songs --songs-file songs.txt --lyrics --write-meta meta.json
                             # map a label's song list onto rehearsal-point tracks
cdrip offset [--set N]       # show or pin the drive's read offset
cdrip eject | load
```

Useful `rip` flags:

| Flag | What it does |
|---|---|
| `--tracks 2,5-7` | Rip only these tracks |
| `--formats wav` | Choose output formats (default: `wav,mp3`) |
| `--bitrate 320` | MP3 bitrate in kbps (default: 192) |
| `--paranoid` | Always do the full two-pass secure read |
| `--burst` | One pass only |
| `--speed 8` | Read speed, as a multiple of 1x |
| `--out DIR` | Output folder |
| `--cover front.jpg` | Embed this image and save it next to the files |
| `--dry-run` | Show the plan without reading audio |
| `--force` | Skip the track count and length checks |
| `--eject` | Eject the disc when done |
| `--on-trouble stop\|adapt\|continue` | What to do when the disc reads badly. Default `stop`: exit code 3 with a plain-language reason and a resume command |
| `--no-c2` | Don't use the drive's C2 error reporting (use when it floods with false alarms) |

Exit codes: `0` OK, `1` failure, `2` finished with unresolved sectors, `3` stopped because
the disc is reading badly (finished tracks are kept; `rip.json` says why and how to resume).

Metadata JSON:

```json
{
  "artist": "Album Artist", "album": "Album", "year": 1999, "genre": "Rock",
  "disc": 1, "discs": 1,
  "tracks": ["Title", {"title": "Title", "artist": "Guest", "length": "3:45"}]
}
```

`rip` refuses to run when the number of tracks or most of the lengths disagree with the
disc. That check catches the wrong CD being in the drive.

Output layout: `<out>/<Artist>/<Album (Year)>/wav/NN - Title.wav`, `.../mp3/NN - Title.mp3`,
plus `rip.log` and `rip.json`. The default `<out>` is `%USERPROFILE%\Music\CD Rips`, or the
`CDRIP_OUT` environment variable if set.

## Song mapping (`cdrip songs`)

Musicals and accompaniment discs often split each song into many rehearsal-point tracks,
while the label lists only the songs. `cdrip songs` works out which tracks belong to which
song in three steps:

1. **Song breaks.** It looks for at least 1 s of silence within 3 s either side of each
   track boundary, which also catches songs that fade in before their index.
2. **Lyrics (`--lyrics`).** It transcribes the guide-vocal channel with a locally cached
   faster-whisper model.
3. **Title alignment.** It lines up the label's titles in order. Unlisted instrumental
   pieces are left out, and any ambiguous placement is flagged rather than guessed.

`--write-meta` produces a file ready for `cdrip rip --meta`. `--from-dir` runs the same
analysis on an already-ripped folder of `NN - *.wav` files.

`--lyrics` is optional and is the only part of cdrip that needs Python: it runs a small
helper script (embedded in the binary) with `faster-whisper` and a model already in the
local Hugging Face cache. Nothing is downloaded. The default model is `small.en`; change it
with `--whisper-model`.

## Disc-health monitor

Every read pass is watched over a rolling window of about 8 seconds of audio. A flood of C2
errors, unreadable sectors, reads slower than 1x, passes that disagree, or re-reads that
stop converging all trip it. `--on-trouble stop` (the default) ends the rip with exit code 3,
keeps the finished tracks, and writes the reason, the evidence and a resume command to
`rip.json`. `--on-trouble adapt` turns C2 off or slows the drive to 4x once and announces it;
`continue` only logs the alert.

## Build

```
cargo build --release
cargo test --release
cargo install --path .
```

Building needs the MSVC toolchain, because libmp3lame is compiled from source by the
`mp3lame-encoder` crate.

cdrip is also a library crate (`src/lib.rs`), so other tools can reuse its drive access,
AccurateRip code and WAV/MP3 writers.

## Credits

- The AccurateRip disc IDs, the CDDB and MusicBrainz disc-ID calculations, and the
  AccurateRip v1/v2 checksums are ported from [whipper](https://github.com/whipper-team/whipper)
  (`table.py` and `accuraterip-checksum.c`), which is GPL-3.0.
- Drive read offsets come from the [AccurateRip](http://www.accuraterip.com/) drive offset
  table, and rips are verified against the AccurateRip database, run by Illustrate
  (dBpoweramp). cdrip only reads from it and never submits results.
- Disc lookups use [MusicBrainz](https://musicbrainz.org/).
- MP3 encoding is [LAME](https://lame.sourceforge.io/), through the `mp3lame-encoder` crate.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
