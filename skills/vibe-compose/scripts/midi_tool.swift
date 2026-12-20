#!/usr/bin/env swift
// Zero-dependency macOS CoreAudio / CoreMIDI helper for vibe-composing.
//
// Subcommands:
//   render <in.mid> <out.wav> [--soundfont <path.sf2|.dls>] [--program <0..127>] [--rate <44100>] [--tail <2.5>]
//   devices
//   play   <in.mid> [--device <name-substring>] [--tempo-scale <1.0>]

import AVFoundation
import AudioToolbox
import CoreMIDI
import Foundation

let defaultSoundfont = "/System/Library/Components/CoreAudio.component/Contents/Resources/gs_instruments.dls"

func fail(_ msg: String) -> Never {
    FileHandle.standardError.write(Data(("midi_tool: " + msg + "\n").utf8))
    exit(1)
}

func optionValue(_ args: [String], _ flag: String) -> String? {
    guard let idx = args.firstIndex(of: flag), idx + 1 < args.count else { return nil }
    return args[idx + 1]
}

// ---------------------------------------------------------------------------
// Minimal Standard MIDI File (Format 0/1) parser for `render` length & `play`
// ---------------------------------------------------------------------------
struct MidiEvent {
    let timeSec: Double
    let bytes: [UInt8]
}

struct ParsedMidi {
    let durationSec: Double
    let events: [MidiEvent]
}

func readVarLen(_ data: [UInt8], _ i: inout Int) -> UInt32 {
    var val: UInt32 = 0
    while i < data.count {
        let b = data[i]
        i += 1
        val = (val << 7) | UInt32(b & 0x7F)
        if (b & 0x80) == 0 { break }
    }
    return val
}

func readU16BE(_ d: [UInt8], _ i: Int) -> UInt16 {
    (UInt16(d[i]) << 8) | UInt16(d[i + 1])
}

func readU32BE(_ d: [UInt8], _ i: Int) -> UInt32 {
    (UInt32(d[i]) << 24) | (UInt32(d[i + 1]) << 16) | (UInt32(d[i + 2]) << 8) | UInt32(d[i + 3])
}

func parseMidiFile(url: URL) throws -> ParsedMidi {
    let raw = Array(try Data(contentsOf: url))
    guard raw.count >= 14, String(bytes: raw[0..<4], encoding: .ascii) == "MThd" else {
        throw NSError(domain: "midi_tool", code: 1, userInfo: [NSLocalizedDescriptionKey: "Invalid MIDI header"])
    }
    let headerLen = Int(readU32BE(raw, 4))
    let numTracks = Int(readU16BE(raw, 10))
    let division = readU16BE(raw, 12)
    guard (division & 0x8000) == 0 else {
        throw NSError(domain: "midi_tool", code: 2, userInfo: [NSLocalizedDescriptionKey: "SMPTE timecode not supported"])
    }
    let ticksPerQuarter = Double(division)

    struct RawTickEvent {
        let tick: UInt64
        let order: Int
        let tempoUs: UInt32?
        let bytes: [UInt8]?
    }

    var all: [RawTickEvent] = []
    var offset = 8 + headerLen
    var seqOrder = 0

    for _ in 0..<numTracks {
        guard offset + 8 <= raw.count else { break }
        let chunkId = String(bytes: raw[offset..<(offset + 4)], encoding: .ascii) ?? ""
        let chunkLen = Int(readU32BE(raw, offset + 4))
        let trackStart = offset + 8
        let trackEnd = min(trackStart + chunkLen, raw.count)
        offset = trackEnd
        if chunkId != "MTrk" { continue }

        var i = trackStart
        var tick: UInt64 = 0
        var runningStatus: UInt8 = 0
        while i < trackEnd {
            let delta = readVarLen(raw, &i)
            tick += UInt64(delta)
            guard i < trackEnd else { break }

            var status = raw[i]
            if (status & 0x80) != 0 {
                i += 1
                if status < 0xF0 { runningStatus = status }
            } else {
                status = runningStatus
            }

            if status == 0xFF {
                guard i < trackEnd else { break }
                let metaType = raw[i]; i += 1
                let len = Int(readVarLen(raw, &i))
                if metaType == 0x51 && len == 3 && i + 3 <= trackEnd {
                    let us = (UInt32(raw[i]) << 16) | (UInt32(raw[i + 1]) << 8) | UInt32(raw[i + 2])
                    all.append(RawTickEvent(tick: tick, order: seqOrder, tempoUs: us, bytes: nil))
                    seqOrder += 1
                }
                i = min(i + len, trackEnd)
            } else if status == 0xF0 || status == 0xF7 {
                let len = Int(readVarLen(raw, &i))
                i = min(i + len, trackEnd)
            } else {
                let hi = status & 0xF0
                let dataLen: Int
                switch hi {
                case 0xC0, 0xD0: dataLen = 1
                case 0x80, 0x90, 0xA0, 0xB0, 0xE0: dataLen = 2
                default: dataLen = 0
                }
                guard i + dataLen <= trackEnd else { break }
                var msg: [UInt8] = [status]
                for k in 0..<dataLen { msg.append(raw[i + k]) }
                i += dataLen
                all.append(RawTickEvent(tick: tick, order: seqOrder, tempoUs: nil, bytes: msg))
                seqOrder += 1
            }
        }
    }

    all.sort { $0.tick == $1.tick ? $0.order < $1.order : $0.tick < $1.tick }

    var curTick: UInt64 = 0
    var curSec: Double = 0.0
    var usPerQuarter: Double = 500_000.0
    var out: [MidiEvent] = []

    for ev in all {
        if ev.tick > curTick {
            let dt = Double(ev.tick - curTick)
            curSec += (dt / ticksPerQuarter) * (usPerQuarter / 1_000_000.0)
            curTick = ev.tick
        }
        if let tempo = ev.tempoUs {
            usPerQuarter = Double(tempo)
        } else if let bytes = ev.bytes {
            out.append(MidiEvent(timeSec: curSec, bytes: bytes))
        }
    }

    return ParsedMidi(durationSec: curSec, events: out)
}

