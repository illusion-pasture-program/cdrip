"""cdrip lyrics helper: transcribe guide vocals for `cdrip songs --lyrics`.

Embedded in the cdrip binary and written to %LOCALAPPDATA%\\cdrip at run time.

usage: python lyrics_helper.py <job.json>
job.json: {"model": "small.en", "groups": [{"id": 0, "files": ["...16k stereo wav", ...]}, ...]}
stdout (one JSON object): {"channel": "L"|"R"|"mix", "model": "...", "groups": [{"id": 0, "text": "..."}]}

Uses only a locally cached faster-whisper model (local_files_only=True) and never downloads.
Split-track discs put guide vocals on one channel, so the channel is chosen by transcribing
a sample of the longest group on L, R and the mix, and keeping the one with the most words.
"""
import json
import sys
import wave

import numpy as np


def load(files):
    parts = []
    for f in files:
        with wave.open(f, "rb") as w:
            x = np.frombuffer(w.readframes(w.getnframes()), dtype="<i2").reshape(-1, 2)
        parts.append(x.astype(np.float32) / 32768.0)
    return np.concatenate(parts) if parts else np.zeros((0, 2), np.float32)


def pick(x, ch):
    if ch == "L":
        return x[:, 0].copy()
    if ch == "R":
        return x[:, 1].copy()
    return x.mean(axis=1)


def main():
    job = json.load(open(sys.argv[1], encoding="utf-8"))
    from faster_whisper import WhisperModel

    model_name = job.get("model", "small.en")
    try:
        model = WhisperModel(model_name, device="cpu", compute_type="int8", local_files_only=True)
    except Exception as e:  # not cached: say so, don't download
        print(json.dumps({"error": f"faster-whisper model '{model_name}' is not available locally: {e}"}))
        return

    def transcribe(audio):
        segs, _ = model.transcribe(audio, language="en", vad_filter=False, beam_size=5,
                                   condition_on_previous_text=False)
        return " ".join(s.text.strip() for s in segs)

    groups = job["groups"]
    audio = {g["id"]: load(g["files"]) for g in groups}
    longest = max(groups, key=lambda g: len(audio[g["id"]]))
    sample = audio[longest["id"]][: 16000 * 60]
    scores = {}
    for ch in ("L", "R", "mix"):
        t = transcribe(pick(sample, ch)) if len(sample) else ""
        # Whisper hallucinates "Thank you." on music-only input: don't count it.
        words = [w for w in t.replace("Thank you.", "").split() if w.strip(".,!?")]
        scores[ch] = len(words)
    channel = max(scores, key=scores.get)

    out = []
    for g in groups:
        x = audio[g["id"]]
        text = transcribe(pick(x, channel)) if len(x) >= 16000 else ""
        out.append({"id": g["id"], "text": text})
    print(json.dumps({"channel": channel, "channel_word_counts": scores, "model": model_name, "groups": out}))


if __name__ == "__main__":
    main()
