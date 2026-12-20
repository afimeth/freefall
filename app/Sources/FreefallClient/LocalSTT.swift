import AVFoundation
import Foundation
import Speech

/// Push-to-talk transcription on this Mac (Apple Speech), used when there is
/// no cloud STT key. The mic buffers are fed in while the talk key is held;
/// `finish` returns the final text once the key is released.
public final class LocalSTT {
    public enum Failure: Error, CustomStringConvertible {
        case notAuthorized, unavailable
        public var description: String {
            switch self {
            case .notAuthorized: return "Allow Speech Recognition, then retry"
            case .unavailable: return "Speech recognition unavailable"
            }
        }
    }

    let recognizer: SFSpeechRecognizer?
    var request: SFSpeechAudioBufferRecognitionRequest?
    var task: SFSpeechRecognitionTask?
    var latest = ""
    var done: ((String) -> Void)?
    let lock = NSLock()

    /// `locale` nil = the user's language.
    public init(locale: Locale? = nil) {
        recognizer = locale.map { SFSpeechRecognizer(locale: $0) } ?? SFSpeechRecognizer()
    }

    public var onPartial: ((String) -> Void)?

    public static var authorized: Bool { SFSpeechRecognizer.authorizationStatus() == .authorized }

    public static func requestAuthorization() async -> Bool {
        if authorized { return true }
        return await withCheckedContinuation { c in
            SFSpeechRecognizer.requestAuthorization { c.resume(returning: $0 == .authorized) }
        }
    }

    public func start() throws {
        guard Self.authorized else { throw Failure.notAuthorized }
        guard let recognizer, recognizer.isAvailable else { throw Failure.unavailable }
        cancel()
        let r = SFSpeechAudioBufferRecognitionRequest()
        r.shouldReportPartialResults = true
        // Stay on the Mac when this language has an on-device model.
        if recognizer.supportsOnDeviceRecognition { r.requiresOnDeviceRecognition = true }
        r.addsPunctuation = true
        lock.lock(); latest = ""; done = nil; request = r; lock.unlock()
        task = recognizer.recognitionTask(with: r) { [weak self] result, error in
            guard let self else { return }
            if let error { NSLog("Freefall: stt error %@", "\(error)") }
            if let result {
                let text = result.bestTranscription.formattedString
                self.lock.lock(); self.latest = text; self.lock.unlock()
                self.onPartial?(text)
                if result.isFinal { self.complete() }
            } else if error != nil {
                self.complete()
            }
        }
    }

    /// Called from the mic tap (any thread).
    public func append(_ buffer: AVAudioPCMBuffer) {
        lock.lock(); let r = request; lock.unlock()
        r?.append(buffer)
    }

    /// End the audio and get the final text (may be empty). Gives up after
    /// `timeout` seconds and returns the latest partial text.
    public func finish(timeout: TimeInterval = 3, _ cb: @escaping (String) -> Void) {
        lock.lock()
        guard let r = request else { lock.unlock(); cb(""); return }
        done = cb
        lock.unlock()
        r.endAudio()
        DispatchQueue.main.asyncAfter(deadline: .now() + timeout) { [weak self] in self?.complete() }
    }

    func complete() {
        lock.lock()
        let cb = done, text = latest
        done = nil
        request = nil
        lock.unlock()
        guard let cb else { return }
        task = nil
        DispatchQueue.main.async { cb(text.trimmingCharacters(in: .whitespacesAndNewlines)) }
    }

    public func cancel() {
        task?.cancel()
        task = nil
        lock.lock(); request = nil; done = nil; lock.unlock()
    }
}