// ---------------------------------------------------------------------------
// `render` — offline MIDI -> stereo WAV via AVAudioEngine + AVAudioUnitSampler
// ---------------------------------------------------------------------------
func cmdRender(_ args: [String]) {
    guard args.count >= 2 else {
        fail("usage: midi_tool.swift render <in.mid> <out.wav> [--soundfont <path>] [--program <0..127>] [--rate <44100>] [--tail <2.5>]")
    }
    let midiURL = URL(fileURLWithPath: args[0])
    let outURL = URL(fileURLWithPath: args[1])
    let sfPath = optionValue(args, "--soundfont") ?? defaultSoundfont
    let program = UInt8(Int(optionValue(args, "--program") ?? "0") ?? 0)
    let sampleRate = Double(optionValue(args, "--rate") ?? "44100") ?? 44100.0
    let tailSec = Double(optionValue(args, "--tail") ?? "2.5") ?? 2.5

    let parsed: ParsedMidi
    do {
        parsed = try parseMidiFile(url: midiURL)
    } catch {
        fail("failed to parse MIDI: \(error.localizedDescription)")
    }

    let engine = AVAudioEngine()
    let sampler = AVAudioUnitSampler()
    let reverb = AVAudioUnitReverb()
    reverb.loadFactoryPreset(.mediumHall)
    reverb.wetDryMix = 18

    engine.attach(sampler)
    engine.attach(reverb)

    guard let format = AVAudioFormat(standardFormatWithSampleRate: sampleRate, channels: 2) else {
        fail("failed to create stereo audio format")
    }
    engine.connect(sampler, to: reverb, format: format)
    engine.connect(reverb, to: engine.mainMixerNode, format: format)

    let maxFrames: AVAudioFrameCount = 4096
    do {
        try engine.enableManualRenderingMode(.offline, format: format, maximumFrameCount: maxFrames)
        try engine.start()
        try sampler.loadSoundBankInstrument(
            at: URL(fileURLWithPath: sfPath),
            program: program,
            bankMSB: UInt8(kAUSampler_DefaultMelodicBankMSB),
            bankLSB: UInt8(kAUSampler_DefaultBankLSB)
        )
    } catch {
        fail("CoreAudio offline setup failed: \(error.localizedDescription)")
    }

    let fm = FileManager.default
    var isDir: ObjCBool = false
    if fm.fileExists(atPath: outURL.path, isDirectory: &isDir), isDir.boolValue {
        fail("output path is a directory, refusing to overwrite: \(outURL.path)")
    }
    if midiURL.resolvingSymlinksInPath().standardizedFileURL == outURL.resolvingSymlinksInPath().standardizedFileURL {
        fail("output path resolves to the same file as input MIDI: \(outURL.path)")
    }
    let outDir = outURL.deletingLastPathComponent()
    let tmpURL = outDir.appendingPathComponent(".\(outURL.lastPathComponent).tmp-\(ProcessInfo.processInfo.processIdentifier)-\(UUID().uuidString).wav")

    let wavSettings: [String: Any] = [
        AVFormatIDKey: kAudioFormatLinearPCM,
        AVSampleRateKey: sampleRate,
        AVNumberOfChannelsKey: 2,
        AVLinearPCMBitDepthKey: 16,
        AVLinearPCMIsFloatKey: false,
        AVLinearPCMIsBigEndianKey: false,
    ]
    let totalDuration = parsed.durationSec + tailSec
    let totalFrames = AVAudioFramePosition(ceil(totalDuration * sampleRate))
    let events = parsed.events

    do {
        var outFile: AVAudioFile? = try AVAudioFile(
            forWriting: tmpURL,
            settings: wavSettings,
            commonFormat: .pcmFormatFloat32,
            interleaved: false
        )
        guard let buffer = AVAudioPCMBuffer(pcmFormat: engine.manualRenderingFormat, frameCapacity: maxFrames) else {
            try? fm.removeItem(at: tmpURL)
            fail("failed to allocate render buffer")
        }

        var renderedFrames: AVAudioFramePosition = 0
        var evIdx = 0
        // Render in small blocks (256 frames ~= 5.8ms) for crisp note/pedal timing.
        let blockSize: AVAudioFrameCount = 256
        while renderedFrames < totalFrames {
            let nowSec = Double(renderedFrames) / sampleRate
            while evIdx < events.count && events[evIdx].timeSec <= nowSec {
                let b = events[evIdx].bytes
                if !b.isEmpty {
                    let status = b[0]
                    let d1: UInt8 = b.count > 1 ? b[1] : 0
                    let d2: UInt8 = b.count > 2 ? b[2] : 0
                    let hi = status & 0xF0
                    let ch = status & 0x0F
                    switch hi {
                    case 0x90:
                        if d2 > 0 { sampler.startNote(d1, withVelocity: d2, onChannel: ch) }
                        else { sampler.stopNote(d1, onChannel: ch) }
                    case 0x80:
                        sampler.stopNote(d1, onChannel: ch)
                    case 0xB0:
                        sampler.sendController(d1, withValue: d2, onChannel: ch)
                    case 0xC0:
                        sampler.sendProgramChange(d1, onChannel: ch)
                    case 0xE0:
                        let bend = UInt16(d1) | (UInt16(d2) << 7)
                        sampler.sendPitchBend(bend, onChannel: ch)
                    default:
                        break
                    }
                }
                evIdx += 1
            }

            let framesToRender = AVAudioFrameCount(min(AVAudioFramePosition(blockSize), totalFrames - renderedFrames))
            let status = try engine.renderOffline(framesToRender, to: buffer)
            switch status {
            case .success:
                try outFile!.write(from: buffer)
                renderedFrames += AVAudioFramePosition(buffer.frameLength)
            case .insufficientDataFromInputNode:
                break
            case .cannotDoInCurrentContext:
                continue
            case .error:
                throw NSError(domain: "midi_tool", code: 3, userInfo: [NSLocalizedDescriptionKey: "offline render error"])
            @unknown default:
                throw NSError(domain: "midi_tool", code: 4, userInfo: [NSLocalizedDescriptionKey: "unknown render status"])
            }
        }

        // Flush and close AVAudioFile header before atomic publish.
        outFile = nil
        engine.stop()

        if fm.fileExists(atPath: outURL.path, isDirectory: &isDir) {
            if isDir.boolValue {
                throw NSError(domain: "midi_tool", code: 5, userInfo: [NSLocalizedDescriptionKey: "output path became a directory"])
            }
            _ = try fm.replaceItemAt(outURL, withItemAt: tmpURL)
        } else {
            try fm.moveItem(at: tmpURL, to: outURL)
        }
    } catch {
        engine.stop()
        try? fm.removeItem(at: tmpURL)
        fail("render failed: \(error.localizedDescription)")
    }
    let info: [String: Any] = [
        "output": outURL.path,
        "duration_sec": (totalDuration * 100).rounded() / 100,
        "sample_rate": Int(sampleRate),
        "events": events.count,
        "soundfont": sfPath,
    ]
    if let json = try? JSONSerialization.data(withJSONObject: info),
       let text = String(data: json, encoding: .utf8) {
        print(text)
    }
}

