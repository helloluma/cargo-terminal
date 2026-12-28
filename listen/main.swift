// listen: Cargo's recorder. Apple's on-device speech engine (SpeechAnalyzer) turns audio into text.
//   listen           records the default microphone until Control-C (Cargo's Stop sends it), or
//                    until whatever started it goes away, then saves ~/Desktop/Recordings/<date time>.m4a
//                    and .txt (the text is written as it is heard). Each line printed is also what
//                    Cargo shows under the button, so they stay short.
//   listen FILE...   writes FILE.txt beside each audio file, such as a phone recording
//   listen --inputs  lists every input the Mac can record from, for Cargo's input menu
//   listen --meter   writes what the input hears to LISTEN_LEVEL ten times a second, recording nothing
//   listen --call PID   the same for a voice call in the Claude Code with that process id: "<you> <claude> <1
//                    once connected>", until the call is over (exits 0)
//   listen --key     exits 0 when there is an AssemblyAI key on this Mac
//   (LISTEN_DEVICE and LISTEN_CHANNEL, set by Cargo, pick the device and its input; the Mac's default otherwise)
// When more than one voice is heard, each saved line says who: `[0:09] Speaker 2: ...` (FluidAudio,
// on this Mac; Apple's speech framework cannot tell voices apart).
// With LISTEN_ASSEMBLY (the switch in Cargo's cog menu, or `LISTEN_ASSEMBLY=1 listen FILE`) the finished
// audio is also sent to AssemblyAI, and its text is what the .txt keeps. Without it nothing leaves this Mac.
import AVFoundation
import CoreAudio
import FluidAudio
import Speech

setvbuf(stdout, nil, _IOLBF, 0)

/// `[m:ss]`, or `[h:mm:ss]` past an hour.
func clock(_ seconds: Double) -> String {
    let s = max(0, Int(seconds))
    return s >= 3600 ? String(format: "[%d:%02d:%02d]", s / 3600, s / 60 % 60, s % 60)
                     : String(format: "[%d:%02d]", s / 60, s % 60)
}

/// Turns any PCM buffer into one format, keeping its converter between calls. One caller thread at a time.
final class Resampler {
    let target: AVAudioFormat
    private var converter: AVAudioConverter?

    init(to target: AVAudioFormat) { self.target = target }

    func convert(_ buffer: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        if buffer.format == target { return buffer }
        if converter?.inputFormat != buffer.format { converter = AVAudioConverter(from: buffer.format, to: target) }
        let capacity = AVAudioFrameCount(Double(buffer.frameLength) * target.sampleRate / buffer.format.sampleRate) + 64
        guard let converter, let out = AVAudioPCMBuffer(pcmFormat: target, frameCapacity: capacity) else { return nil }
        var given = false
        var error: NSError?
        converter.convert(to: out, error: &error) { _, status in
            if given { status.pointee = .noDataNow; return nil }
            given = true
            status.pointee = .haveData
            return buffer
        }
        return error == nil && out.frameLength > 0 ? out : nil
    }
}

/// A phrase and where it sits in the audio.
struct Phrase {
    let start: Double
    let end: Double
    let text: String
}

final class Transcriber {
    /// Every phrase heard, complete once `finish` returns.
    private(set) var phrases: [Phrase] = []
    private var continuation: AsyncStream<AnalyzerInput>.Continuation?
    private var analyzer: SpeechAnalyzer?
    private var resampler: Resampler?
    private var reading: Task<Void, Never>?

    /// `onLine` gets each finished phrase, stamped with where it starts in the audio. `onDraft`, for the mic,
    /// gets Apple's guess at the words still being said ("" once they are final), the way Voice Memos shows
    /// them, and asks for fast results: a phrase lands about a second after it is said instead of 2 to 17,
    /// as accurate as the default on a real hour-long meeting (both timed 12/15/2026). Files keep the default.
    func start(onDraft: ((String) -> Void)? = nil, onLine: @escaping (String) -> Void) async throws {
        let english = Locale(identifier: "en-US")
        let preset = SpeechTranscriber.Preset.transcription
        let module = SpeechTranscriber(locale: await SpeechTranscriber.supportedLocale(equivalentTo: english) ?? english,
                                       transcriptionOptions: preset.transcriptionOptions,
                                       reportingOptions: preset.reportingOptions.union(onDraft == nil ? [] : [.fastResults, .volatileResults]),
                                       attributeOptions: preset.attributeOptions)
        if await AssetInventory.status(forModules: [module]) < .installed,
           let install = try await AssetInventory.assetInstallationRequest(supporting: [module]) {
            print("Getting Apple's English speech model (one time)...")
            try await install.downloadAndInstall()
        }
        resampler = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [module]).map(Resampler.init)
        let (stream, continuation) = AsyncStream<AnalyzerInput>.makeStream()
        self.continuation = continuation
        let analyzer = SpeechAnalyzer(modules: [module])
        self.analyzer = analyzer
        reading = Task {
            do {
                for try await result in module.results {
                    let text = String(result.text.characters).trimmingCharacters(in: .whitespacesAndNewlines)
                    guard result.isFinal else { onDraft?(text); continue }
                    if !text.isEmpty {
                        phrases.append(Phrase(start: result.range.start.seconds, end: result.range.end.seconds, text: text))
                        onLine("\(clock(result.range.start.seconds)) \(text)")
                    }
                    onDraft?("")
                }
            } catch { print("Speech stopped: \(error.localizedDescription)") }
        }
        try await analyzer.start(inputSequence: stream)
    }

    /// Any PCM buffer in; converted to the format the speech model wants. One caller thread at a time.
    func feed(_ buffer: AVAudioPCMBuffer) {
        if let out = resampler?.convert(buffer) { continuation?.yield(AnalyzerInput(buffer: out)) }
    }

    /// Waits until every phrase has been handed to `onLine`.
    func finish() async {
        continuation?.finish()
        try? await analyzer?.finalizeAndFinishThroughEndOfInput()
        await reading?.value
    }
}

