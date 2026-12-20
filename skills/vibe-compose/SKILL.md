---
name: vibe-compose
description: Collaborative music composition loop in Intendant — listen directly to recorded audio/MIDI takes from the dashboard composer, sketch musical ideas (MIDI, synth, piano-roll/score), render playable audio back into the chat transcript via `intendant ctl session note --audio`, or play live to a connected hardware MIDI instrument (e.g. a Roland LX708).
---

# Vibe-Composing in Intendant

Use this workflow when collaborating on music, harmony, phrasing, melodies, arrangements, or instrument takes.

## 1. Listening to the User's Takes

When the user records from the dashboard composer (or drops audio/MIDI files):
- **Native audio input** is sent directly to audio-capable models (Gemini, OpenAI/Astra, ACP audio). Listen for harmony, voicings, rubato, phrasing, accents, dynamics, and timbre — not just pitch names.
- Every attachment also carries its absolute path (`[attachment stored: ...]`). If your harness didn't inline the audio bytes (or if a companion `.mid` take was captured alongside `.wav`), read the audio file directly with your audio-capable file reader or inspect the `.mid` events.

## 2. Posting Playable Audio Back into Chat

Whenever you render an audio mockup (`.wav`, `.mp3`, `.ogg`, `.flac`, `.m4a`) — and optionally a piano-roll or score PNG — post it directly into the session transcript so the user gets an inline audio player right in the conversation:

```bash
intendant ctl session note \
  --audio /tmp/idea_1.wav \
  --image /tmp/idea_1_roll.png \
  "Idea 1: F-minor reharmonization with syncopated LH ostinato (92 BPM)"
```

- `--audio` and `--image` can be repeated to share multiple variations (e.g. Take A vs Take B) in one note.
- Decoded attachment caps for `post_session_note` / `ctl session note`: up to **4 audio clips** (≤ **8 MiB** per clip) and **6 images** (≤ **4 MiB** each), **10 MiB total** combined decoded media per note (~48 s of 44.1 kHz stereo WAV, ~2 min 55 s of 24 kHz mono WAV, or ~5+ min of 256 kbps MP3). Use `ffmpeg -i out.wav -b:a 192k out.mp3` when returning longer stereo takes.

## 3. Rendering Ideas to Audio (Bundled Helpers)

This skill ships two self-contained helpers in `scripts/` (relative to this `SKILL.md`):

### Write MIDI + Optional Piano Roll (`scripts/piano_roll.py`)
`write_midi` uses only the Python standard library; `render_piano_roll` additionally uses `matplotlib` if installed.
```python
import sys
sys.path.insert(0, "<skill-dir>/scripts")
from piano_roll import write_midi, render_piano_roll

write_midi(
    "/tmp/idea.mid",
    notes=[
        # (start_beat, duration_beats, midi_note, velocity[, channel])
        (0.0, 2.0, 48, 66), (0.0, 2.0, 55, 62),
        (0.0, 1.5, 63, 82), (1.5, 0.5, 65, 76),
    ],
    tempo_bpm=88,
    cc_events=[(0.0, 64, 127), (1.95, 64, 0)],  # CC 64 = sustain pedal
)
render_piano_roll("/tmp/idea.mid", "/tmp/idea_roll.png", title="Idea 1 — Cm9 voicing")
```

### Offline MIDI → WAV on macOS (`scripts/midi_tool.swift`)
Uses macOS's built-in CoreAudio `AVAudioEngine` + `AVAudioUnitSampler` + `gs_instruments.dls` (or any custom `.sf2`/`.dls` SoundFont):

```bash
swift <skill-dir>/scripts/midi_tool.swift render /tmp/idea.mid /tmp/idea.wav
# Optional flags: --soundfont /path/to/piano.sf2 --program 0 --rate 44100 --tail 2.5
```

On Linux/Windows (or if you prefer another engine), `fluidsynth -ni soundfont.sf2 idea.mid -F idea.wav`, `sox`, Python `numpy`/`scipy` synthesis, SuperCollider, Strudel, or DAW automation all work equally well — use whatever sounds best for the musical style.

## 4. Playing Live to a Connected Digital Piano / Synth (CoreMIDI)

If the user has a hardware digital piano (e.g. a Roland LX708) or virtual MIDI bus (IAC Driver) connected:

```bash
# Discover connected MIDI inputs & outputs
swift <skill-dir>/scripts/midi_tool.swift devices

# Stream a MIDI file directly to the piano's sound engine
swift <skill-dir>/scripts/midi_tool.swift play /tmp/idea.mid --device "LX708"
```

You can also both post the rendered `.wav` into chat *and* play live to the piano when the user asks to hear it on their instrument.
