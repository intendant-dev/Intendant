#!/usr/bin/env python3
"""Zero-dependency MIDI writer & piano-roll PNG renderer for vibe-composing.

CLI usage:
    python3 piano_roll.py <input.mid> <output.png> [--title "Idea 1"]

Library usage (import in a quick composition script):
    from piano_roll import write_midi, render_piano_roll
    write_midi("idea.mid", notes=[
        # (start_beat, duration_beats, midi_note, velocity[, channel])
        (0.0, 2.0, 60, 78),
        (0.0, 2.0, 64, 70),
        (0.0, 2.0, 67, 72),
    ], tempo_bpm=92, cc_events=[(0.0, 64, 127), (1.9, 64, 0)])
"""

import struct
import sys
from typing import Iterable, List, Optional, Sequence, Tuple


def _varlen(value: int) -> bytes:
    value = max(0, int(value))
    out = [value & 0x7F]
    value >>= 7
    while value:
        out.append((value & 0x7F) | 0x80)
        value >>= 7
    out.reverse()
    return bytes(out)


def write_midi(
    path: str,
    notes: Sequence[Tuple],
    *,
    tempo_bpm: float = 100.0,
    cc_events: Optional[Iterable[Tuple]] = None,
    program: Optional[int] = 0,
    ppq: int = 480,
) -> str:
    """Write a clean Format 0 MIDI file with exact note timings, velocities, and CCs.

    notes: sequence of (start_beat, duration_beats, pitch, velocity) or
           (start_beat, duration_beats, pitch, velocity, channel).
    cc_events: optional iterable of (beat, controller, value) or
               (beat, controller, value, channel). E.g. CC 64 = sustain pedal.
    """
    events: List[Tuple[int, int, bytes]] = []
    us_per_quarter = max(1, int(round(60_000_000.0 / tempo_bpm)))
    events.append((0, 0, b"\xFF\x51\x03" + us_per_quarter.to_bytes(3, "big")))
    if program is not None:
        events.append((0, 1, bytes([0xC0, int(program) & 0x7F])))

    for item in notes:
        start_b, dur_b, pitch, vel = item[0], item[1], int(item[2]), int(item[3])
        ch = int(item[4]) & 0x0F if len(item) > 4 else 0
        t0 = max(0, int(round(start_b * ppq)))
        t1 = max(t0 + 1, int(round((start_b + dur_b) * ppq)))
        p = max(0, min(127, pitch))
        v = max(1, min(127, vel))
        events.append((t0, 3, bytes([0x90 | ch, p, v])))
        events.append((t1, 2, bytes([0x80 | ch, p, 0])))

    if cc_events:
        for item in cc_events:
            beat, cc, val = item[0], int(item[1]), int(item[2])
            ch = int(item[3]) & 0x0F if len(item) > 3 else 0
            t = max(0, int(round(beat * ppq)))
            events.append((t, 2, bytes([0xB0 | ch, cc & 0x7F, max(0, min(127, val))])))

    events.sort(key=lambda e: (e[0], e[1]))
    track = bytearray()
    last_tick = 0
    for tick, _, payload in events:
        track.extend(_varlen(tick - last_tick))
        track.extend(payload)
        last_tick = tick
    track.extend(b"\x00\xFF\x2F\x00")

    header = b"MThd" + struct.pack(">IHHH", 6, 0, 1, ppq)
    chunk = b"MTrk" + struct.pack(">I", len(track)) + bytes(track)
    with open(path, "wb") as f:
        f.write(header + chunk)
    return path