/// Runs `work` with stdout and stderr sent nowhere: FluidAudio prints timing notes ("[Profiling] ...")
/// that Cargo's panel would show as phrases.
func quietly<T>(_ work: () async throws -> T) async rethrows -> T {
    fflush(stdout)
    fflush(stderr)
    let (out, err, null) = (dup(1), dup(2), open("/dev/null", O_WRONLY))
    dup2(null, 1)
    dup2(null, 2)
    close(null)
    defer {
        fflush(stdout)
        fflush(stderr)
        dup2(out, 1)
        dup2(err, 2)
        close(out)
        close(err)
    }
    return try await work()
}

/// The phrases as saved lines, each with the voice heard most while it was said, or nil when only one
/// voice was heard or the voices could not be told apart (the lines without names stand then).
func withSpeakers(_ phrases: [Phrase], audio: URL) async -> [String]? {
    guard !phrases.isEmpty else { return nil }
    print("Telling the voices apart...")
    do {
        // shortcut: the whole recording is held as 16 kHz samples (about 230 MB an hour); move to
        // process(audioSource:) if meetings run past a few hours.
        let turns = try await quietly {
            let diarizer = OfflineDiarizerManager(config: OfflineDiarizerConfig())
            try await diarizer.prepareModels() // 21 MB, fetched once, then kept on this Mac
            return try await diarizer.process(audio: try AudioConverter().resampleAudioFile(path: audio.path)).segments
        }
        // Each phrase gets the voice heard most while it was said. A phrase no voice overlaps stays
        // unnamed: guessing the nearest one put one person's line under the other speaker's name
        // (tried 12/15/2026).
        let voices: [String?] = phrases.map { phrase in
            var best: (id: String, overlap: Double)?
            for turn in turns {
                let overlap = min(phrase.end, Double(turn.endTimeSeconds)) - max(phrase.start, Double(turn.startTimeSeconds))
                if overlap > (best?.overlap ?? 0) { best = (turn.speakerId, overlap) }
            }
            return best?.id
        }
        // Counted and numbered by who is heard saying something, so a cough is never Speaker 1.
        var number: [String: Int] = [:]
        for voice in voices.compactMap({ $0 }) where number[voice] == nil { number[voice] = number.count + 1 }
        guard number.count > 1 else { return nil }
        return zip(phrases, voices).map { phrase, voice in
            let who = voice.flatMap { number[$0] }.map { "Speaker \($0): " } ?? ""
            return "\(clock(phrase.start)) \(who)\(phrase.text)"
        }
    } catch {
        print("Could not tell the voices apart (\(error.localizedDescription)), so the lines have no names.")
        return nil
    }
}

/// AssemblyAI's key: ASSEMBLYAI_API_KEY, else the file `assemblyai-key` in Cargo's Application Support
/// folder (an app opened from Finder sees no shell variables), else the one Cue, a dictation app, keeps.
func assemblyKey() -> String? {
    let support = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Application Support")
    let cue = (try? Data(contentsOf: support.appendingPathComponent("Cue/keys.json")))
        .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
    let key = ProcessInfo.processInfo.environment["ASSEMBLYAI_API_KEY"]
        ?? (try? String(contentsOf: support.appendingPathComponent("terminal-beta/assemblyai-key"), encoding: .utf8))
        ?? cue?["assemblyai"] as? String
    return key.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.flatMap { $0.isEmpty ? nil : $0 }
}

/// LISTEN_ASSEMBLY asks for AssemblyAI: `1`, or the path of Cargo's switch file, on while that file is
/// there. Looked at when the recording stops, so the switch can be turned over while it records.
func assemblyWanted() -> Bool {
    guard let ask = ProcessInfo.processInfo.environment["LISTEN_ASSEMBLY"] else { return false }
    return ask == "1" || FileManager.default.fileExists(atPath: ask)
}

/// AssemblyAI's sentences as saved lines, shaped like Apple's: `[0:09] Speaker 2: ...`, the name only
/// when more than one voice was heard, voices numbered in the order they first speak.
func assemblyLines(_ sentences: [[String: Any]]) -> [String] {
    var number: [String: Int] = [:]
    for sentence in sentences {
        if let voice = sentence["speaker"] as? String, number[voice] == nil { number[voice] = number.count + 1 }
    }
    return sentences.compactMap { sentence in
        guard let text = sentence["text"] as? String, let start = sentence["start"] as? Double else { return nil }
        let who = number.count > 1 ? (sentence["speaker"] as? String).flatMap { number[$0] }.map { "Speaker \($0): " } : nil
        return "\(clock(start / 1000)) \(who ?? "")\(text)"
    }
}

/// An answer AssemblyAI itself gave (a refused key, a recording it could not read), as opposed to a
/// connection that dropped.
let assemblyRefusal = "AssemblyAI"

/// Asks for transcript `id` every `seconds` until it is done, for half an hour at most, then gives its
/// lines: nil when it heard no words or is still working. A dropped connection while it works is not
/// an answer, so it asks again; AssemblyAI's own refusal ends it.
func assemblyLines(of id: String, every seconds: Double, call: (String) async throws -> [String: Any]) async throws -> [String]? {
    let deadline = Date().addingTimeInterval(1800)
    while Date() < deadline {
        try await Task.sleep(nanoseconds: UInt64(seconds * 1_000_000_000))
        do {
            guard try await call("transcript/\(id)")["status"] as? String == "completed" else { continue }
            let lines = assemblyLines(try await call("transcript/\(id)/sentences")["sentences"] as? [[String: Any]] ?? [])
            if lines.isEmpty { print("AssemblyAI heard no words in this, so the text is Apple's.") }
            return lines.isEmpty ? nil : lines
        } catch let error as NSError where error.domain != assemblyRefusal {
            continue
        }
    }
    print("AssemblyAI is still working after half an hour, so the text is Apple's.")
    return nil
}