// ---------------------------------------------------------------------------
// `devices` — list CoreMIDI sources and destinations as JSON
// ---------------------------------------------------------------------------
func midiEndpointName(_ ep: MIDIEndpointRef) -> String {
    var cfName: Unmanaged<CFString>?
    if MIDIObjectGetStringProperty(ep, kMIDIPropertyDisplayName, &cfName) == noErr,
       let name = cfName?.takeRetainedValue() as String? {
        return name
    }
    if MIDIObjectGetStringProperty(ep, kMIDIPropertyName, &cfName) == noErr,
       let name = cfName?.takeRetainedValue() as String? {
        return name
    }
    return "Unknown MIDI Device"
}

func cmdDevices() {
    var inputs: [[String: Any]] = []
    for idx in 0..<MIDIGetNumberOfSources() {
        let ep = MIDIGetSource(idx)
        inputs.append(["index": idx, "name": midiEndpointName(ep)])
    }
    var outputs: [[String: Any]] = []
    for idx in 0..<MIDIGetNumberOfDestinations() {
        let ep = MIDIGetDestination(idx)
        outputs.append(["index": idx, "name": midiEndpointName(ep)])
    }
    let payload: [String: Any] = ["inputs": inputs, "outputs": outputs]
    if let data = try? JSONSerialization.data(withJSONObject: payload, options: [.prettyPrinted]),
       let str = String(data: data, encoding: .utf8) {
        print(str)
    }
}