def parse_midi_notes(path: str):
    """Return (notes, sustain_spans, total_sec) from a Format 0/1 MIDI file."""
    with open(path, "rb") as f:
        raw = f.read()
    if raw[:4] != b"MThd":
        raise ValueError("Not a MIDI file")
    hdr_len, _fmt, num_tracks, division = struct.unpack(">IHHH", raw[4:14])
    ppq = float(division)

    def read_vlq(buf, idx):
        v = 0
        while idx < len(buf):
            b = buf[idx]
            idx += 1
            v = (v << 7) | (b & 0x7F)
            if not (b & 0x80):
                break
        return v, idx

    raw_events = []
    pos = 8 + hdr_len
    order = 0
    for _ in range(num_tracks):
        if pos + 8 > len(raw):
            break
        cid = raw[pos : pos + 4]
        clen = struct.unpack(">I", raw[pos + 4 : pos + 8])[0]
        end = min(pos + 8 + clen, len(raw))
        i = pos + 8
        pos = end
        if cid != b"MTrk":
            continue
        tick = 0
        running = 0
        while i < end:
            dt, i = read_vlq(raw, i)
            tick += dt
            if i >= end:
                break
            st = raw[i]
            if st & 0x80:
                i += 1
                if st < 0xF0:
                    running = st
            else:
                st = running
            if st == 0xFF:
                mtype = raw[i]
                i += 1
                mlen, i = read_vlq(raw, i)
                if mtype == 0x51 and mlen == 3:
                    us = int.from_bytes(raw[i : i + 3], "big")
                    raw_events.append((tick, order, "tempo", us))
                    order += 1
                i = min(i + mlen, end)
            elif st in (0xF0, 0xF7):
                slen, i = read_vlq(raw, i)
                i = min(i + slen, end)
            else:
                hi = st & 0xF0
                dlen = 1 if hi in (0xC0, 0xD0) else 2
                if i + dlen > end:
                    break
                d1 = raw[i]
                d2 = raw[i + 1] if dlen == 2 else 0
                i += dlen
                raw_events.append((tick, order, "msg", (hi, st & 0x0F, d1, d2)))
                order += 1

    raw_events.sort(key=lambda e: (e[0], e[1]))
    cur_tick = 0
    cur_sec = 0.0
    us_per_q = 500_000.0
    active = {}
    notes = []
    pedal_down = None
    pedals = []

    for tick, _, kind, data in raw_events:
        if tick > cur_tick:
            cur_sec += ((tick - cur_tick) / ppq) * (us_per_q / 1_000_000.0)
            cur_tick = tick
        if kind == "tempo":
            us_per_q = float(data)
        else:
            hi, ch, d1, d2 = data
            if hi == 0x90 and d2 > 0:
                active[(ch, d1)] = (cur_sec, d2)
            elif hi == 0x80 or (hi == 0x90 and d2 == 0):
                started = active.pop((ch, d1), None)
                if started:
                    notes.append((started[0], max(0.03, cur_sec - started[0]), d1, started[1]))
            elif hi == 0xB0 and d1 == 64:
                if d2 >= 64 and pedal_down is None:
                    pedal_down = cur_sec
                elif d2 < 64 and pedal_down is not None:
                    pedals.append((pedal_down, cur_sec))
                    pedal_down = None

    if pedal_down is not None:
        pedals.append((pedal_down, cur_sec))
    return notes, pedals, cur_sec


def render_piano_roll(midi_path: str, out_png: str, title: str = "") -> str:
    """Render a crisp dark-mode piano roll PNG from a MIDI file."""
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    from matplotlib.patches import Rectangle

    notes, pedals, total_sec = parse_midi_notes(midi_path)
    if not notes:
        raise ValueError("MIDI file contains no notes")

    pitches = [n[2] for n in notes]
    lo = max(21, min(pitches) - 3)
    hi = min(108, max(pitches) + 4)

    fig, ax = plt.subplots(figsize=(10, 4.2), dpi=140)
    fig.patch.set_facecolor("#11131a")
    ax.set_facecolor("#161923")

    # Subtle grid for black keys & octaves
    for p in range(lo, hi + 1):
        if (p % 12) in (1, 3, 6, 8, 10):
            ax.axhspan(p - 0.5, p + 0.5, color="#12151e", zorder=0)
        if p % 12 == 0:
            ax.axhline(p - 0.5, color="#2a3042", linewidth=0.8, zorder=1)

    for s0, s1 in pedals:
        ax.axvspan(s0, s1, ymin=0.0, ymax=0.06, color="#6ee7b7", alpha=0.35, zorder=1)

    cmap = plt.get_cmap("plasma")
    for start, dur, pitch, vel in notes:
        color = cmap(0.25 + 0.7 * (vel / 127.0))
        rect = Rectangle(
            (start, pitch - 0.42),
            dur,
            0.84,
            facecolor=color,
            edgecolor="#0b0d12",
            linewidth=0.4,
            zorder=3,
        )
        ax.add_patch(rect)

    note_names = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"]
    c_ticks = [p for p in range(lo, hi + 1) if p % 12 == 0]
    ax.set_yticks(c_ticks)
    ax.set_yticklabels([f"C{(p // 12) - 1}" for p in c_ticks], color="#9aa4b8", fontsize=8)
    ax.set_ylim(lo - 0.8, hi + 0.8)
    ax.set_xlim(0, max(1.0, total_sec + 0.25))
    ax.set_xlabel("Seconds", color="#9aa4b8", fontsize=9)
    ax.tick_params(colors="#9aa4b8", labelsize=8)
    for spine in ax.spines.values():
        spine.set_color("#2a3042")
    if title:
        ax.set_title(title, color="#e6ebf5", fontsize=11, pad=8)

    fig.tight_layout()
    fig.savefig(out_png, facecolor=fig.get_facecolor())
    plt.close(fig)
    return out_png


if __name__ == "__main__":
    if len(sys.argv) < 3:
        print("usage: piano_roll.py <input.mid> <output.png> [--title '...']", file=sys.stderr)
        sys.exit(1)
    title_arg = ""
    if "--title" in sys.argv:
        idx = sys.argv.index("--title")
        if idx + 1 < len(sys.argv):
            title_arg = sys.argv[idx + 1]
    render_piano_roll(sys.argv[1], sys.argv[2], title=title_arg)
    print(sys.argv[2])