/// The recording as AssemblyAI's newest model hears it, when LISTEN_ASSEMBLY asks for it. The audio is
/// sent to AssemblyAI and deleted there once its text is here. nil, with the reason printed, when
/// there is no key or no answer: the lines heard on this Mac stand.
func assembly(audio: URL) async -> [String]? {
    guard assemblyWanted() else { return nil }
    guard let key = assemblyKey() else {
        print("No AssemblyAI key on this Mac, so the text is Apple's.")
        return nil
    }
    func call(_ path: String, method: String = "GET", json: [String: Any]? = nil, file: URL? = nil) async throws -> [String: Any] {
        var request = URLRequest(url: URL(string: "https://api.assemblyai.com/v2/" + path)!)
        request.setValue(key, forHTTPHeaderField: "Authorization")
        request.httpMethod = json == nil && file == nil ? method : "POST"
        let (data, response): (Data, URLResponse)
        if let file {
            (data, response) = try await URLSession.shared.upload(for: request, fromFile: file)
        } else {
            if let json {
                request.setValue("application/json", forHTTPHeaderField: "Content-Type")
                request.httpBody = try JSONSerialization.data(withJSONObject: json)
            }
            (data, response) = try await URLSession.shared.data(for: request)
        }
        // Busy or down for a moment is not a refusal: the wait for the text asks again.
        if let status = (response as? HTTPURLResponse)?.statusCode, status == 429 || status >= 500 { throw URLError(.badServerResponse) }
        let answer = try JSONSerialization.jsonObject(with: data) as? [String: Any] ?? [:]
        // A refused key, a bad request and a recording it could not read all come back as `error`.
        if let error = answer["error"] as? String { throw NSError(domain: assemblyRefusal, code: 0, userInfo: [NSLocalizedDescriptionKey: error]) }
        return answer
    }
    print("Sending the audio to AssemblyAI for its text...")
    do {
        let upload = try await call("upload", file: audio)
        let job = try await call("transcript", json: ["audio_url": upload["upload_url"] ?? "",
                                                      "speech_models": ["assemblyai-stt-3-7"], "speaker_labels": true])
        guard let id = job["id"] as? String else { throw URLError(.badServerResponse) }
        // An hour of talk comes back in a minute or two.
        var (lines, failure): ([String]?, Error?) = (nil, nil)
        do { lines = try await assemblyLines(of: id, every: 3) { try await call($0) } } catch { failure = error }
        // Its text is on this Mac now, or never will be: the audio and the transcript come off AssemblyAI.
        var deleted = false
        for attempt in 0..<3 where !deleted {
            if attempt > 0 { try? await Task.sleep(nanoseconds: 2_000_000_000) }
            deleted = (try? await call("transcript/\(id)", method: "DELETE")) != nil
        }
        if !deleted { print("AssemblyAI may still hold this recording: deleting transcript \(id) there did not work.") }
        if let failure { throw failure }
        return lines
    } catch {
        print("AssemblyAI did not answer (\(error.localizedDescription)), so the text is Apple's.")
    }
    return nil
}

/// The lines to save in place of the ones heard live: AssemblyAI's when asked for, else Apple's with the voices named.
func finalLines(_ phrases: [Phrase], audio: URL) async -> [String]? {
    if let lines = await assembly(audio: audio) { return lines }
    return await withSpeakers(phrases, audio: audio)
}

func transcribe(files: [String]) async -> Int32 {
    var failed: Int32 = 0
    for path in files {
        let url = URL(fileURLWithPath: path)
        let out = url.deletingPathExtension().appendingPathExtension("txt")
        var lines: [String] = []
        do {
            let file = try AVAudioFile(forReading: url)
            print("\(url.lastPathComponent), \(clock(Double(file.length) / file.fileFormat.sampleRate)) long")
            let transcriber = Transcriber()
            try await transcriber.start { line in lines.append(line); print(line) }
            while file.framePosition < file.length, // reading past the end throws
                  let buffer = AVAudioPCMBuffer(pcmFormat: file.processingFormat, frameCapacity: 16384) {
                try file.read(into: buffer)
                transcriber.feed(buffer)
            }
            await transcriber.finish()
            if let named = await finalLines(transcriber.phrases, audio: url) { lines = named }
            try (lines.joined(separator: "\n") + "\n").write(to: out, atomically: true, encoding: .utf8)
            print("Saved \(out.path)\n")
        } catch {
            failed = 1
            print("Could not read \(path): not found, or not audio this Mac can open.\n")
        }
    }
    return failed
}

/// One property of an audio device (or of the whole Mac), or nil.
func property<T>(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector, _ empty: T,
                 scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal,
                 element: UInt32 = kAudioObjectPropertyElementMain) -> T? {
    var address = AudioObjectPropertyAddress(mSelector: selector, mScope: scope, mElement: element)
    var value = empty
    var size = UInt32(MemoryLayout<T>.size)
    return AudioObjectGetPropertyData(object, &address, 0, nil, &size, &value) == noErr ? value : nil
}

func text(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector,
          scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal, element: UInt32 = kAudioObjectPropertyElementMain) -> String? {
    property(object, selector, nil as Unmanaged<CFString>?, scope: scope, element: element)?.map { $0.takeRetainedValue() as String }
}

