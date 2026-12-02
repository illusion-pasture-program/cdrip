# cdrip — agent instructions

Rust CLI audio-CD ripper (Windows, raw MMC commands over SCSI pass-through). Binary:
`cdrip` (installed with `cargo install --path .`), or `target\release\cdrip.exe`.

Start with `cdrip drives --json` to see the drive letter, model, read offset and whether it
supports C2 error pointers. Pass `--drive <letter>` when there is more than one drive.

About the read offset: when a disc matches AccurateRip only at a sample shift ("AccurateRip ✓
at pressing offset"), that is a different pressing of the disc, and the rip is a genuine
match. Don't "fix" the drive offset based on one disc. Check it against several mainstream
discs that match at shift 0, or pin a known value with `cdrip offset --set N`.

## The workflow: "here's a photo of the CD case, rip it"

1. **Read the disc first:** `cdrip info --json`. This gives `audio_track_count`, each
   track's `length`, any CD-TEXT, ISRCs and the disc IDs.
2. **Read the photo:** get the artist, album, year and track titles, plus track lengths
   if the case prints them.
3. **Cross-check:** the number of tracks on the case must equal `audio_track_count`. If the
   case prints lengths, compare them with the `length` values from `info`.
   - If they don't line up, stop and tell the user. Bonus tracks, hidden tracks and
     multi-disc sets are the usual causes.
   - `cdrip lookup --json` (MusicBrainz) is optional. Use it to confirm spellings, the
     year, or which disc of a set this is. The photo and the user's words win over
     MusicBrainz.
4. **Write the metadata JSON** to a file:
   ```json
   {"artist": "...", "album": "...", "year": 1999, "genre": "...",
    "tracks": [{"title": "...", "length": "3:45"}, "Title without length", ...]}
   ```
   - Include `length` whenever the case shows it. `rip` then refuses to run if most
     lengths disagree with the disc (wrong disc).
   - Multi-disc sets: add `"disc": 1, "discs": 2`.
   - Per-track `"artist"` is for compilations.
5. **Dry run:** `cdrip rip --meta <file> --dry-run --json`. Show the user the planned
   folder and titles if anything is uncertain.
6. **Rip:** `cdrip rip --meta <file> --json`. Run it in the background. A full disc takes
   about 3–6 minutes when AccurateRip matches, and longer if the disc is scratched.
   Progress goes to stderr and the final JSON report goes to stdout.
7. **Report:** read `verdict` from the JSON:
   - `accurate`: every track matched AccurateRip.
   - `accurate_with_pressing_offset`: matched AccurateRip at a sample shift. The disc is a
     different pressing, and the rip is still accurate.
   - `secure_unverified`: the disc isn't in AccurateRip, but the re-reads all agreed.
   - `errors`: some sectors stayed unresolved. Check `tracks[].stats.unresolved_lbas`.
     Suggest cleaning the disc and re-ripping just those tracks with `--tracks N --paranoid`.

   Exit code 0 means OK, 2 means the rip finished with errors, 1 means a failure, and
   3 means **stopped: disc trouble** (see below).

## Discs where the label lists songs and the disc has more tracks (`cdrip songs`)

Musicals and accompaniment discs split each song into rehearsal-point tracks. One example
had 54 tracks for 12 songs, plus an unlisted instrumental interlude. Song numbers the user
gives may then be **song numbers from the label**, not track numbers. Never map them by
guessing from order. Run:

```
cdrip songs --songs-file songs.txt --lyrics --write-meta meta.json --artist ... --album ... --year ...
```

- `songs.txt` holds the label's song titles, one per line, in label order.
- `cdrip songs` reads the disc fast and finds song breaks: at least 1 s below −65 dBFS
  within 3 s either side of a track boundary. This catches songs that fade in before their
  index.
- With `--lyrics`, it transcribes the guide vocals using local faster-whisper `small.en`.
  It works out which channel has them, uses only the local cache and never downloads.
  Expect about 5 minutes for a 33-minute disc.
- It then aligns the titles in order and leaves unlisted groups unassigned. These get
  named Prelude, Interlude or Play-off (instrumental).
- Each title in the output is marked `[title heard in lyrics]` or
  `[placed by order between confirmed songs]`.
- Exit code 2, `uncertain`, `?? could also be group(s)` or any `NOTE` means the mapping is
  ambiguous. Tell the user and don't guess.
- `--from-dir <folder>` runs the same analysis on an already-ripped album folder of
  `NN - *.wav` files, with no disc needed.
- After that, run `cdrip rip --meta meta.json`.

## When the disc reads badly (exit code 3)

A disc-health monitor watches every sequential pass over a rolling window of 600 sectors
(about 8 s of audio). It trips on any of these:
- `c2_flood`: more than 25% of sectors are flagged C2.
- `read_errors`: more than 2% of sectors are unreadable.
- `slow_reads`: the drive is reading slower than 1x.
- `mass_suspects`: more than 5% of a track disagrees between passes.
- `retries_stalled`: 3 re-read rounds in a row have settled nothing.

What happens next depends on `--on-trouble`:
- **`stop`** (default): ripping stops immediately. Exit code 3. Finished tracks are kept.
  `rip.json` → `stopped` holds `reason`, `evidence`, `suggestions` and `resume_with`
  (for example `--tracks 5-13`). Tell the user what happened in plain words, then offer
  the suggestions.
- **`adapt`**: cdrip changes strategy once per problem and prints `ALERT [...] → <action>`.
  C2 flood: C2 is turned off for the rest of the disc. Errors or slow reads: the drive
  drops to 4x. The track restarts after either change. If the same problem comes back,
  cdrip stops.
- **`continue`**: cdrip logs the alert and keeps going.

All alerts also go to `rip.json` → `alerts` and to the end of `rip.log`. When you run a rip
in the background, a stop makes the process exit, and that exit is what brings control back
to you. Don't poll the output.

A C2 flood is not proof that a disc is dirty. Some drives flag nearly every sector on some
discs and slow to a crawl with C2 on, then read the same disc cleanly at full speed with
`--no-c2`. Try `--no-c2` before blaming the disc.

Partial runs (`--tracks ...`) write `rip (tracks X).log` and `.json`, so re-ripping a few
tracks never overwrites an earlier run's log.

## Notes

- Only pass the cover photo as `--cover` if the user asks. A phone photo of a case
  usually makes poor album art.
- Default output: `%USERPROFILE%\Music\CD Rips\<Artist>\<Album (Year)>\{wav,mp3}\`, plus
  `rip.log`, `rip.json` and the cover if one was given. Change it with `--out` or `CDRIP_OUT`.
- Defaults: WAV and 192 kbps CBR MP3. Change with `--formats wav` / `--formats mp3` and
  `--bitrate 320`.
- `--eject` ejects the disc when the rip is done.
- Machine-specific notes (your drive, your delivery conventions) go in `CLAUDE.local.md`,
  which is git-ignored.

## Code map

- `src/lib.rs` exposes every module as the `cdrip` library; `src/main.rs` is the CLI on top.
  Other tools can depend on it with `cdrip = { path = "..." }`.
- `src/scsi.rs`: SPTI and the MMC commands (INQUIRY, MODE SENSE 2Ah, READ TOC, READ CD + C2,
  READ SUB-CHANNEL, SET CD SPEED, START STOP UNIT).
- `src/toc.rs`: TOC/sessions, AccurateRip/CDDB/MusicBrainz IDs (ported from whipper's
  table.py), CD-TEXT, MCN and ISRC.
- `src/accuraterip.rs`: v1/v2 checksums (whipper's accuraterip-checksum.c), database parsing,
  and an O(N) sliding-window v1 search over pressing offsets.
- `src/ripper.rs`: the secure read engine (pass 1 → AccurateRip short-circuit → pass 2 with
  cache flush → re-read voting on suspect sectors).
- `src/health.rs`: the disc-health monitor and the stop/adapt/continue policy.
- `src/songs.rs` + `tools/lyrics_helper.py`: song-break detection, the local Whisper
  transcription helper (embedded in the binary), and title alignment.
- `src/offsets.rs`: drive offset lookup (AccurateRip table cached in `%LOCALAPPDATA%\cdrip`),
  plus offsets pinned with `cdrip offset --set`.
- `src/output.rs`: WAV (RIFF INFO + ID3 chunk), MP3 (LAME q2, CBR, gapless Info tag), ID3v2.3.
- `src/meta.rs`, `src/musicbrainz.rs`: the metadata JSON and the MusicBrainz lookup.
- Tests: `cargo test --release`. They cover the libdiscid MusicBrainz vector, the AR
  checksum bounds, sliding-search agreement with direct computation, the health monitor,
  song alignment, and WAV round-trip.
