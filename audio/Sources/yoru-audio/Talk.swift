// `yoru-audio talk`: the Mac as Yoru's ears and voice, for the Yoru in the
// notch (docs/notch.md). One AVAudioEngine with Apple's voice processing on,
// so the microphone hears the user without Yoru's own voice from the
// speakers, and the user can talk over him as on the board.
//
// Commands on stdin, one JSON object a line:
//   {"cmd": "start"}               engine on (the microphone indicator lights)
//   {"cmd": "stop"}                engine off, anything queued dropped
//   {"cmd": "mic", "on": bool}     send what the microphone hears, or not
//   {"cmd": "play", "pcm": b64}    queue 16 kHz mono 16-bit PCM to play
//   {"cmd": "mark", "id": n}       say `played` once what is queued so far is heard
//   {"cmd": "flush"}               drop what is queued and playing
// Events on stdout: `ready` once the engine runs, `audio` with 32 ms of
// 16 kHz mono 16-bit PCM (base64) while the microphone is on, `played`
// for a mark, `error` (`fatal` when the engine wouldn't start). Closing
// stdin ends it, after starting again the music it paused (Media.swift).
// Speech queued when the engine stops on its own (a device change) is
// queued again once it runs, so a reply is never lost to it.

import AVFoundation
import Foundation

final class Talk {
    /// What the board speaks and hears: 16 kHz mono.
    static let rate = 16000.0
    /// 32 ms, as the board's frames.
    static let frame = 512