/// A property that lists other audio objects.
func objects(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector,
             scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal) -> [AudioObjectID] {
    var address = AudioObjectPropertyAddress(mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(object, &address, 0, nil, &size) == noErr, size > 0 else { return [] }
    var ids = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
    guard AudioObjectGetPropertyData(object, &address, 0, nil, &size, &ids) == noErr else { return [] }
    return ids
}

struct InputDevice {
    let id: AudioObjectID
    let uid: String
    let name: String
    /// Each input's own name ("A MIC/LINE/HIZ 1"), or "Input 3" where the device gives none.
    let inputs: [String]
}

/// Every device the Mac can record from, in the order the Mac lists them.
func inputDevices() -> [InputDevice] {
    let mac = AudioObjectID(kAudioObjectSystemObject)
    return objects(mac, kAudioHardwarePropertyDevices).compactMap { id in
        var streams = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyStreamConfiguration,
                                                 mScope: kAudioDevicePropertyScopeInput, mElement: kAudioObjectPropertyElementMain)
        var bytes: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(id, &streams, 0, nil, &bytes) == noErr, bytes > 0 else { return nil }
        let list = UnsafeMutableRawPointer.allocate(byteCount: Int(bytes), alignment: 16)
        defer { list.deallocate() }
        guard AudioObjectGetPropertyData(id, &streams, 0, nil, &bytes, list) == noErr else { return nil }
        let count = UnsafeMutableAudioBufferListPointer(list.assumingMemoryBound(to: AudioBufferList.self))
            .reduce(0) { $0 + Int($1.mNumberChannels) }
        guard count > 0, let uid = text(id, kAudioDevicePropertyDeviceUID) else { return nil }
        let inputs = (1...count).map { n in
            let own = text(id, kAudioObjectPropertyElementName, scope: kAudioDevicePropertyScopeInput, element: UInt32(n)) ?? ""
            return own.trimmingCharacters(in: .whitespaces).isEmpty ? "Input \(n)" : own
        }
        return InputDevice(id: id, uid: uid, name: text(id, kAudioObjectPropertyName) ?? uid, inputs: inputs)
    }
}

/// `listen --inputs`: one line per input, tab-separated: device id, input number (from 1), device name,
/// input name, then `default` on the first input of the Mac's default device.
func listInputs() -> Int32 {
    let preferred = property(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultInputDevice, AudioObjectID(0))
    for device in inputDevices() {
        for (index, input) in device.inputs.enumerated() {
            let clean = { (s: String) in s.replacingOccurrences(of: "\t", with: " ").replacingOccurrences(of: "\n", with: " ") }
            print([device.uid, String(index + 1), clean(device.name), clean(input),
                   device.id == preferred && index == 0 ? "default" : ""].joined(separator: "\t"))
        }
    }
    return 0
}

/// Points the recorder at the device with this id, or at the Mac's default input when it is not
/// connected or would not take it (false then): once a device is set, the unit no longer follows the default.
func use(_ uid: String, for input: AVAudioInputNode) -> Bool {
    if let id = inputDevices().first(where: { $0.uid == uid })?.id, point(input, at: id) { return true }
    if let preferred = property(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultInputDevice, AudioObjectID(0)) {
        _ = point(input, at: preferred)
    }
    return false
}

/// Sets the unit's device only when it differs: setting it reconfigures the engine, which would
/// post another configuration change.
func point(_ input: AVAudioInputNode, at id: AudioObjectID) -> Bool {
    guard let au = input.audioUnit else { return false }
    if current(input) == id { return true }
    var id = id
    AudioUnitSetProperty(au, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &id,
                         UInt32(MemoryLayout<AudioObjectID>.size))
    return current(input) == id
}

func current(_ input: AVAudioInputNode) -> AudioObjectID? {
    guard let au = input.audioUnit else { return nil }
    var id = AudioObjectID(0)
    var size = UInt32(MemoryLayout<AudioObjectID>.size)
    return AudioUnitGetProperty(au, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &id, &size) == noErr ? id : nil
}

/// Narrows the input to one channel (from 1; the first when the device has fewer), mono: a fresh engine
/// on the 42-channel studio interface otherwise records silence (the same fix as Cue's recorder).
func oneChannel(_ input: AVAudioInputNode, _ channel: Int) {
    guard let au = input.audioUnit, input.auAudioUnit.outputBusses.count > 1 else { return }
    var hardware = AudioStreamBasicDescription()
    var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
    guard AudioUnitGetProperty(au, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 1, &hardware, &size) == noErr,
          hardware.mSampleRate > 0,
          let mono = AVAudioFormat(standardFormatWithSampleRate: hardware.mSampleRate, channels: 1),
          (try? input.auAudioUnit.outputBusses[1].setFormat(mono)) != nil else { return }
    var map: [Int32] = [Int32(channel <= Int(hardware.mChannelsPerFrame) ? channel - 1 : 0)]
    AudioUnitSetProperty(au, kAudioOutputUnitProperty_ChannelMap, kAudioUnitScope_Output, 1, &map, UInt32(MemoryLayout<Int32>.size))
}

/// What it records from, in words: "A MIC/LINE/HIZ 1 on Universal Audio Thunderbolt", or the device's
/// name alone when it has one input.
func describe(_ input: AVAudioInputNode, _ channel: Int) -> String {
    guard let id = current(input), let device = inputDevices().first(where: { $0.id == id }) else { return "the microphone" }
    guard device.inputs.count > 1 else { return device.name }
    return "\(device.inputs[channel <= device.inputs.count ? channel - 1 : 0]) on \(device.name)"
}