// ---------------------------------------------------------------------------
// `play` — stream MIDI in real time to a CoreMIDI destination (e.g. Roland LX708)
// ---------------------------------------------------------------------------
func sendMidiBytes(port: MIDIPortRef, dest: MIDIEndpointRef, bytes: [UInt8]) {
    var packetList = MIDIPacketList()
    let packet = MIDIPacketListInit(&packetList)
    _ = bytes.withUnsafeBufferPointer { ptr in
        MIDIPacketListAdd(&packetList, MemoryLayout<MIDIPacketList>.size, packet, 0, ptr.count, ptr.baseAddress!)
    }
    MIDISend(port, dest, &packetList)
}

func cmdPlay(_ args: [String]) {
    guard !args.isEmpty else {
        fail("usage: midi_tool.swift play <in.mid> [--device <substring>] [--tempo-scale <1.0>]")
    }
    let midiURL = URL(fileURLWithPath: args[0])
    let filter = optionValue(args, "--device")?.lowercased()
    let tempoScale = max(0.2, Double(optionValue(args, "--tempo-scale") ?? "1.0") ?? 1.0)

    let count = MIDIGetNumberOfDestinations()
    guard count > 0 else {
        fail("no CoreMIDI output destinations found (is your piano/IAC driver connected?)")
    }
    var chosen: MIDIEndpointRef?
    var chosenName = ""
    for idx in 0..<count {
        let ep = MIDIGetDestination(idx)
        let name = midiEndpointName(ep)
        if let f = filter {
            if name.lowercased().contains(f) {
                chosen = ep
                chosenName = name
                break
            }
        } else {
            chosen = ep
            chosenName = name
            break
        }
    }
    guard let dest = chosen else {
        fail("no MIDI destination matching '\(filter ?? "")'")
    }

    let parsed: ParsedMidi
    do {
        parsed = try parseMidiFile(url: midiURL)
    } catch {
        fail("failed to parse MIDI: \(error.localizedDescription)")
    }

    var client = MIDIClientRef()
    var outPort = MIDIPortRef()
    guard MIDIClientCreate("IntendantMidiTool" as CFString, nil, nil, &client) == noErr,
          MIDIOutputPortCreate(client, "Out" as CFString, &outPort) == noErr else {
        fail("failed to initialize CoreMIDI output port")
    }

    let start = DispatchTime.now().uptimeNanoseconds
    for ev in parsed.events {
        let targetNs = UInt64((ev.timeSec / tempoScale) * 1_000_000_000.0)
        let now = DispatchTime.now().uptimeNanoseconds
        if now < start + targetNs {
            let sleepUs = UInt32(min(UInt64(UInt32.max), (start + targetNs - now) / 1000))
            usleep(sleepUs)
        }
        sendMidiBytes(port: outPort, dest: dest, bytes: ev.bytes)
    }
    // Brief settle + all-notes-off / damper-up safety release
    usleep(300_000)
    for ch: UInt8 in 0..<16 {
        sendMidiBytes(port: outPort, dest: dest, bytes: [0xB0 | ch, 64, 0])
        sendMidiBytes(port: outPort, dest: dest, bytes: [0xB0 | ch, 123, 0])
    }
    MIDIPortDispose(outPort)
    MIDIClientDispose(client)
    print("{\"played\":\"\(midiURL.path)\",\"device\":\"\(chosenName)\",\"events\":\(parsed.events.count)}")
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------
let cliArgs = Array(CommandLine.arguments.dropFirst())
guard let sub = cliArgs.first else {
    fail("subcommands: render | devices | play")
}
let rest = Array(cliArgs.dropFirst())
switch sub {
case "render": cmdRender(rest)
case "devices": cmdDevices()
case "play": cmdPlay(rest)
default: fail("unknown subcommand '\(sub)' (expected: render | devices | play)")
}