    private let engine = AVAudioEngine()
    private let player = AVAudioPlayerNode()
    private let speech = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: rate, channels: 1, interleaved: false)!
    private let wire = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: rate, channels: 1, interleaved: true)!
    private var converter: AVAudioConverter?
    private var mono: AVAudioFormat?
    private let lock = NSLock()
    private var listening = false
    private var pending: [Int16] = []
    private var running = false
    /// Other apps' media was paused at start, to be started again at the end.
    private var paused = false
    /// Where commands run; the engine's notifications are sent here too.
    private let queue: DispatchQueue
    private var watching = false
    /// Speech queued and not heard yet, in order, with the marks among it:
    /// when the engine stops on its own (its device changed, often right
    /// after starting), the player drops what it had, so it is queued again.
    /// Touched only on `queue`.
    private var queued: [Queued] = []
    private var nextQueued = 0
    /// Bumped when the player is stopped: what it reports of the buffers
    /// it had before then is ignored.
    private var generation = 0

    private struct Queued {
        let id: Int
        let buffer: AVAudioPCMBuffer
        /// A `mark`: `played` with this id once heard.
        let mark: Int?
    }

    init(queue: DispatchQueue) {
        self.queue = queue
    }

    func handle(_ command: [String: Any]) {
        switch command["cmd"] as? String {
        case "start": start()
        case "stop": stop()
        case "mic":
            lock.lock()
            listening = command["on"] as? Bool ?? false
            pending.removeAll()
            lock.unlock()
        case "play":
            guard let text = command["pcm"] as? String, let data = Data(base64Encoded: text) else { return }
            play(data)
        case "mark":
            let id = command["id"] as? Int ?? 0
            guard running, let marker = AVAudioPCMBuffer(pcmFormat: speech, frameCapacity: 1) else {
                emit(["event": "played", "id": id])
                return
            }
            marker.frameLength = 1
            enqueue(marker, mark: id)
        case "flush":
            guard running else { return }
            drop()
            player.play()
        default:
            emit(["event": "error", "message": "talk: unknown command"])
        }
    }

    private func start() {
        guard !running else {
            emit(["event": "ready"])
            return
        }
        askMicrophone()
        // Before the microphone opens: on Bluetooth headphones it switches
        // them to their call mode, and the music would go muffled.
        if !paused { paused = Media.pauseOthers() }
        // The output side has to exist before voice processing goes on, or
        // the output unit fails to initialize when the engine starts
        // (AVAudioEngine error -10875).
        _ = engine.outputNode
        _ = engine.mainMixerNode
        let input = engine.inputNode
        do {
            try input.setVoiceProcessingEnabled(true)
        } catch {
            emit(["event": "error", "message": "echo cancelling: \(error.localizedDescription)"])
        }
        // Voice processing ducks every other sound by default: music would
        // drop each time Yoru listens.
        input.voiceProcessingOtherAudioDuckingConfiguration = .init(enableAdvancedDucking: false, duckingLevel: .min)
        if player.engine == nil {
            engine.attach(player)
            engine.connect(player, to: engine.mainMixerNode, format: speech)
        }
        if !watching {
            // Voice processing reshapes the audio device, and so do headphones
            // coming and going: the engine then stops on its own, often right
            // after starting, and the microphone went mute until the helper
            // ended. It is started again each time.
            watching = true
            NotificationCenter.default.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil) { [weak self] _ in
                guard let self else { return }
                self.queue.async { self.restart() }
            }
        }
        do {
            try connect()
        } catch {
            emit(["event": "error", "message": "the microphone: \(error.localizedDescription)", "fatal": true])
            return
        }
        running = true
        emit(["event": "ready"])
    }

    /// The microphone's tap, for the input as it is now, and the engine on.
    private func connect() throws {
        let input = engine.inputNode
        input.removeTap(onBus: 0)
        // With voice processing the input has several channels (9 on a
        // MacBook Pro): the first is the cleaned-up voice, the rest are the
        // raw microphones. Only the first is converted.
        let format = input.outputFormat(forBus: 0)
        mono = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: format.sampleRate, channels: 1, interleaved: false)
        converter = mono.flatMap { AVAudioConverter(from: $0, to: wire) }
        input.installTap(onBus: 0, bufferSize: 1024, format: format) { [weak self] buffer, _ in self?.heard(buffer) }
        do {
            engine.prepare()
            try engine.start()
        } catch {
            input.removeTap(onBus: 0)
            throw error
        }
        player.play()
    }

    /// The engine stopped itself (its device changed): on again, as it was.
    private func restart() {
        guard running, !engine.isRunning else { return }
        let unheard = queued
        drop()
        do {
            try connect()
        } catch {
            emit(["event": "error", "message": "the microphone stopped: \(error.localizedDescription)"])
            return
        }
        // What wasn't heard yet is said now (the buffer cut off, from its start).
        for q in unheard { schedule(q) }
    }

    /// Queue `buffer` to play; with `mark`, a `played` once it's heard.
    private func enqueue(_ buffer: AVAudioPCMBuffer, mark: Int? = nil) {
        let q = Queued(id: nextQueued, buffer: buffer, mark: mark)
        nextQueued &+= 1
        schedule(q)
    }

    private func schedule(_ q: Queued) {
        queued.append(q)
        let generation = self.generation
        player.scheduleBuffer(q.buffer, completionCallbackType: .dataPlayedBack) { [weak self] _ in
            guard let self else { return }
            self.queue.async { self.playedBack(q, generation) }
        }
    }

    /// The player played `q` (or dropped it, if stopped since `generation`).
    private func playedBack(_ q: Queued, _ generation: Int) {
        guard generation == self.generation, let i = queued.firstIndex(where: { $0.id == q.id }) else { return }
        queued.remove(at: i)
        if let mark = q.mark { emit(["event": "played", "id": mark]) }
    }

    /// The player stopped and everything queued forgotten.
    private func drop() {
        generation &+= 1
        queued.removeAll()
        player.stop()
    }

    /// Engine off and the paused media playing again: the helper ends.
    func finish() {
        stop()
        if paused {
            Media.resume()
            paused = false
        }
    }

    private func stop() {
        guard running else { return }
        drop()
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        running = false
        lock.lock()
        pending.removeAll()
        lock.unlock()
    }

    private func heard(_ buffer: AVAudioPCMBuffer) {
        lock.lock()
        let on = listening
        lock.unlock()
        guard on, let converter, let mono, let source = buffer.floatChannelData,
              let first = AVAudioPCMBuffer(pcmFormat: mono, frameCapacity: buffer.frameLength), let into = first.floatChannelData else { return }
        into[0].update(from: source[0], count: Int(buffer.frameLength))
        first.frameLength = buffer.frameLength
        let ratio = Talk.rate / buffer.format.sampleRate
        let capacity = AVAudioFrameCount(Double(buffer.frameLength) * ratio) + 32
        guard let out = AVAudioPCMBuffer(pcmFormat: wire, frameCapacity: capacity) else { return }
        var given = false
        var error: NSError?
        converter.convert(to: out, error: &error) { _, status in
            if given {
                status.pointee = .noDataNow
                return nil
            }
            given = true
            status.pointee = .haveData
            return first
        }
        guard error == nil, let samples = out.int16ChannelData, out.frameLength > 0 else { return }
        lock.lock()
        pending.append(contentsOf: UnsafeBufferPointer(start: samples[0], count: Int(out.frameLength)))
        var frames: [Data] = []
        while pending.count >= Talk.frame {
            frames.append(pending.prefix(Talk.frame).withUnsafeBufferPointer { Data(buffer: $0) })
            pending.removeFirst(Talk.frame)
        }
        lock.unlock()
        for data in frames { emit(["event": "audio", "pcm": data.base64EncodedString()]) }
    }

    private func play(_ data: Data) {
        guard running else { return }
        let count = data.count / 2
        guard count > 0, let buffer = AVAudioPCMBuffer(pcmFormat: speech, frameCapacity: AVAudioFrameCount(count)), let out = buffer.floatChannelData else { return }
        data.withUnsafeBytes { raw in
            let samples = raw.bindMemory(to: Int16.self)
            for i in 0 ..< count { out[0][i] = Float(Int16(littleEndian: samples[i])) / 32768 }
        }
        buffer.frameLength = AVAudioFrameCount(count)
        enqueue(buffer)
    }
}

/// Run `talk` until stdin closes.
func talk() -> Never {
    // Not the main queue: asking for the microphone waits for an answer
    // that macOS may deliver there.
    let queue = DispatchQueue(label: "yoru-audio.talk")
    let session = Talk(queue: queue)
    Thread.detachNewThread {
        while let line = readLine() {
            guard let data = line.data(using: .utf8),
                  let command = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else { continue }
            queue.async { session.handle(command) }
        }
        queue.sync { session.finish() }
        exit(0)
    }
    dispatchMain()
}