/// A peak as Cargo's bars show it: -50 dB to 0 dB as 0 to 1.
func meterLevel(_ peak: Float) -> Float { min(max((20 * log10(max(peak, 0.00001)) + 50) / 50, 0), 1) }

/// One input's loudness. Records and keeps nothing. Used from the main queue only.
final class Ear {
    private let engine = AVAudioEngine()
    private var recent: Float = 0 // a stale read only moves a bar

    /// The level since the last ask, 0 to 1.
    func level() -> Float {
        defer { recent = 0 }
        return meterLevel(recent)
    }

    /// Listens to this device's input (the Mac's default when it is nil or gone). False when nothing can be heard.
    func listen(to device: String?, _ wanted: Int) -> Bool {
        let input = engine.inputNode
        engine.stop()
        input.removeTap(onBus: 0)
        var channel = wanted
        if let device, !use(device, for: input) { channel = 1 }
        oneChannel(input, channel)
        let format = input.outputFormat(forBus: 0)
        guard format.sampleRate > 0, format.channelCount > 0 else { return false }
        input.installTap(onBus: 0, bufferSize: 4096, format: format) { [weak self] buffer, _ in
            guard let self, let source = buffer.floatChannelData?[0] else { return }
            for i in 0..<Int(buffer.frameLength) { recent = max(recent, abs(source[i])) }
        }
        return (try? engine.start()) != nil
    }

    /// An unplug, a replug or a new default stops the engine: `again` should listen again.
    func onChange(_ again: @escaping () -> Void) {
        keep.append(NotificationCenter.default.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine,
                                                           queue: .main) { _ in again() })
    }
}

/// The input number picked in Cargo's menu, from 1.
func pickedChannel() -> Int { ProcessInfo.processInfo.environment["LISTEN_CHANNEL"].flatMap(Int.init).map { max($0, 1) } ?? 1 }

/// Runs `tick` on the main queue ten times a second until the process ends.
func tenTimesASecond(_ tick: @escaping () -> Void) {
    let timer = DispatchSource.makeTimerSource(queue: .main)
    timer.schedule(deadline: .now(), repeating: 0.1)
    timer.setEventHandler(handler: tick)
    timer.resume()
    keep.append(timer)
}

/// `listen --meter`: the test in Cargo's Settings. Listens to the picked input (LISTEN_DEVICE,
/// LISTEN_CHANNEL) and writes its level to LISTEN_LEVEL until Cargo ends it or goes away. Keeps nothing.
/// Exits when nothing can be heard, so Cargo says so rather than showing still bars.
func meter() async {
    let parent = getppid()
    let env = ProcessInfo.processInfo.environment
    guard let path = env["LISTEN_LEVEL"], await AVCaptureDevice.requestAccess(for: .audio) else { exit(1) }
    DispatchQueue.main.async {
        let ear = Ear()
        let listen = { if !ear.listen(to: env["LISTEN_DEVICE"], pickedChannel()) { exit(1) } }
        listen()
        ear.onChange(listen)
        tenTimesASecond {
            if getppid() != parent { exit(0) }
            try? String(format: "%.3f\n", ear.level()).write(toFile: path, atomically: true, encoding: .utf8)
        }
    }
}

/// Whether this process has a microphone open now.
func usesMicrophone(_ process: AudioObjectID) -> Bool {
    property(process, kAudioProcessPropertyIsRunningInput, UInt32(0)) == 1
}

func parent(of pid: pid_t) -> pid_t? {
    var info = proc_bsdinfo()
    let size = Int32(MemoryLayout<proc_bsdinfo>.size)
    return proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, size) == size ? pid_t(info.pbi_ppid) : nil
}

/// The part of this Claude Code that holds its voice call, while the call is live: a child process using a microphone.
func liveCall(in claude: pid_t) -> AudioObjectID? {
    objects(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyProcessObjectList).first { process in
        usesMicrophone(process) && property(process, kAudioProcessPropertyPID, pid_t(0)).flatMap(parent(of:)) == claude
    }
}

/// Ticks (tenths of a second) with no call after one was seen.
struct CallWatch {
    private var seen = false
    private var missing = 0

    /// True when the call is over. Five seconds, for a quick Hang up and Talk. One that never started is
    /// never over: a permission question can hold it up, and Cargo stops waiting for it by itself.
    mutating func over(live: Bool) -> Bool {
        seen = seen || live
        missing = live ? 0 : missing + 1
        return seen && missing > 50
    }
}

