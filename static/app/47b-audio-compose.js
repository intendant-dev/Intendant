// ── Audio Composer (Vibe-Composing: raw WAV + optional Web MIDI) ──────
//
// Zero-dependency musician-grade recorder anchored to `.global-task-bar`.
// Captures unprocessed Float32 PCM via inline AudioWorklet (with
// ScriptProcessorNode fallback), resamples cleanly to the chosen preset,
// encodes standard 16-bit PCM RIFF `.wav`, and optionally records a
// companion Format 0 Standard MIDI File (`.mid`) whenever a Web MIDI
// input actually sends note-on events during the take.
{
  const STORAGE_PREFIX = 'intendant.audioCompose.';
  const WORKLET_PROCESSOR_NAME = 'audio-compose-capture';
  const MIDI_PPQ = 480;
  const WAVE_BAR_CAPACITY = 96;
  const CLIP_THRESHOLD = 0.99;
  const CLIP_HOLD_MS = 1500;

  const AUDIO_COMPOSE_PRESETS = {
    music_mono: {
      label: 'Music 24kHz WAV',
      sampleRate: 24000,
      channels: 1,
      dsp: false,
    },
    music_hifi: {
      label: 'Hi-Fi 44.1kHz Stereo',
      sampleRate: 44100,
      channels: 2,
      dsp: false,
    },
    voice: {
      label: 'Voice (DSP)',
      sampleRate: 24000,
      channels: 1,
      dsp: true,
    },
  };

  const WORKLET_CODE = `
class AudioComposeCaptureProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this._paused = false;
    this.port.onmessage = (ev) => {
      if (ev.data && typeof ev.data.paused === 'boolean') {
        this._paused = ev.data.paused;
      }
    };
  }
  process(inputs) {
    const input = inputs && inputs[0];
    if (!input || input.length === 0) return true;
    const chCount = input.length;
    let peak = 0;
    const copies = [];
    for (let c = 0; c < chCount; c++) {
      const ch = input[c];
      if (!ch || ch.length === 0) continue;
      for (let i = 0; i < ch.length; i++) {
        const a = Math.abs(ch[i]);
        if (a > peak) peak = a;
      }
      if (!this._paused) {
        const copy = new Float32Array(ch.length);
        copy.set(ch);
        copies.push(copy);
      }
    }
    if (this._paused) {
      this.port.postMessage({ paused: true, peak });
    } else if (copies.length > 0) {
      const transfers = copies.map((buf) => buf.buffer);
      this.port.postMessage({ paused: false, peak, channels: copies }, transfers);
    }
    return true;
  }
}
registerProcessor('${WORKLET_PROCESSOR_NAME}', AudioComposeCaptureProcessor);
`;

  // ── Persisted settings ──
  function readStorage(key, fallback) {
    try {
      const val = localStorage.getItem(STORAGE_PREFIX + key);
      return val === null ? fallback : val;
    } catch (_) {
      return fallback;
    }
  }

  function writeStorage(key, value) {
    try {
      localStorage.setItem(STORAGE_PREFIX + key, String(value));
    } catch (_) { /* private mode / quota */ }
  }

  function clampBpm(value) {
    const n = Math.round(Number(value));
    if (!Number.isFinite(n)) return 100;
    return Math.max(40, Math.min(220, n));
  }

  const settings = {
    deviceId: readStorage('deviceId', ''),
    preset: AUDIO_COMPOSE_PRESETS[readStorage('preset', 'music_mono')]
      ? readStorage('preset', 'music_mono')
      : 'music_mono',
    midiEnabled: readStorage('midiEnabled', 'true') !== 'false',
    metronomeEnabled: readStorage('metronomeEnabled', 'false') === 'true',
    bpm: clampBpm(readStorage('bpm', '100')),
  };

  function currentPresetSpec() {
    return AUDIO_COMPOSE_PRESETS[settings.preset] || AUDIO_COMPOSE_PRESETS.music_mono;
  }

  // ── Instant local audio preview handoff (filename -> { objectUrl, durationSec }) ──
  const localAudioPreviews = new Map();

  function stashLocalAudioPreview(fileName, blob, durationSec) {
    const key = String(fileName || '').trim();
    if (!key || !blob) return;
    const prev = localAudioPreviews.get(key);
    if (prev && prev.objectUrl) {
      try { URL.revokeObjectURL(prev.objectUrl); } catch (_) {}
    }
    const objectUrl = URL.createObjectURL(blob);
    localAudioPreviews.set(key, {
      objectUrl,
      durationSec: Number.isFinite(durationSec) && durationSec > 0 ? durationSec : null,
    });
  }

  function discardUnconsumedLocalAudioPreview(fileName) {
    const key = String(fileName || '').trim();
    const entry = localAudioPreviews.get(key);
    if (!entry) return;
    localAudioPreviews.delete(key);
    if (entry.objectUrl) {
      try { URL.revokeObjectURL(entry.objectUrl); } catch (_) {}
    }
  }

  window.consumeLocalAudioPreview = function(fileName) {
    const key = String(fileName || '').trim();
    if (!key) return null;
    const entry = localAudioPreviews.get(key);
    if (!entry) return null;
    localAudioPreviews.delete(key);
    return entry;
  };

  // ── Runtime state ──
  let wired = false;
  let recordBtn = null;
  let trayEl = null;
  let state = 'idle'; // 'idle' | 'config' | 'starting' | 'recording' | 'paused' | 'saving' | 'failed'
  let startAttemptSeq = 0;
  let failedTake = null; // { wavName, wavBlob, wavPreviewUrl, wavDescriptor, midName, midiBlob, midDescriptor, durationSec, errorMsg }
  let settingsOpen = false;
  let audioDevices = [];

  // Capture session resources
  let mediaStream = null;
  let audioCtx = null;
  let sourceNode = null;
  let captureHandle = null;
  let zeroGainNode = null;
  let captureSampleRate = 48000;
  let captureChannels = 1;
  let captureDeviceId = '';
  let capturePresetKey = 'music_mono';
  let recordedChannelChunks = []; // Float32Array[][]
  let recordedSamples = 0;

  // Visualizer & metering
  let currentPeak = 0;
  let smoothPeak = 0;
  let clipHoldUntil = 0;
  let wavePeakAccumulator = 0;
  let lastWavePushAt = 0;
  const waveBars = new Float32Array(WAVE_BAR_CAPACITY);
  let waveWriteIdx = 0;
  let vizRafId = 0;

  // Metronome scheduler (routed ONLY to audioCtx.destination — never recorded)
  let metroTimerId = 0;
  let metroNextNoteTime = 0;
  let metroBeatIndex = 0;

  // Optional Web MIDI companion state
  let midiAccess = null;
  let midiAccessAttempted = false;
  let midiInputs = [];
  let midiEvents = []; // { t, status, d1, d2 }
  let midiNoteOnCount = 0;
  const activeMidiNotes = new Map(); // `${ch}:${note}` -> { ch, note }
  const activeMidiSustain = new Map(); // channel (0..15) -> last CC64 value
  const attachedMidiInputs = new Set();

  // Tray DOM refs (built once)
  let ui = null;

  function toast(kind, message) {
    if (typeof showControlToast === 'function') {
      showControlToast(kind, message);
    } else if (kind === 'error') {
      console.warn('[audio-compose]', message);
    }
  }

  function formatComposeTimer(seconds) {
    const s = Math.max(0, Math.floor(Number(seconds) || 0));
    const mins = Math.floor(s / 60);
    const secs = s % 60;
    return `${mins}:${String(secs).padStart(2, '0')}`;
  }

  function estimatedWavBytes() {
    const dur = recordedDurationSec();
    const preset = AUDIO_COMPOSE_PRESETS[capturePresetKey] || currentPresetSpec();
    const outFrames = Math.round(dur * preset.sampleRate);
    return Math.max(44, outFrames * preset.channels * 2 + 44);
  }

  function formatComposeBytes(bytes) {
    const n = Math.max(0, Number(bytes) || 0);
    if (typeof humanBytes === 'function') return humanBytes(n);
    if (n >= 1024 * 1024 * 1024) return `${(n / (1024 * 1024 * 1024)).toFixed(1)} GB`;
    if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
    if (n >= 1024) return `${(n / 1024).toFixed(1)} KB`;
    return `${Math.round(n)} B`;
  }

  function formatLiveTimerReadout() {
    return `${formatComposeTimer(recordedDurationSec())} · ${formatComposeBytes(estimatedWavBytes())}`;
  }

  function formatTakeTimestamp() {
    const now = new Date();
    const hh = String(now.getHours()).padStart(2, '0');
    const mm = String(now.getMinutes()).padStart(2, '0');
    const ss = String(now.getSeconds()).padStart(2, '0');
    return `take-${hh}${mm}${ss}`;
  }

  function recordedDurationSec() {
    return captureSampleRate > 0 ? (recordedSamples / captureSampleRate) : 0;
  }

  // ── Device enumeration ──
  let deviceProbeInFlight = false;

  async function refreshAudioDevices(options = {}) {
    if (!navigator.mediaDevices || typeof navigator.mediaDevices.enumerateDevices !== 'function') {
      return;
    }
    try {
      let list = await navigator.mediaDevices.enumerateDevices();
      audioDevices = list.filter((d) => d.kind === 'audioinput');
      const hasLabeled = audioDevices.some((d) => d.deviceId && d.label);
      // Browsers (and macOS WKWebView's nonPersistent data store) withhold
      // audioinput deviceIds/labels until getUserMedia has been granted once
      // in the current page session. Probe briefly when the user opens Input
      // settings so USB interfaces / Roland LX708 / BlackHole populate right away.
      if (
        options.probePermission &&
        !hasLabeled &&
        !deviceProbeInFlight &&
        state !== 'recording' &&
        state !== 'paused' &&
        state !== 'starting' &&
        typeof navigator.mediaDevices.getUserMedia === 'function'
      ) {
        deviceProbeInFlight = true;
        try {
          const probeStream = await navigator.mediaDevices.getUserMedia({ audio: true });
          try { probeStream.getTracks().forEach((t) => t.stop()); } catch (_) {}
          list = await navigator.mediaDevices.enumerateDevices();
          audioDevices = list.filter((d) => d.kind === 'audioinput');
        } catch (_) {
          // Permission denied or no mic — leave System Default cleanly
        } finally {
          deviceProbeInFlight = false;
        }
      }
      renderDeviceSelect();
    } catch (_) { /* ignore enumeration failures */ }
  }

  function renderDeviceSelect() {
    if (!ui || !ui.deviceSelect) return;
    const sel = ui.deviceSelect;
    sel.innerHTML = '';

    const defOpt = document.createElement('option');
    defOpt.value = '';
    defOpt.textContent = 'System Default';
    sel.appendChild(defOpt);

    let matchedSaved = settings.deviceId === '';
    audioDevices.forEach((dev, idx) => {
      if (!dev.deviceId) return;
      const opt = document.createElement('option');
      opt.value = dev.deviceId;
      opt.textContent = dev.label || `Audio Input ${idx + 1}`;
      if (dev.deviceId === settings.deviceId) matchedSaved = true;
      sel.appendChild(opt);
    });

    if (!matchedSaved && settings.deviceId) {
      const missingOpt = document.createElement('option');
      missingOpt.value = settings.deviceId;
      missingOpt.textContent = 'Saved device (unplugged — falls back to default)';
      sel.appendChild(missingOpt);
    }

    sel.value = settings.deviceId || '';
  }

  // ── Optional Web MIDI companion recorder ──
  async function ensureMidiAccess() {
    if (midiAccessAttempted) return midiAccess;
    midiAccessAttempted = true;
    if (typeof navigator.requestMIDIAccess !== 'function') return null;
    try {
      midiAccess = await navigator.requestMIDIAccess({ sysex: false });
      midiAccess.onstatechange = () => {
        refreshMidiInputs();
        if (state === 'recording' || state === 'paused') {
          syncMidiListeners(true);
        }
      };
      refreshMidiInputs();
      return midiAccess;
    } catch (_) {
      midiAccess = null;
      refreshMidiInputs();
      return null;
    }
  }

  function refreshMidiInputs() {
    if (!midiAccess || !midiAccess.inputs) {
      midiInputs = [];
    } else {
      midiInputs = Array.from(midiAccess.inputs.values()).filter(
        (inp) => inp && inp.state !== 'disconnected'
      );
    }
    renderMidiPill();
  }

  function onMidiMessage(ev) {
    if (state !== 'recording' || !settings.midiEnabled) return;
    const data = ev && ev.data;
    if (!data || data.length < 2) return;
    const status = data[0] & 0xFF;
    const cmd = status & 0xF0;
    if (cmd !== 0x80 && cmd !== 0x90 && cmd !== 0xB0 && cmd !== 0xC0 && cmd !== 0xE0) {
      return;
    }
    const d1 = data[1] & 0x7F;
    const d2 = data.length > 2 ? (data[2] & 0x7F) : 0;
    const t = recordedDurationSec();
    midiEvents.push({ t, status, d1, d2 });

    const ch = status & 0x0F;
    if (cmd === 0x90 && d2 > 0) {
      midiNoteOnCount += 1;
      activeMidiNotes.set(`${ch}:${d1}`, { ch, note: d1 });
      if (midiNoteOnCount === 1) renderMidiPill();
    } else if (cmd === 0x80 || (cmd === 0x90 && d2 === 0)) {
      activeMidiNotes.delete(`${ch}:${d1}`);
    } else if (cmd === 0xB0 && d1 === 64) {
      activeMidiSustain.set(ch, d2);
    }
  }

  function syncMidiListeners(attach) {
    for (const inp of attachedMidiInputs) {
      try { inp.onmidimessage = null; } catch (_) {}
    }
    attachedMidiInputs.clear();
    if (!attach || !midiAccess || !midiAccess.inputs) return;
    for (const inp of midiAccess.inputs.values()) {
      if (!inp || inp.state === 'disconnected') continue;
      try {
        inp.onmidimessage = onMidiMessage;
        attachedMidiInputs.add(inp);
      } catch (_) {}
    }
  }

  function writeMidiVlq(out, value) {
    let v = Math.max(0, Math.floor(value));
    const bytes = [v & 0x7F];
    v >>>= 7;
    while (v > 0) {
      bytes.push((v & 0x7F) | 0x80);
      v >>>= 7;
    }
    for (let i = bytes.length - 1; i >= 0; i--) out.push(bytes[i]);
  }

  function encodeMidiBlob(events, bpm, endSec) {
    const tempoBpm = clampBpm(bpm || 120);
    const usPerQuarter = Math.round(60000000 / tempoBpm);
    const ticksPerSec = (tempoBpm / 60) * MIDI_PPQ;

    const timed = events.map((ev, idx) => ({
      tick: Math.max(0, Math.round(ev.t * ticksPerSec)),
      order: idx,
      status: ev.status,
      d1: ev.d1,
      d2: ev.d2,
    }));

    // Close any notes still held when recording stopped.
    const endTick = Math.max(
      timed.length ? timed[timed.length - 1].tick : 0,
      Math.round(Math.max(0, endSec) * ticksPerSec)
    );
    let closeOrder = timed.length;
    for (const held of activeMidiNotes.values()) {
      timed.push({
        tick: endTick,
        order: closeOrder++,
        status: 0x80 | (held.ch & 0x0F),
        d1: held.note & 0x7F,
        d2: 0,
      });
    }
    for (const [ch, val] of activeMidiSustain.entries()) {
      if (val >= 64) {
        timed.push({
          tick: endTick,
          order: closeOrder++,
          status: 0xB0 | (ch & 0x0F),
          d1: 64,
          d2: 0,
        });
      }
    }
    timed.sort((a, b) => (a.tick - b.tick) || (a.order - b.order));

    const track = [];
    // Tempo meta event at tick 0
    track.push(
      0x00, 0xFF, 0x51, 0x03,
      (usPerQuarter >> 16) & 0xFF,
      (usPerQuarter >> 8) & 0xFF,
      usPerQuarter & 0xFF
    );

    let prevTick = 0;
    for (const ev of timed) {
      const delta = Math.max(0, ev.tick - prevTick);
      prevTick = ev.tick;
      writeMidiVlq(track, delta);
      const cmd = ev.status & 0xF0;
      if (cmd === 0xC0) {
        track.push(ev.status & 0xFF, ev.d1 & 0x7F);
      } else {
        track.push(ev.status & 0xFF, ev.d1 & 0x7F, ev.d2 & 0x7F);
      }
    }

    // End of track
    track.push(0x00, 0xFF, 0x2F, 0x00);

    const out = new Uint8Array(14 + 8 + track.length);
    // MThd header (Format 0, 1 track, 480 PPQ)
    out.set([
      0x4D, 0x54, 0x68, 0x64,
      0x00, 0x00, 0x00, 0x06,
      0x00, 0x00,
      0x00, 0x01,
      (MIDI_PPQ >> 8) & 0xFF, MIDI_PPQ & 0xFF,
    ], 0);
    // MTrk header
    const trkLen = track.length;
    out.set([
      0x4D, 0x54, 0x72, 0x6B,
      (trkLen >>> 24) & 0xFF,
      (trkLen >>> 16) & 0xFF,
      (trkLen >>> 8) & 0xFF,
      trkLen & 0xFF,
    ], 14);
    out.set(track, 22);
    return new Blob([out], { type: 'audio/midi' });
  }

  function renderMidiPill() {
    if (!ui || !ui.midiPill) return;
    const pill = ui.midiPill;
    if (midiInputs.length === 0) {
      pill.hidden = true;
      return;
    }
    pill.hidden = false;
    const names = midiInputs.map((i) => i.name || 'MIDI Input');
    const shortName = names.length === 1 ? names[0] : `${names.length} MIDI inputs`;
    const activeNotesBadge = (state === 'recording' || state === 'paused') && midiNoteOnCount > 0
      ? ` · ${midiNoteOnCount} notes`
      : '';
    pill.classList.toggle('connected', settings.midiEnabled);
    pill.classList.toggle('muted', !settings.midiEnabled);
    pill.setAttribute('aria-pressed', settings.midiEnabled ? 'true' : 'false');
    pill.textContent = `MIDI: ${shortName}${activeNotesBadge}`;
    pill.title = settings.midiEnabled
      ? `Companion .mid capture ON (${names.join(', ')}). Attaches a .mid file automatically if MIDI notes are played. Click to disable.`
      : `Companion .mid capture OFF (${names.join(', ')}). Click to enable.`;
  }

  // ── Metronome (output-only: never mixed into recorded PCM) ──
  function scheduleMetronomeTick(timeSec, accented) {
    if (!audioCtx || audioCtx.state === 'closed') return;
    try {
      const osc = audioCtx.createOscillator();
      const gain = audioCtx.createGain();
      osc.type = 'triangle';
      osc.frequency.setValueAtTime(accented ? 1240 : 860, timeSec);
      osc.frequency.exponentialRampToValueAtTime(accented ? 780 : 540, timeSec + 0.025);

      const peakGain = accented ? 0.24 : 0.14;
      gain.gain.setValueAtTime(0.0001, timeSec);
      gain.gain.linearRampToValueAtTime(peakGain, timeSec + 0.002);
      gain.gain.exponentialRampToValueAtTime(0.0001, timeSec + 0.032);

      osc.connect(gain);
      gain.connect(audioCtx.destination);
      osc.start(timeSec);
      osc.stop(timeSec + 0.04);
    } catch (_) { /* audioCtx closing */ }
  }

  function metronomeSchedulerStep() {
    if (!audioCtx || state !== 'recording' || !settings.metronomeEnabled) return;
    const lookaheadSec = 0.12;
    const beatPeriod = 60 / clampBpm(settings.bpm);
    while (metroNextNoteTime < audioCtx.currentTime + lookaheadSec) {
      scheduleMetronomeTick(metroNextNoteTime, (metroBeatIndex % 4) === 0);
      metroNextNoteTime += beatPeriod;
      metroBeatIndex += 1;
    }
  }

  function startMetronome(resetPhase = true) {
    stopMetronome();
    if (!audioCtx || state !== 'recording' || !settings.metronomeEnabled) return;
    if (resetPhase) {
      metroBeatIndex = 0;
      metroNextNoteTime = audioCtx.currentTime + 0.04;
    } else {
      metroNextNoteTime = Math.max(metroNextNoteTime, audioCtx.currentTime + 0.04);
    }
    metronomeSchedulerStep();
    metroTimerId = window.setInterval(metronomeSchedulerStep, 25);
  }

  function stopMetronome() {
    if (metroTimerId) {
      clearInterval(metroTimerId);
      metroTimerId = 0;
    }
  }

  // ── PCM Processing, Resampling, and 16-bit RIFF WAV Encoding ──
  function concatFloatChunks(chunks, totalSamples) {
    const out = new Float32Array(totalSamples);
    let offset = 0;
    for (let i = 0; i < chunks.length; i++) {
      const c = chunks[i];
      const len = Math.min(c.length, totalSamples - offset);
      if (len <= 0) break;
      out.set(len === c.length ? c : c.subarray(0, len), offset);
      offset += len;
    }
    return out;
  }

  function resampleChannel(src, srcRate, dstRate) {
    if (!src || src.length === 0 || srcRate === dstRate) return src;
    const ratio = srcRate / dstRate;
    const outLen = Math.max(1, Math.round(src.length / ratio));
    const out = new Float32Array(outLen);
    if (ratio > 1.0001) {
      // Band-limited Blackman-windowed sinc FIR low-pass downsampler
      // Precompute a 128-phase linearly-interpolated polyphase filter bank
      // so long takes resample quickly with >70 dB stopband rejection.
      const cutoff = 0.45 / ratio;
      const halfWidth = Math.min(32, Math.max(8, Math.ceil(8 * ratio)));
      const twoPiCutoff = 2 * Math.PI * cutoff;
      const invHalf = 1 / halfWidth;
      const phases = 128;
      const taps = 2 * halfWidth + 1;
      const table = new Float32Array((phases + 1) * taps);
      for (let p = 0; p <= phases; p++) {
        const frac = p / phases;
        let wsum = 0;
        const base = p * taps;
        for (let k = 0; k < taps; k++) {
          const dx = (k - halfWidth) - frac;
          const u = dx * invHalf;
          let w = 0;
          if (Math.abs(u) < 1) {
            const win = 0.42 + 0.5 * Math.cos(Math.PI * u) + 0.08 * Math.cos(2 * Math.PI * u);
            const ax = twoPiCutoff * dx;
            const s = Math.abs(ax) < 1e-8 ? 1 : Math.sin(ax) / ax;
            w = s * win;
          }
          table[base + k] = w;
          wsum += w;
        }
        if (wsum !== 0) {
          for (let k = 0; k < taps; k++) table[base + k] /= wsum;
        }
      }
      const maxIdx = src.length - 1;
      for (let i = 0; i < outLen; i++) {
        const center = i * ratio;
        const iCenter = Math.floor(center);
        const frac = center - iCenter;
        const pPos = frac * phases;
        const p0 = Math.min(phases - 1, Math.floor(pPos));
        const pf = pPos - p0;
        const b0 = p0 * taps;
        const b1 = b0 + taps;
        if (iCenter >= halfWidth && iCenter + halfWidth <= maxIdx) {
          let sum = 0;
          const srcBase = iCenter - halfWidth;
          for (let k = 0; k < taps; k++) {
            const w = table[b0 + k] + (table[b1 + k] - table[b0 + k]) * pf;
            sum += src[srcBase + k] * w;
          }
          out[i] = sum;
        } else {
          let sum = 0;
          let wsum = 0;
          for (let k = 0; k < taps; k++) {
            const j = iCenter - halfWidth + k;
            if (j >= 0 && j <= maxIdx) {
              const w = table[b0 + k] + (table[b1 + k] - table[b0 + k]) * pf;
              sum += src[j] * w;
              wsum += w;
            }
          }
          out[i] = wsum !== 0 ? sum / wsum : (src[Math.min(maxIdx, Math.max(0, iCenter))] || 0);
        }
      }
    } else {
      // Linear interpolation for upsampling (srcRate < dstRate) or near-unity ratios
      const maxIdx = src.length - 1;
      for (let i = 0; i < outLen; i++) {
        const pos = i * ratio;
        const idx = Math.floor(pos);
        const frac = pos - idx;
        const a = src[Math.min(maxIdx, idx)] || 0;
        const b = src[Math.min(maxIdx, idx + 1)] || a;
        out[i] = a + (b - a) * frac;
      }
    }
    return out;
  }

  function writeAscii(view, offset, str) {
    for (let i = 0; i < str.length; i++) {
      view.setUint8(offset + i, str.charCodeAt(i) & 0x7F);
    }
  }

  function encodeWavBlob(channelsData, sampleRate) {
    const numChannels = Math.max(1, channelsData.length);
    const numFrames = channelsData[0] ? channelsData[0].length : 0;
    const bytesPerSample = 2;
    const blockAlign = numChannels * bytesPerSample;
    const byteRate = sampleRate * blockAlign;
    const dataSize = numFrames * blockAlign;
    const buffer = new ArrayBuffer(44 + dataSize);
    const view = new DataView(buffer);

    writeAscii(view, 0, 'RIFF');
    view.setUint32(4, 36 + dataSize, true);
    writeAscii(view, 8, 'WAVE');
    writeAscii(view, 12, 'fmt ');
    view.setUint32(16, 16, true); // PCM fmt chunk size
    view.setUint16(20, 1, true); // AudioFormat = 1 (PCM)
    view.setUint16(22, numChannels, true);
    view.setUint32(24, sampleRate, true);
    view.setUint32(28, byteRate, true);
    view.setUint16(32, blockAlign, true);
    view.setUint16(34, 16, true); // BitsPerSample
    writeAscii(view, 36, 'data');
    view.setUint32(40, dataSize, true);

    let offset = 44;
    for (let i = 0; i < numFrames; i++) {
      for (let ch = 0; ch < numChannels; ch++) {
        const sample = channelsData[ch][i] || 0;
        const clamped = sample < -1 ? -1 : (sample > 1 ? 1 : sample);
        const int16 = clamped < 0 ? Math.round(clamped * 0x8000) : Math.round(clamped * 0x7FFF);
        view.setInt16(offset, int16, true);
        offset += 2;
      }
    }
    return new Blob([buffer], { type: 'audio/wav' });
  }

  // ── Capture buffer ingest ──
  function resetTakeBuffers() {
    recordedChannelChunks = [];
    for (let c = 0; c < captureChannels; c++) recordedChannelChunks.push([]);
    recordedSamples = 0;
    midiEvents = [];
    midiNoteOnCount = 0;
    activeMidiNotes.clear();
    activeMidiSustain.clear();
    currentPeak = 0;
    smoothPeak = 0;
    clipHoldUntil = 0;
    wavePeakAccumulator = 0;
    lastWavePushAt = 0;
    waveBars.fill(0);
    waveWriteIdx = 0;
    renderMidiPill();
  }

  function ingestAudioFrame(rawChannels, peak, isPaused) {
    const p = Number(peak) || 0;
    currentPeak = p;
    if (p > wavePeakAccumulator) wavePeakAccumulator = p;
    if (p >= CLIP_THRESHOLD) {
      clipHoldUntil = performance.now() + CLIP_HOLD_MS;
    }
    if (isPaused || state !== 'recording' || !rawChannels || rawChannels.length === 0) {
      return;
    }

    const frameLen = rawChannels[0].length;
    if (!frameLen) return;

    if (captureChannels === 1) {
      if (rawChannels.length === 1) {
        recordedChannelChunks[0].push(rawChannels[0]);
      } else {
        const mono = new Float32Array(frameLen);
        const ch0 = rawChannels[0];
        const ch1 = rawChannels[1];
        for (let i = 0; i < frameLen; i++) {
          mono[i] = (ch0[i] + ch1[i]) * 0.5;
        }
        recordedChannelChunks[0].push(mono);
      }
    } else {
      recordedChannelChunks[0].push(rawChannels[0]);
      if (rawChannels.length >= 2) {
        recordedChannelChunks[1].push(rawChannels[1]);
      } else {
        recordedChannelChunks[1].push(new Float32Array(rawChannels[0]));
      }
    }
    recordedSamples += frameLen;
  }

  async function attachCaptureGraph(ctx, src, targetChannels) {
    const localZeroGain = ctx.createGain();
    localZeroGain.gain.value = 0;
    localZeroGain.connect(ctx.destination);
    if (audioCtx === ctx) zeroGainNode = localZeroGain;

    if (ctx.audioWorklet && typeof AudioWorkletNode === 'function') {
      let blobUrl = '';
      try {
        blobUrl = URL.createObjectURL(
          new Blob([WORKLET_CODE], { type: 'application/javascript' })
        );
        await ctx.audioWorklet.addModule(blobUrl);
        URL.revokeObjectURL(blobUrl);
        blobUrl = '';
        const worklet = new AudioWorkletNode(ctx, WORKLET_PROCESSOR_NAME, {
          numberOfInputs: 1,
          numberOfOutputs: 1,
          channelCount: targetChannels,
          channelCountMode: 'max',
        });
        worklet.port.onmessage = (ev) => {
          const msg = ev.data;
          if (!msg) return;
          ingestAudioFrame(msg.channels || null, msg.peak || 0, !!msg.paused);
        };
        src.connect(worklet);
        worklet.connect(localZeroGain);
        return {
          setPaused(p) {
            try { worklet.port.postMessage({ paused: !!p }); } catch (_) {}
          },
          disconnect() {
            try { worklet.port.onmessage = null; } catch (_) {}
            try { src.disconnect(worklet); } catch (_) {}
            try { worklet.disconnect(); } catch (_) {}
            try { localZeroGain.disconnect(); } catch (_) {}
            if (zeroGainNode === localZeroGain) zeroGainNode = null;
          },
        };
      } catch (err) {
        if (blobUrl) {
          try { URL.revokeObjectURL(blobUrl); } catch (_) {}
        }
        console.warn('[audio-compose] AudioWorklet unavailable, falling back to ScriptProcessorNode:', err);
      }
    }

    // Fallback: ScriptProcessorNode
    const inCh = Math.max(1, Math.min(2, src.channelCount || targetChannels));
    const proc = ctx.createScriptProcessor(2048, inCh, 1);
    let pausedLocal = false;
    proc.onaudioprocess = (ev) => {
      const ib = ev.inputBuffer;
      const chCount = Math.min(2, ib.numberOfChannels);
      let peak = 0;
      const copies = [];
      for (let c = 0; c < chCount; c++) {
        const data = ib.getChannelData(c);
        for (let i = 0; i < data.length; i++) {
          const a = Math.abs(data[i]);
          if (a > peak) peak = a;
        }
        if (!pausedLocal) {
          const copy = new Float32Array(data.length);
          copy.set(data);
          copies.push(copy);
        }
      }
      ingestAudioFrame(pausedLocal ? null : copies, peak, pausedLocal);
    };
    src.connect(proc);
    proc.connect(localZeroGain);
    return {
      setPaused(p) { pausedLocal = !!p; },
      disconnect() {
        try { proc.onaudioprocess = null; } catch (_) {}
        try { src.disconnect(proc); } catch (_) {}
        try { proc.disconnect(); } catch (_) {}
        try { localZeroGain.disconnect(); } catch (_) {}
        if (zeroGainNode === localZeroGain) zeroGainNode = null;
      },
    };
  }

  function teardownCaptureResources() {
    stopMetronome();
    stopVisualizerLoop();
    syncMidiListeners(false);
    if (captureHandle) {
      try { captureHandle.disconnect(); } catch (_) {}
      captureHandle = null;
    }
    if (sourceNode) {
      try { sourceNode.disconnect(); } catch (_) {}
      sourceNode = null;
    }
    if (zeroGainNode) {
      try { zeroGainNode.disconnect(); } catch (_) {}
      zeroGainNode = null;
    }
    if (mediaStream) {
      try { mediaStream.getTracks().forEach((t) => t.stop()); } catch (_) {}
      mediaStream = null;
    }
    if (audioCtx) {
      const ctxToClose = audioCtx;
      audioCtx = null;
      try { ctxToClose.close().catch(() => {}); } catch (_) {}
    }
  }

  // ── Visualizer loop ──
  function startVisualizerLoop() {
    stopVisualizerLoop();
    const tick = (now) => {
      if (state !== 'recording' && state !== 'paused') {
        vizRafId = 0;
        return;
      }
      // Smooth meter ballistics: instant attack, readable release
      if (currentPeak > smoothPeak) {
        smoothPeak = currentPeak;
      } else {
        smoothPeak = Math.max(currentPeak, smoothPeak * 0.86);
      }

      if (state === 'recording' && (now - lastWavePushAt) >= 48) {
        waveBars[waveWriteIdx] = wavePeakAccumulator;
        waveWriteIdx = (waveWriteIdx + 1) % WAVE_BAR_CAPACITY;
        wavePeakAccumulator = 0;
        lastWavePushAt = now;
      }

      paintLiveIndicators(now);
      vizRafId = requestAnimationFrame(tick);
    };
    vizRafId = requestAnimationFrame(tick);
  }

  function stopVisualizerLoop() {
    if (vizRafId) {
      cancelAnimationFrame(vizRafId);
      vizRafId = 0;
    }
  }

  function paintLiveIndicators(now) {
    if (!ui) return;
    if (ui.timerEl) {
      ui.timerEl.textContent = formatLiveTimerReadout();
    }
    const clipping = now < clipHoldUntil;
    const db = smoothPeak > 0.0001 ? 20 * Math.log10(smoothPeak) : -Infinity;
    // Map -60dB..0dB -> 0%..100%
    const pct = Number.isFinite(db) ? Math.max(0, Math.min(100, ((db + 60) / 60) * 100)) : 0;

    if (ui.meterFill) {
      ui.meterFill.style.width = `${pct.toFixed(1)}%`;
      ui.meterFill.classList.toggle('is-hot', db >= -6 && !clipping);
      ui.meterFill.classList.toggle('is-clip', clipping);
    }
    if (ui.clipLed) {
      ui.clipLed.classList.toggle('lit', clipping);
    }
    if (ui.dbEl) {
      ui.dbEl.textContent = clipping
        ? 'CLIP'
        : (Number.isFinite(db) && db > -59.5 ? `${Math.round(db)} dB` : '-∞');
      ui.dbEl.classList.toggle('is-clip', clipping);
    }

    drawWaveformCanvas();
  }

  function drawWaveformCanvas() {
    const canvas = ui && ui.waveCanvas;
    if (!canvas) return;
    const rect = canvas.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const targetW = Math.round(rect.width * dpr);
    const targetH = Math.round(rect.height * dpr);
    if (canvas.width !== targetW || canvas.height !== targetH) {
      canvas.width = targetW;
      canvas.height = targetH;
    }
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    ctx.clearRect(0, 0, targetW, targetH);

    const cs = getComputedStyle(document.documentElement);
    const colNormal = (cs.getPropertyValue('--iris') || '#7E8CFA').trim();
    const colHot = (cs.getPropertyValue('--amber') || '#E4A85B').trim();
    const colClip = (cs.getPropertyValue('--rose') || '#EC6A85').trim();
    const colMidline = (cs.getPropertyValue('--line-2') || 'rgba(230,236,247,0.14)').trim();

    const midY = targetH * 0.5;
    ctx.fillStyle = colMidline;
    ctx.fillRect(0, Math.round(midY), targetW, Math.max(1, Math.round(dpr * 0.75)));

    const step = targetW / WAVE_BAR_CAPACITY;
    const barW = Math.max(1.5 * dpr, step * 0.62);
    const maxAmp = targetH * 0.44;
    for (let i = 0; i < WAVE_BAR_CAPACITY; i++) {
      const val = waveBars[(waveWriteIdx + i) % WAVE_BAR_CAPACITY];
      if (val <= 0.002) continue;
      // Gentle perceptual curve so quiet acoustic passages stay visible
      const shaped = Math.min(1, Math.pow(val, 0.65));
      const h = Math.max(2 * dpr, shaped * maxAmp * 2);
      const x = i * step + (step - barW) * 0.5;
      const y = midY - h * 0.5;
      ctx.fillStyle = val >= CLIP_THRESHOLD ? colClip : (val >= 0.7 ? colHot : colNormal);
      ctx.fillRect(x, y, barW, h);
    }
  }

  function stopStreamTracks(stream) {
    if (!stream) return;
    try { stream.getTracks().forEach((t) => t.stop()); } catch (_) {}
  }

  function resetFailedAudioPlayer() {
    if (!ui || !ui.failedAudio) return;
    try { ui.failedAudio.pause(); } catch (_) {}
    if (ui.failedAudio.dataset.boundUrl) {
      ui.failedAudio.removeAttribute('src');
      ui.failedAudio.dataset.boundUrl = '';
      try { ui.failedAudio.load(); } catch (_) {}
    }
  }

  function revokeFailedTakePreview(take) {
    if (!take || !take.wavPreviewUrl) return;
    try { URL.revokeObjectURL(take.wavPreviewUrl); } catch (_) {}
    take.wavPreviewUrl = null;
  }

  function triggerBlobDownload(blob, filename) {
    if (!blob) return;
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename || 'take.wav';
    a.style.display = 'none';
    document.body.appendChild(a);
    a.click();
    a.remove();
    window.setTimeout(() => {
      try { URL.revokeObjectURL(url); } catch (_) {}
    }, 1500);
  }

  // ── Recording lifecycle ──
  async function startRecording() {
    if (
      state === 'starting' ||
      state === 'saving' ||
      state === 'recording' ||
      state === 'paused' ||
      state === 'failed'
    ) {
      return;
    }
    if (!navigator.mediaDevices || typeof navigator.mediaDevices.getUserMedia !== 'function') {
      toast('error', 'Audio recording requires HTTPS or localhost (navigator.mediaDevices unavailable).');
      return;
    }

    if (typeof window.ui2ComposerExpand === 'function') {
      window.ui2ComposerExpand();
    }

    const attemptId = ++startAttemptSeq;
    state = 'starting';
    ensureTrayBuilt();
    renderTrayState();

    const preset = currentPresetSpec();
    const baseAudio = {
      echoCancellation: preset.dsp,
      noiseSuppression: preset.dsp,
      autoGainControl: preset.dsp,
      channelCount: { ideal: preset.channels },
    };

    let stream = null;
    let fellBackDevice = false;
    try {
      if (settings.deviceId) {
        try {
          stream = await navigator.mediaDevices.getUserMedia({
            audio: { ...baseAudio, deviceId: { exact: settings.deviceId } },
          });
        } catch (err) {
          if (attemptId !== startAttemptSeq || state !== 'starting') {
            return;
          }
          if (err && (err.name === 'OverconstrainedError' || err.name === 'NotFoundError')) {
            fellBackDevice = true;
            stream = await navigator.mediaDevices.getUserMedia({ audio: baseAudio });
          } else {
            throw err;
          }
        }
      } else {
        stream = await navigator.mediaDevices.getUserMedia({ audio: baseAudio });
      }
    } catch (err) {
      if (attemptId !== startAttemptSeq || state !== 'starting') {
        return;
      }
      state = 'idle';
      renderTrayState();
      const msg = err && err.name === 'NotAllowedError'
        ? 'Microphone permission denied — allow mic access to record.'
        : `Could not start audio capture: ${err?.message || err}`;
      toast('error', msg);
      return;
    }

    // Attempt may have been cancelled or superseded while getUserMedia prompt was open
    if (attemptId !== startAttemptSeq || state !== 'starting') {
      stopStreamTracks(stream);
      return;
    }

    // Claim stream ownership BEFORE AudioContext / graph setup so any error
    // inside initialization cleanly stops the tracks in teardownCaptureResources().
    mediaStream = stream;

    if (fellBackDevice) {
      toast('info', 'Saved audio device not connected — recording from System Default.');
    }

    // Re-enumerate immediately after permission grant so device labels populate
    refreshAudioDevices();
    // Lazily query Web MIDI without blocking audio startup
    ensureMidiAccess().then(() => {
      if (attemptId === startAttemptSeq && (state === 'recording' || state === 'paused')) {
        syncMidiListeners(true);
      }
    });

    let localCtx = null;
    let localSource = null;
    try {
      const AudioContextCtor = window.AudioContext || window.webkitAudioContext;
      localCtx = new AudioContextCtor();
      audioCtx = localCtx;
      if (localCtx.state === 'suspended') {
        await localCtx.resume();
      }

      if (attemptId !== startAttemptSeq || state !== 'starting') {
        if (mediaStream === stream || audioCtx === localCtx) {
          teardownCaptureResources();
        } else {
          stopStreamTracks(stream);
          try { localCtx.close().catch(() => {}); } catch (_) {}
        }
        return;
      }

      captureSampleRate = localCtx.sampleRate || 48000;
      captureChannels = preset.channels;
      captureDeviceId = settings.deviceId;
      capturePresetKey = settings.preset;
      resetTakeBuffers();

      localSource = localCtx.createMediaStreamSource(stream);
      sourceNode = localSource;
      const localHandle = await attachCaptureGraph(localCtx, localSource, captureChannels);

      if (attemptId !== startAttemptSeq || state !== 'starting') {
        try { localHandle.disconnect(); } catch (_) {}
        if (mediaStream === stream || audioCtx === localCtx) {
          teardownCaptureResources();
        } else {
          try { localSource.disconnect(); } catch (_) {}
          stopStreamTracks(stream);
          try { localCtx.close().catch(() => {}); } catch (_) {}
        }
        return;
      }

      captureHandle = localHandle;
      state = 'recording';
      syncMidiListeners(true);
      startMetronome(true);
      startVisualizerLoop();
      renderTrayState();
    } catch (err) {
      if (attemptId !== startAttemptSeq || state !== 'starting') {
        if (mediaStream === stream || (localCtx && audioCtx === localCtx)) {
          teardownCaptureResources();
        } else {
          if (localSource) {
            try { localSource.disconnect(); } catch (_) {}
          }
          stopStreamTracks(stream);
          if (localCtx) {
            try { localCtx.close().catch(() => {}); } catch (_) {}
          }
        }
        return;
      }
      teardownCaptureResources();
      state = 'idle';
      renderTrayState();
      toast('error', `Audio engine failed to initialize: ${err?.message || err}`);
    }
  }

  function togglePause() {
    if (state === 'recording') {
      const pauseT = recordedDurationSec();
      for (const { ch, note } of activeMidiNotes.values()) {
        midiEvents.push({ t: pauseT, status: 0x80 | (ch & 0x0F), d1: note & 0x7F, d2: 0 });
      }
      activeMidiNotes.clear();
      for (const [ch, val] of activeMidiSustain.entries()) {
        if (val >= 64) {
          midiEvents.push({ t: pauseT, status: 0xB0 | (ch & 0x0F), d1: 64, d2: 0 });
        }
      }
      activeMidiSustain.clear();

      state = 'paused';
      if (captureHandle) captureHandle.setPaused(true);
      stopMetronome();
      renderTrayState();
    } else if (state === 'paused') {
      state = 'recording';
      if (captureHandle) captureHandle.setPaused(false);
      startMetronome(true);
      renderTrayState();
    }
  }

  async function retakeRecording() {
    if (state !== 'recording' && state !== 'paused') return;
    // If device or preset changed while recording, restart stream cleanly
    if (captureDeviceId !== settings.deviceId || capturePresetKey !== settings.preset) {
      teardownCaptureResources();
      state = 'idle';
      await startRecording();
      return;
    }
    resetTakeBuffers();
    state = 'recording';
    if (captureHandle) captureHandle.setPaused(false);
    startMetronome(true);
    renderTrayState();
  }

  function cancelRecording() {
    if (state === 'saving' || state === 'failed') return;
    startAttemptSeq += 1;
    teardownCaptureResources();
    recordedChannelChunks = [];
    recordedSamples = 0;
    midiEvents = [];
    midiNoteOnCount = 0;
    activeMidiNotes.clear();
    activeMidiSustain.clear();
    state = 'idle';
    settingsOpen = false;
    renderTrayState();
  }

  async function uploadTakeAndPublish(take) {
    let lastError = '';
    const onError = (msg) => {
      if (msg) lastError = String(msg);
    };

    try {
      if (!take.wavDescriptor) {
        if (typeof uploadOneFile !== 'function') {
          lastError = 'Upload handler unavailable.';
        } else {
          const wavFile = new File([take.wavBlob], take.wavName, { type: 'audio/wav' });
          take.wavDescriptor = await uploadOneFile(wavFile, 'task', { deferChip: true, onError });
        }
      }

      if (take.wavDescriptor && take.wavDescriptor.id && take.midiBlob && !take.midDescriptor) {
        if (typeof uploadOneFile !== 'function') {
          lastError = 'Upload handler unavailable.';
        } else {
          const midiFile = new File([take.midiBlob], take.midName, { type: 'audio/midi' });
          take.midDescriptor = await uploadOneFile(midiFile, 'task', { deferChip: true, onError });
        }
      }
    } catch (err) {
      lastError = String(err?.message || err || 'Upload error');
    }

    const wavOk = Boolean(take.wavDescriptor && take.wavDescriptor.id);
    const midOk = !take.midiBlob || Boolean(take.midDescriptor && take.midDescriptor.id);

    if (wavOk && midOk) {
      try {
        stashLocalAudioPreview(take.wavName, take.wavBlob, take.durationSec);
        if (typeof onUploadReady === 'function') {
          await onUploadReady(take.wavDescriptor);
          if (take.midDescriptor) {
            await onUploadReady(take.midDescriptor);
          }
        }
      } finally {
        discardUnconsumedLocalAudioPreview(take.wavName);
      }
      resetFailedAudioPlayer();
      revokeFailedTakePreview(take);
      if (failedTake === take) failedTake = null;
      state = 'idle';
      settingsOpen = false;
      renderTrayState();
      return true;
    }

    // Keep local blobs intact so the take is never lost on upload failure
    if (!take.wavPreviewUrl && take.wavBlob) {
      take.wavPreviewUrl = URL.createObjectURL(take.wavBlob);
    }
    take.errorMsg = lastError || (!wavOk ? 'WAV upload failed.' : 'MIDI upload failed.');
    failedTake = take;
    state = 'failed';
    settingsOpen = false;
    renderTrayState();
    return false;
  }

  async function retryFailedTakeUpload() {
    if (!failedTake || state === 'saving') return;
    if (ui && ui.failedAudio) {
      try { ui.failedAudio.pause(); } catch (_) {}
    }
    const take = failedTake;
    state = 'saving';
    renderTrayState();
    await uploadTakeAndPublish(take);
  }

  async function attachFailedTakeWavOnly() {
    if (!failedTake || !failedTake.wavDescriptor || failedTake.midDescriptor || state === 'saving') {
      return;
    }
    const take = failedTake;
    if (ui && ui.failedAudio) {
      try { ui.failedAudio.pause(); } catch (_) {}
    }
    state = 'saving';
    renderTrayState();
    try {
      stashLocalAudioPreview(take.wavName, take.wavBlob, take.durationSec);
      if (typeof onUploadReady === 'function') {
        await onUploadReady(take.wavDescriptor);
      }
    } finally {
      discardUnconsumedLocalAudioPreview(take.wavName);
    }
    resetFailedAudioPlayer();
    revokeFailedTakePreview(take);
    failedTake = null;
    state = 'idle';
    settingsOpen = false;
    renderTrayState();
  }

  function discardFailedTake() {
    if (state === 'saving') return;
    const take = failedTake;
    failedTake = null;
    resetFailedAudioPlayer();
    if (take) {
      revokeFailedTakePreview(take);
      if (typeof deletePendingUploadRecord === 'function') {
        if (take.wavDescriptor && take.wavDescriptor.id) {
          deletePendingUploadRecord(take.wavDescriptor.id);
        }
        if (take.midDescriptor && take.midDescriptor.id) {
          deletePendingUploadRecord(take.midDescriptor.id);
        }
      }
    }
    state = 'idle';
    settingsOpen = false;
    renderTrayState();
  }

  async function stopAndAttach() {
    if (state !== 'recording' && state !== 'paused') return;
    const totalSamples = recordedSamples;
    const srcRate = captureSampleRate;
    const preset = AUDIO_COMPOSE_PRESETS[capturePresetKey] || currentPresetSpec();
    const rawChunks = recordedChannelChunks;
    const capturedMidi = midiEvents.slice();
    const capturedMidiNoteCount = midiNoteOnCount;
    const capturedMidiEnabled = settings.midiEnabled;
    const capturedMetroEnabled = settings.metronomeEnabled;
    const capturedBpm = settings.bpm;

    teardownCaptureResources();
    recordedChannelChunks = [];
    recordedSamples = 0;
    midiEvents = [];
    midiNoteOnCount = 0;

    if (totalSamples < Math.floor(srcRate * 0.05)) {
      activeMidiNotes.clear();
      activeMidiSustain.clear();
      state = 'idle';
      settingsOpen = false;
      renderTrayState();
      toast('info', 'Take was empty — nothing attached.');
      return;
    }

    state = 'saving';
    renderTrayState();

    const baseName = formatTakeTimestamp();
    const wavName = `${baseName}.wav`;
    const midName = `${baseName}.mid`;

    let wavBlob = null;
    let midiBlob = null;
    let durationSec = 0;
    try {
      const channelsData = rawChunks.map((chunks) => {
        const merged = concatFloatChunks(chunks, totalSamples);
        return resampleChannel(merged, srcRate, preset.sampleRate);
      });
      wavBlob = encodeWavBlob(channelsData, preset.sampleRate);
      durationSec = channelsData[0] ? (channelsData[0].length / preset.sampleRate) : 0;

      if (capturedMidiEnabled && capturedMidiNoteCount > 0) {
        const midiBpm = capturedMetroEnabled ? capturedBpm : 120;
        midiBlob = encodeMidiBlob(capturedMidi, midiBpm, durationSec);
      }
    } catch (err) {
      activeMidiNotes.clear();
      activeMidiSustain.clear();
      state = 'idle';
      settingsOpen = false;
      renderTrayState();
      toast('error', `Failed to encode audio: ${err?.message || err}`);
      return;
    }

    activeMidiNotes.clear();
    activeMidiSustain.clear();

    const take = {
      wavName,
      wavBlob,
      wavPreviewUrl: null,
      wavDescriptor: null,
      midName: midiBlob ? midName : '',
      midiBlob,
      midDescriptor: null,
      durationSec,
      errorMsg: '',
    };

    await uploadTakeAndPublish(take);
  }

  function openConfigMode() {
    if (state === 'recording' || state === 'paused') {
      settingsOpen = !settingsOpen;
      renderTrayState();
      return;
    }
    if (state === 'starting' || state === 'saving' || state === 'failed') return;
    if (state === 'config') {
      state = 'idle';
      settingsOpen = false;
      renderTrayState();
      return;
    }
    if (typeof window.ui2ComposerExpand === 'function') {
      window.ui2ComposerExpand();
    }
    state = 'config';
    settingsOpen = true;
    ensureTrayBuilt();
    refreshAudioDevices({ probePermission: true });
    ensureMidiAccess();
    renderTrayState();
  }

  // ── Tray DOM construction ──
  function ensureTrayBuilt() {
    if (ui || !trayEl) return;
    trayEl.innerHTML = '';

    // Top row: live visualizer + recording controls (or config header)
    const mainRow = document.createElement('div');
    mainRow.className = 'audio-compose-main-row';

    // Config-mode header (shown when state === 'config')
    const configHead = document.createElement('div');
    configHead.className = 'audio-compose-config-head';
    const configTitle = document.createElement('span');
    configTitle.className = 'audio-compose-title';
    configTitle.textContent = 'Audio Composer';
    const configHint = document.createElement('span');
    configHint.className = 'audio-compose-hint';
    configHint.textContent = 'Raw WAV · Alt+R to record';
    const configStartBtn = document.createElement('button');
    configStartBtn.type = 'button';
    configStartBtn.className = 'audio-compose-btn primary';
    configStartBtn.textContent = 'Record';
    configStartBtn.addEventListener('click', () => startRecording());
    const configCloseBtn = document.createElement('button');
    configCloseBtn.type = 'button';
    configCloseBtn.className = 'audio-compose-btn ghost';
    configCloseBtn.textContent = '×';
    configCloseBtn.title = 'Close (Esc)';
    configCloseBtn.setAttribute('aria-label', 'Close audio settings');
    configCloseBtn.addEventListener('click', () => {
      state = 'idle';
      settingsOpen = false;
      renderTrayState();
    });
    configHead.append(configTitle, configHint, configStartBtn, configCloseBtn);

    // Live recording bar (shown when starting / recording / paused / saving)
    const liveBar = document.createElement('div');
    liveBar.className = 'audio-compose-live-bar';

    const statusWrap = document.createElement('div');
    statusWrap.className = 'audio-compose-status';
    const recDot = document.createElement('span');
    recDot.className = 'audio-compose-rec-dot';
    recDot.setAttribute('aria-hidden', 'true');
    const timerEl = document.createElement('span');
    timerEl.className = 'audio-compose-timer';
    timerEl.textContent = '0:00 · 44 B';
    statusWrap.append(recDot, timerEl);

    const vizWrap = document.createElement('div');
    vizWrap.className = 'audio-compose-viz';
    const waveCanvas = document.createElement('canvas');
    waveCanvas.className = 'audio-compose-wave';
    waveCanvas.height = 34;

    const meterWrap = document.createElement('div');
    meterWrap.className = 'audio-compose-meter-wrap';
    const meterTrack = document.createElement('div');
    meterTrack.className = 'audio-compose-meter-track';
    const meterFill = document.createElement('div');
    meterFill.className = 'audio-compose-meter-fill';
    meterTrack.appendChild(meterFill);
    const clipLed = document.createElement('span');
    clipLed.className = 'audio-compose-clip-led';
    clipLed.title = 'Peak clip indicator';
    const dbEl = document.createElement('span');
    dbEl.className = 'audio-compose-db';
    dbEl.textContent = '-∞';
    meterWrap.append(meterTrack, clipLed, dbEl);
    vizWrap.append(waveCanvas, meterWrap);

    const actionsWrap = document.createElement('div');
    actionsWrap.className = 'audio-compose-actions';

    const pauseBtn = document.createElement('button');
    pauseBtn.type = 'button';
    pauseBtn.className = 'audio-compose-btn';
    pauseBtn.textContent = 'Pause';
    pauseBtn.addEventListener('click', () => togglePause());

    const stopBtn = document.createElement('button');
    stopBtn.type = 'button';
    stopBtn.className = 'audio-compose-btn primary';
    stopBtn.textContent = 'Stop & Attach';
    stopBtn.addEventListener('click', () => stopAndAttach());

    const retakeBtn = document.createElement('button');
    retakeBtn.type = 'button';
    retakeBtn.className = 'audio-compose-btn';
    retakeBtn.textContent = 'Retake';
    retakeBtn.title = 'Discard this take and immediately start a fresh recording';
    retakeBtn.addEventListener('click', () => retakeRecording());

    const cancelBtn = document.createElement('button');
    cancelBtn.type = 'button';
    cancelBtn.className = 'audio-compose-btn ghost';
    cancelBtn.textContent = 'Cancel';
    cancelBtn.title = 'Discard recording (Esc)';
    cancelBtn.addEventListener('click', () => cancelRecording());

    const gearBtn = document.createElement('button');
    gearBtn.type = 'button';
    gearBtn.className = 'audio-compose-btn audio-compose-gear-btn ghost';
    gearBtn.textContent = '⚙';
    gearBtn.title = 'Audio input, quality preset, metronome & MIDI settings';
    gearBtn.setAttribute('aria-label', 'Toggle audio settings');
    gearBtn.setAttribute('aria-expanded', 'false');
    gearBtn.addEventListener('click', () => {
      settingsOpen = !settingsOpen;
      if (settingsOpen) {
        refreshAudioDevices();
        ensureMidiAccess();
      }
      renderTrayState();
    });

    actionsWrap.append(pauseBtn, stopBtn, retakeBtn, cancelBtn, gearBtn);
    liveBar.append(statusWrap, vizWrap, actionsWrap);

    // Failed-take recovery bar (shown when state === 'failed')
    const failedBar = document.createElement('div');
    failedBar.className = 'audio-compose-failed-bar';
    failedBar.hidden = true;

    const failedHead = document.createElement('div');
    failedHead.className = 'audio-compose-failed-head';
    const failedMsg = document.createElement('span');
    failedMsg.className = 'audio-compose-failed-msg';
    failedMsg.textContent = 'Upload failed — take kept locally';
    const failedDetail = document.createElement('span');
    failedDetail.className = 'audio-compose-failed-detail';
    failedHead.append(failedMsg, failedDetail);

    const failedBody = document.createElement('div');
    failedBody.className = 'audio-compose-failed-body';
    const failedAudio = document.createElement('audio');
    failedAudio.className = 'audio-compose-failed-audio';
    failedAudio.controls = true;
    failedAudio.preload = 'metadata';

    const failedActions = document.createElement('div');
    failedActions.className = 'audio-compose-failed-actions';

    const failedRetryBtn = document.createElement('button');
    failedRetryBtn.type = 'button';
    failedRetryBtn.className = 'audio-compose-btn primary';
    failedRetryBtn.textContent = 'Retry upload';
    failedRetryBtn.addEventListener('click', () => retryFailedTakeUpload());

    const failedAttachWavOnlyBtn = document.createElement('button');
    failedAttachWavOnlyBtn.type = 'button';
    failedAttachWavOnlyBtn.className = 'audio-compose-btn';
    failedAttachWavOnlyBtn.textContent = 'Attach WAV only';
    failedAttachWavOnlyBtn.hidden = true;
    failedAttachWavOnlyBtn.addEventListener('click', () => attachFailedTakeWavOnly());

    const failedSaveWavBtn = document.createElement('button');
    failedSaveWavBtn.type = 'button';
    failedSaveWavBtn.className = 'audio-compose-btn';
    failedSaveWavBtn.textContent = 'Save WAV';
    failedSaveWavBtn.addEventListener('click', () => {
      if (failedTake && failedTake.wavBlob) {
        triggerBlobDownload(failedTake.wavBlob, failedTake.wavName);
      }
    });

    const failedSaveMidiBtn = document.createElement('button');
    failedSaveMidiBtn.type = 'button';
    failedSaveMidiBtn.className = 'audio-compose-btn';
    failedSaveMidiBtn.textContent = 'Save MIDI';
    failedSaveMidiBtn.hidden = true;
    failedSaveMidiBtn.addEventListener('click', () => {
      if (failedTake && failedTake.midiBlob) {
        triggerBlobDownload(failedTake.midiBlob, failedTake.midName || 'take.mid');
      }
    });

    const failedDiscardBtn = document.createElement('button');
    failedDiscardBtn.type = 'button';
    failedDiscardBtn.className = 'audio-compose-btn ghost danger';
    failedDiscardBtn.textContent = 'Discard';
    failedDiscardBtn.addEventListener('click', () => discardFailedTake());

    failedActions.append(
      failedRetryBtn,
      failedAttachWavOnlyBtn,
      failedSaveWavBtn,
      failedSaveMidiBtn,
      failedDiscardBtn
    );
    failedBody.append(failedAudio, failedActions);
    failedBar.append(failedHead, failedBody);

    mainRow.append(configHead, liveBar, failedBar);

    // Collapsible settings strip
    const settingsRow = document.createElement('div');
    settingsRow.className = 'audio-compose-settings';

    const devField = document.createElement('label');
    devField.className = 'audio-compose-field';
    const devLabel = document.createElement('span');
    devLabel.className = 'audio-compose-field-label';
    devLabel.textContent = 'Input';
    const deviceSelect = document.createElement('select');
    deviceSelect.className = 'audio-compose-select audio-compose-device-select';
    deviceSelect.setAttribute('aria-label', 'Audio input device');
    deviceSelect.addEventListener('change', () => {
      settings.deviceId = deviceSelect.value || '';
      writeStorage('deviceId', settings.deviceId);
    });
    const devRefreshBtn = document.createElement('button');
    devRefreshBtn.type = 'button';
    devRefreshBtn.className = 'audio-compose-btn ghost';
    devRefreshBtn.textContent = '↻';
    devRefreshBtn.title = 'Rescan audio inputs (grants mic access to list USB interfaces/pianos)';
    devRefreshBtn.setAttribute('aria-label', 'Rescan audio inputs');
    devRefreshBtn.addEventListener('click', (e) => {
      e.preventDefault();
      e.stopPropagation();
      refreshAudioDevices({ probePermission: true });
      refreshMidiInputs();
    });
    devField.append(devLabel, deviceSelect, devRefreshBtn);

    const presetField = document.createElement('label');
    presetField.className = 'audio-compose-field';
    const presetLabel = document.createElement('span');
    presetLabel.className = 'audio-compose-field-label';
    presetLabel.textContent = 'Preset';
    const presetSelect = document.createElement('select');
    presetSelect.className = 'audio-compose-select';
    presetSelect.setAttribute('aria-label', 'Recording preset');
    for (const [key, spec] of Object.entries(AUDIO_COMPOSE_PRESETS)) {
      const opt = document.createElement('option');
      opt.value = key;
      opt.textContent = spec.label;
      presetSelect.appendChild(opt);
    }
    presetSelect.value = settings.preset;
    presetSelect.addEventListener('change', () => {
      if (AUDIO_COMPOSE_PRESETS[presetSelect.value]) {
        settings.preset = presetSelect.value;
        writeStorage('preset', settings.preset);
      }
    });
    presetField.append(presetLabel, presetSelect);

    const metroField = document.createElement('div');
    metroField.className = 'audio-compose-field audio-compose-metro-field';
    const metroToggle = document.createElement('label');
    metroToggle.className = 'audio-compose-check';
    const metroCheck = document.createElement('input');
    metroCheck.type = 'checkbox';
    metroCheck.checked = settings.metronomeEnabled;
    metroCheck.addEventListener('change', () => {
      settings.metronomeEnabled = metroCheck.checked;
      writeStorage('metronomeEnabled', settings.metronomeEnabled);
      if (state === 'recording') {
        if (settings.metronomeEnabled) startMetronome(true);
        else stopMetronome();
      }
    });
    const metroText = document.createElement('span');
    metroText.textContent = 'Click';
    metroToggle.title = 'Metronome click (audible monitor only — never mixed into the recorded WAV)';
    metroToggle.append(metroCheck, metroText);

    const bpmInput = document.createElement('input');
    bpmInput.type = 'number';
    bpmInput.className = 'audio-compose-bpm';
    bpmInput.min = '40';
    bpmInput.max = '220';
    bpmInput.step = '1';
    bpmInput.value = String(settings.bpm);
    bpmInput.setAttribute('aria-label', 'Metronome BPM');
    bpmInput.title = 'Metronome tempo (40–220 BPM)';
    bpmInput.addEventListener('change', () => {
      settings.bpm = clampBpm(bpmInput.value);
      bpmInput.value = String(settings.bpm);
      writeStorage('bpm', settings.bpm);
    });
    const bpmUnit = document.createElement('span');
    bpmUnit.className = 'audio-compose-bpm-unit';
    bpmUnit.textContent = 'BPM';
    metroField.append(metroToggle, bpmInput, bpmUnit);

    const midiPill = document.createElement('button');
    midiPill.type = 'button';
    midiPill.className = 'audio-compose-midi-pill';
    midiPill.hidden = true;
    midiPill.addEventListener('click', () => {
      settings.midiEnabled = !settings.midiEnabled;
      writeStorage('midiEnabled', settings.midiEnabled);
      renderMidiPill();
    });

    settingsRow.append(devField, presetField, metroField, midiPill);
    trayEl.append(mainRow, settingsRow);

    ui = {
      configHead,
      liveBar,
      failedBar,
      failedMsg,
      failedDetail,
      failedAudio,
      failedRetryBtn,
      failedAttachWavOnlyBtn,
      failedSaveWavBtn,
      failedSaveMidiBtn,
      failedDiscardBtn,
      recDot,
      timerEl,
      waveCanvas,
      meterFill,
      clipLed,
      dbEl,
      pauseBtn,
      stopBtn,
      retakeBtn,
      cancelBtn,
      gearBtn,
      settingsRow,
      deviceSelect,
      presetSelect,
      metroCheck,
      bpmInput,
      midiPill,
    };

    renderDeviceSelect();
    renderMidiPill();
  }

  function renderTrayState() {
    const isLive = state === 'recording' || state === 'paused';
    const isFailed = state === 'failed' && Boolean(failedTake);
    const isVisible = state !== 'idle';

    if (recordBtn) {
      recordBtn.classList.toggle('recording', state === 'recording' || state === 'starting');
      recordBtn.classList.toggle('paused', state === 'paused');
      recordBtn.classList.toggle('config-open', state === 'config');
      recordBtn.classList.toggle('has-failed', isFailed);
      recordBtn.setAttribute('aria-pressed', isLive ? 'true' : 'false');
    }

    if (!trayEl) return;
    trayEl.hidden = !isVisible;
    if (!isVisible) return;

    ensureTrayBuilt();
    trayEl.dataset.state = state;

    const showConfigHead = state === 'config';
    const showFailedBar = isFailed;
    const showLiveBar = !showConfigHead && !showFailedBar;
    ui.configHead.hidden = !showConfigHead;
    ui.failedBar.hidden = !showFailedBar;
    ui.liveBar.hidden = !showLiveBar;
    ui.settingsRow.hidden = !(showConfigHead || (!showFailedBar && settingsOpen));
    ui.gearBtn.setAttribute('aria-expanded', settingsOpen ? 'true' : 'false');
    ui.gearBtn.classList.toggle('active', settingsOpen);

    if (showFailedBar) {
      const hasWavUploadedOnly = Boolean(failedTake.wavDescriptor && !failedTake.midDescriptor);
      ui.failedMsg.textContent = hasWavUploadedOnly
        ? 'MIDI upload failed — take kept locally'
        : 'Upload failed — take kept locally';
      const detailParts = [];
      if (failedTake.errorMsg) detailParts.push(failedTake.errorMsg);
      if (failedTake.wavBlob) {
        const durText = formatComposeTimer(failedTake.durationSec);
        detailParts.push(`${durText} · ${formatComposeBytes(failedTake.wavBlob.size)}`);
      }
      ui.failedDetail.textContent = detailParts.join(' · ');
      ui.failedDetail.hidden = detailParts.length === 0;

      const previewUrl = failedTake.wavPreviewUrl || '';
      if (ui.failedAudio.dataset.boundUrl !== previewUrl) {
        ui.failedAudio.src = previewUrl;
        ui.failedAudio.dataset.boundUrl = previewUrl;
      }
      ui.failedAttachWavOnlyBtn.hidden = !hasWavUploadedOnly;
      ui.failedSaveWavBtn.hidden = !failedTake.wavBlob;
      ui.failedSaveMidiBtn.hidden = !failedTake.midiBlob;
    } else if (state !== 'saving') {
      resetFailedAudioPlayer();
    }

    if (state === 'starting') {
      ui.timerEl.textContent = 'Starting…';
      ui.pauseBtn.disabled = true;
      ui.stopBtn.disabled = true;
      ui.retakeBtn.disabled = true;
      ui.cancelBtn.disabled = false;
    } else if (state === 'saving') {
      ui.timerEl.textContent = 'Attaching…';
      ui.pauseBtn.disabled = true;
      ui.stopBtn.disabled = true;
      ui.retakeBtn.disabled = true;
      ui.cancelBtn.disabled = true;
    } else if (isLive) {
      ui.pauseBtn.disabled = false;
      ui.stopBtn.disabled = false;
      ui.retakeBtn.disabled = false;
      ui.cancelBtn.disabled = false;
      ui.pauseBtn.textContent = state === 'paused' ? 'Resume' : 'Pause';
      ui.recDot.classList.toggle('paused', state === 'paused');
      ui.timerEl.textContent = formatLiveTimerReadout();
    }

    // Keep synced with persisted values
    ui.presetSelect.value = settings.preset;
    ui.metroCheck.checked = settings.metronomeEnabled;
    ui.bpmInput.value = String(settings.bpm);
    renderMidiPill();
  }

  // ── Wiring & shortcuts ──
  function handleRecordButtonClick(e) {
    e.preventDefault();
    if (e.shiftKey) {
      openConfigMode();
      return;
    }
    if (state === 'failed') {
      toast('info', 'Retry, save, or discard the kept take before recording a new one.');
      return;
    }
    if (state === 'idle' || state === 'config') {
      startRecording();
    } else if (state === 'recording' || state === 'paused') {
      stopAndAttach();
    }
  }

  function handleRecordButtonContextMenu(e) {
    e.preventDefault();
    openConfigMode();
  }

  function handleGlobalKeyDown(e) {
    // Capture-phase Escape: cancel active take or close config tray before composer collapses
    if (e.key === 'Escape') {
      if (state === 'recording' || state === 'paused' || state === 'starting') {
        e.preventDefault();
        e.stopPropagation();
        cancelRecording();
        return;
      }
      if (state === 'config') {
        e.preventDefault();
        e.stopPropagation();
        state = 'idle';
        settingsOpen = false;
        renderTrayState();
        return;
      }
    }

    // Alt+R (Option+R on macOS produces e.key === '®', so match e.code === 'KeyR' too)
    if (
      e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey &&
      (e.code === 'KeyR' || String(e.key || '').toLowerCase() === 'r')
    ) {
      // Do not hijack Alt+R inside xterm interactive shells
      if (e.target && typeof e.target.closest === 'function' && e.target.closest('.xterm')) {
        return;
      }
      e.preventDefault();
      e.stopPropagation();
      if (state === 'failed') {
        toast('info', 'Retry, save, or discard the kept take before recording a new one.');
      } else if (state === 'idle' || state === 'config') {
        startRecording();
      } else if (state === 'recording' || state === 'paused') {
        stopAndAttach();
      }
    }
  }

  function wireAudioCompose() {
    if (wired) return;
    recordBtn = document.getElementById('audio-record-btn');
    trayEl = document.getElementById('audio-compose-tray');
    if (!recordBtn || !trayEl) return;
    wired = true;

    recordBtn.addEventListener('click', handleRecordButtonClick);
    recordBtn.addEventListener('contextmenu', handleRecordButtonContextMenu);
    document.addEventListener('keydown', handleGlobalKeyDown, true);

    if (navigator.mediaDevices && typeof navigator.mediaDevices.addEventListener === 'function') {
      navigator.mediaDevices.addEventListener('devicechange', refreshAudioDevices);
    }

    window.addEventListener('beforeunload', () => {
      teardownCaptureResources();
      if (failedTake) {
        revokeFailedTakePreview(failedTake);
      }
      for (const entry of localAudioPreviews.values()) {
        if (entry && entry.objectUrl) {
          try { URL.revokeObjectURL(entry.objectUrl); } catch (_) {}
        }
      }
      localAudioPreviews.clear();
    });
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', wireAudioCompose, { once: true });
  } else {
    wireAudioCompose();
  }

  window.audioCompose = {
    start: startRecording,
    stop: stopAndAttach,
    cancel: cancelRecording,
    toggleConfig: openConfigMode,
    getState: () => state,
    encodeWavBlob,
    encodeMidiBlob,
    resampleChannel,
  };
}