/// `listen --call PID`: both sides of a voice call, as loudness only. Nothing is kept. Exits 0 when the call is
/// over. With no microphone permission "you" stays at 0 and the rest goes on.
// shortcut: a call muted with its microphone left open still moves "you"; nothing outside Claude Code says it is muted.
func call(in claude: pid_t) {
    let parent = getppid()
    let env = ProcessInfo.processInfo.environment
    guard let path = env["LISTEN_LEVEL"] else { exit(1) }
    let ear = Ear()
    var allowed = false, hearsYou = false
    var process: AudioObjectID?
    var pid: pid_t = 0
    var device: String?
    var spoken: Float = 0 // read and written on the main queue only
    var stopHearing: (() -> Void)?
    var hearsClaude = false // true also while macOS asks
    var asked = 0 // the tick Claude's side was last tried
    var watch = CallWatch()
    var ticks = 0
    let listen = {
        // The picked input number is the picked device's: on another device it is the first.
        if allowed, let device { hearsYou = ear.listen(to: device, device == env["LISTEN_DEVICE"] ? pickedChannel() : 1) }
    }
    ear.onChange(listen)
    AVCaptureDevice.requestAccess(for: .audio) { yes in
        DispatchQueue.main.async { allowed = yes; listen() }
    }
    tenTimesASecond {
        if getppid() != parent { exit(0) }
        ticks += 1
        // The call lasts as long as its process: muted, that may close its microphone.
        if process != nil, kill(pid, 0) != 0 { process = nil }
        if process == nil, ticks % 3 == 0, let live = liveCall(in: claude) {
            process = live
            pid = property(live, kAudioProcessPropertyPID, pid_t(0)) ?? 0
            stopHearing?()
            (stopHearing, hearsClaude, asked, device) = (nil, false, 0, nil)
        }
        if watch.over(live: process != nil) { exit(0) }
        var you: Float = 0
        if let process {
            // Again every five seconds when it could not start.
            if !hearsClaude, asked == 0 || ticks - asked >= 50 {
                (hearsClaude, asked) = (true, ticks)
                let live = process
                // Its own queue: macOS asks once whether Cargo may hear another app's sound, and this can wait
                // for the answer. Refused, Claude's bars stay still and the rest goes on.
                DispatchQueue.global().async {
                    let stop = hear(live) { peak in DispatchQueue.main.async { spoken = max(spoken, peak) } }
                    DispatchQueue.main.async {
                        if this(live) { (stopHearing, hearsClaude) = (stop, stop != nil) } else { stop?() }
                    }
                }
            }
            // The call can move to another microphone, and one that is still waking up may not start at once.
            let now = objects(process, kAudioProcessPropertyDevices, scope: kAudioObjectPropertyScopeInput).first
                .flatMap { text($0, kAudioDevicePropertyDeviceUID) }
            if let now, now != device || !hearsYou && ticks % 10 == 0 {
                device = now
                listen()
            }
            let level = ear.level()
            if usesMicrophone(process) { you = level }
        }
        let levels = String(format: "%.3f %.3f %d\n", you, meterLevel(spoken), process == nil ? 0 : 1)
        spoken = 0
        try? levels.write(toFile: path, atomically: true, encoding: .utf8)
    }
    func this(_ live: AudioObjectID) -> Bool { process == live }
}

/// Hands over the peaks of what a process plays, which still goes to the speakers. Returns how to stop, or
/// nil when it could not start. macOS removes both private devices when this process ends.
func hear(_ process: AudioObjectID, _ heard: @escaping (Float) -> Void) -> (() -> Void)? {
    let what = CATapDescription(stereoMixdownOfProcesses: [process])
    what.isPrivate = true
    var tap = AudioObjectID(0), device = AudioObjectID(0)
    var reader: AudioDeviceIOProcID?
    guard AudioHardwareCreateProcessTap(what, &tap) == noErr else { return nil }
    let stop = {
        if let reader { AudioDeviceStop(device, reader); AudioDeviceDestroyIOProcID(device, reader) }
        if device != 0 { AudioHardwareDestroyAggregateDevice(device) }
        AudioHardwareDestroyProcessTap(tap)
    }
    let around: [String: Any] = [
        kAudioAggregateDeviceNameKey: "Cargo call meter",
        kAudioAggregateDeviceUIDKey: UUID().uuidString,
        kAudioAggregateDeviceIsPrivateKey: true,
        kAudioAggregateDeviceTapListKey: [[kAudioSubTapUIDKey: what.uuid.uuidString]],
    ]
    guard AudioHardwareCreateAggregateDevice(around as CFDictionary, &device) == noErr,
          AudioDeviceCreateIOProcIDWithBlock(&reader, device, nil, { _, input, _, _, _ in
              for buffer in UnsafeMutableAudioBufferListPointer(UnsafeMutablePointer(mutating: input)) {
                  guard let samples = buffer.mData?.assumingMemoryBound(to: Float.self) else { continue }
                  var peak: Float = 0
                  for i in 0..<Int(buffer.mDataByteSize) / MemoryLayout<Float>.size { peak = max(peak, abs(samples[i])) }
                  heard(peak)
              }
          }) == noErr, AudioDeviceStart(device, reader) == noErr else { stop(); return nil }
    return stop
}

var keep: [Any] = [] // the engine, the signal watchers and the observer live until the process ends

/// Makes `<name>.txt` only if nothing has that name yet, so two recordings never share files.
func claim(_ name: String, in folder: URL) -> (URL, FileHandle)? {
    for n in 1...99 {
        let base = folder.appendingPathComponent(n == 1 ? name : "\(name) (\(n))")
        let fd = open(base.appendingPathExtension("txt").path, O_WRONLY | O_CREAT | O_EXCL, 0o644)
        if fd >= 0 { return (base, FileHandle(fileDescriptor: fd, closeOnDealloc: true)) }
        if errno != EEXIST { return nil }
    }
    return nil
}

func record() async {
    // Taken before anything slow: a Cargo that quits during the permission ask or the model download still counts.
    let parent = getppid()
    guard await AVCaptureDevice.requestAccess(for: .audio) else {
        print("Cargo may not use the microphone: turn it on in System Settings > Privacy & Security > Microphone.")
        exit(1)
    }
    if getppid() != parent { exit(0) } // gone while the permission was asked: nothing recorded yet
    let folder = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Desktop/Recordings")
    let stamp = DateFormatter()
    stamp.dateFormat = "yyyy-MM-dd h.mm.ss a"
    guard (try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)) != nil,
          let (base, text) = claim(stamp.string(from: Date()), in: folder) else {
        print("Could not make a file in \(folder.path).")
        exit(1)
    }
    let audioURL = base.appendingPathExtension("m4a")
    let textURL = base.appendingPathExtension("txt")

    let engine = AVAudioEngine()
    let input = engine.inputNode
    // The input picked in Cargo, kept to channel 1 of the Mac's default when there is none or it is gone.
    let env = ProcessInfo.processInfo.environment
    let device = env["LISTEN_DEVICE"]
    let wanted = env["LISTEN_CHANNEL"].flatMap(Int.init).map { max($0, 1) } ?? 1
    var channel = wanted
    if let device, !use(device, for: input) {
        print("The input picked in Cargo is not connected, so this records from the Mac's default.")
        channel = 1
    }
    oneChannel(input, channel)
    let rate = input.outputFormat(forBus: 0).sampleRate
    guard rate > 0 else {
        print("No microphone found.")
        exit(1)
    }
    let audio: AVAudioFile
    do {
        // AAC writes nothing above 48 kHz, and a studio interface can run at 96 or 192.
        audio = try AVAudioFile(forWriting: audioURL,
                                settings: [AVFormatIDKey: kAudioFormatMPEG4AAC, AVSampleRateKey: min(rate, 48000),
                                           AVNumberOfChannelsKey: 1, AVEncoderBitRateKey: 64000],
                                commonFormat: .pcmFormatFloat32, interleaved: false)
    } catch {
        print("Could not make \(audioURL.path): \(error.localizedDescription)")
        exit(1)
    }
    let toFile = Resampler(to: audio.processingFormat)

    let transcriber = Transcriber()
    do {
        // Each phrase goes to the file as it is heard, so a closed tab keeps everything said so far.
        // Cargo shows the draft under the finished lines; it is a scratch file, never part of the recording.
        let draft = ProcessInfo.processInfo.environment["LISTEN_DRAFT"]
        try await transcriber.start(onDraft: { words in
            if let draft { try? words.write(toFile: draft, atomically: true, encoding: .utf8) }
        }) { line in
            print(line)
            text.write(Data((line + "\n").utf8))
        }
    } catch {
        print("Apple's speech engine did not start: \(error.localizedDescription)")
        exit(1)
    }

    // Every write and the close go through one queue, so stopping never closes the file mid-write.
    let writer = DispatchQueue(label: "listen.writer")
    var closed = false // read and written on `writer` only
    var frames = 0.0
    var loudest: Float = 0
    var recent: Float = 0 // loudest since Cargo's bars were last told; a stale read only moves a bar
    var warned = false
    let name = { describe(input, channel) }
    /// Listens to whatever the input is now. False when it has nothing to give.
    func tap() -> Bool {
        let format = input.outputFormat(forBus: 0)
        guard format.channelCount > 0, format.sampleRate > 0,
              let mono = AVAudioFormat(standardFormatWithSampleRate: format.sampleRate, channels: 1) else { return false }
        input.installTap(onBus: 0, bufferSize: 4096, format: format) { buffer, _ in
            // Channel 1 only: the same channel whether the input hands over 1, 2 or 42.
            guard let source = buffer.floatChannelData?[0],
                  let out = AVAudioPCMBuffer(pcmFormat: mono, frameCapacity: buffer.frameLength) else { return }
            out.frameLength = buffer.frameLength
            memcpy(out.floatChannelData![0], source, Int(buffer.frameLength) * MemoryLayout<Float>.size)
            // A silent input would cost a whole meeting: say so once, early.
            frames += Double(buffer.frameLength)
            var peak: Float = 0
            for i in 0..<Int(buffer.frameLength) { peak = max(peak, abs(source[i])) }
            (loudest, recent) = (max(loudest, peak), max(recent, peak))
            if !warned, frames > mono.sampleRate * 8, loudest < 0.003 {
                warned = true
                print("Nothing heard yet from \(name()). Check the mic and its gain.")
            }
            writer.async {
                guard !closed else { return }
                if let converted = toFile.convert(out) { try? audio.write(from: converted) }
                transcriber.feed(out)
            }
        }
        return true
    }
    guard tap(), (try? engine.start()) != nil else {
        print("The microphone did not start.")
        exit(1)
    }
    // What the mic hears, 0 to 1, ten times a second, for the bars beside Stop in Cargo.
    if let path = ProcessInfo.processInfo.environment["LISTEN_LEVEL"] {
        let bars = DispatchSource.makeTimerSource(queue: .main)
        bars.schedule(deadline: .now(), repeating: 0.1)
        bars.setEventHandler {
            let level = meterLevel(recent)
            recent = 0
            try? String(format: "%.3f\n", level).write(toFile: path, atomically: true, encoding: .utf8)
        }
        bars.resume()
        keep.append(bars)
    }
    print("Recording from \(name())." + (isatty(1) != 0 ? " Press Control-C to stop and save.\n" : ""))

    var stopping = false
    let stop = { (why: String) in
        guard !stopping else { return }
        stopping = true
        input.removeTap(onBus: 0)
        engine.stop()
        print("\n\(why) Finishing the text...")
        writer.async {
            closed = true
            audio.close()
            Task {
                await transcriber.finish()
                try? text.close()
                // Written whole and swapped in, so a failure leaves the lines heard live.
                if let named = await finalLines(transcriber.phrases, audio: audioURL) {
                    try? (named.joined(separator: "\n") + "\n").write(to: textURL, atomically: true, encoding: .utf8)
                }
                let home = FileManager.default.homeDirectoryForCurrentUser.path
                print("Saved to \(textURL.path.replacingOccurrences(of: home, with: "~")), audio beside it.")
                exit(0)
            }
        }
    }
    signal(SIGPIPE, SIG_IGN)
    // Control-C, a closed tab and a quit all save the recording.
    for number in [SIGINT, SIGHUP, SIGTERM] {
        signal(number, SIG_IGN)
        let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
        source.setEventHandler { stop("Stopped.") }
        source.resume()
        keep.append(source)
    }
    // Started by Cargo: if it quits or crashes, save rather than record on with no button to stop it.
    let watch = DispatchSource.makeTimerSource(queue: .main)
    watch.schedule(deadline: .now() + 1, repeating: 1)
    watch.setEventHandler { if getppid() != parent { stop("Cargo closed.") } }
    watch.resume()
    keep.append(watch)
    // A mic unplugged or headphones connecting stops the engine: carry on from the new input, or save and say so.
    keep.append(NotificationCenter.default.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine,
                                                       queue: .main) { _ in
        guard !stopping else { return }
        input.removeTap(onBus: 0)
        // A device that went away leaves the Mac's default, input 1; once back, it is taken with its input.
        if let device { channel = use(device, for: input) ? wanted : 1 }
        oneChannel(input, channel)
        if tap(), (try? engine.start()) != nil {
            print("\nThe microphone changed. Still recording, now from \(name()).\n")
        } else {
            stop("The microphone went away, so recording stopped.")
        }
    })
    keep.append(engine)
}

/// `listen --selftest`: two recordings in one second get two names; 192 kHz input lands in a 48 kHz file;
/// AssemblyAI's sentences become saved lines.
func selftest() async -> Int32 {
    let folder = FileManager.default.temporaryDirectory.appendingPathComponent("listen-selftest-\(getpid())")
    defer { try? FileManager.default.removeItem(at: folder) }
    try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    let first = claim("same second", in: folder)?.0.lastPathComponent
    let second = claim("same second", in: folder)?.0.lastPathComponent
    print("names: \(first ?? "none"), \(second ?? "none")")
    var frames: AVAudioFramePosition = -1
    let url = folder.appendingPathComponent("rate.m4a")
    if let audio = try? AVAudioFile(forWriting: url, settings: [AVFormatIDKey: kAudioFormatMPEG4AAC, AVSampleRateKey: 48000.0,
                                                                AVNumberOfChannelsKey: 1, AVEncoderBitRateKey: 64000],
                                    commonFormat: .pcmFormatFloat32, interleaved: false),
       let high = AVAudioFormat(standardFormatWithSampleRate: 192000, channels: 1),
       let tone = AVAudioPCMBuffer(pcmFormat: high, frameCapacity: 4096) {
        let toFile = Resampler(to: audio.processingFormat)
        tone.frameLength = 4096
        for block in 0..<47 { // about one second, in tap-sized blocks
            for i in 0..<4096 { tone.floatChannelData![0][i] = sin(Float(block * 4096 + i) * 0.02) * 0.3 }
            if let out = toFile.convert(tone) { try? audio.write(from: out) }
        }
        audio.close()
        frames = (try? AVAudioFile(forReading: url).length) ?? -1
    }
    print("192 kHz in, file holds \(frames) frames at 48 kHz")
    let answer = Data(#"[{"text":"Okay.","start":900,"speaker":"B"},{"text":"Agreed.","start":3729000,"speaker":"A"},{"text":"Hm.","start":3730000,"speaker":null}]"#.utf8)
    let sentences = (try? JSONSerialization.jsonObject(with: answer)) as? [[String: Any]] ?? []
    let lines = assemblyLines(sentences) + assemblyLines(Array(sentences.prefix(1)))
    print("AssemblyAI lines: \(lines)")
    // The wait for the text: a dropped connection, then "still working", then done. A refusal ends it.
    var asked: [String] = []
    let waited = try? await assemblyLines(of: "x", every: 0) { path in
        asked.append(path)
        switch asked.count {
        case 1: throw URLError(.networkConnectionLost)
        case 2: return ["status": "processing"]
        case 3: return ["status": "completed"]
        default: return ["sentences": Array(sentences.prefix(1))]
        }
    }
    var refused = false
    do { _ = try await assemblyLines(of: "x", every: 0) { _ in throw NSError(domain: assemblyRefusal, code: 0) } } catch { refused = true }
    print("waited through \(asked.count) asks: \(waited.flatMap { $0 } ?? []); a refusal ends it: \(refused)")
    // A call: 5 seconds without its process is over; a shorter gap is not, nor one that never started.
    var refusedCall = CallWatch(), droppedCall = CallWatch()
    let never = (1...400).first { _ in refusedCall.over(live: false) }
    let gap = (1...60).contains { droppedCall.over(live: $0 % 40 == 1) }
    let ended = (1...400).first { _ in droppedCall.over(live: false) }
    let mine = parent(of: getpid()) == getppid()
    print("call watch: never started ends: \(never != nil), a gap ends it: \(gap), dropped ends after \(ended ?? 0); parent found: \(mine)")
    let pass = never == nil && !gap && ended == 32 && mine && first == "same second" && second == "same second (2)" && frames > 40000
        && lines == ["[0:00] Speaker 1: Okay.", "[1:02:09] Speaker 2: Agreed.", "[1:02:10] Hm.", "[0:00] Okay."]
        && waited == ["[0:00] Okay."] && asked == ["transcript/x", "transcript/x", "transcript/x", "transcript/x/sentences"] && refused
    print(pass ? "PASS" : "FAIL")
    return pass ? 0 : 1
}

let files = Array(CommandLine.arguments.dropFirst())
if files == ["--inputs"] { exit(listInputs()) }
if files == ["--key"] { exit(assemblyKey() == nil ? 1 : 0) }
Task {
    if files == ["--selftest"] { exit(await selftest()) }
    if files.first == "--call", files.count == 2, let claude = pid_t(files[1]) { return DispatchQueue.main.async { call(in: claude) } }
    if files == ["--meter"] { await meter() } else if files.isEmpty { await record() } else { exit(await transcribe(files: files)) }
}
dispatchMain()
