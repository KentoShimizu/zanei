// Microphone and System Audio Recording permission: read, and request in `prepare`.
//
// System Audio Recording (kTCCServiceAudioCapture) has no public API to read or request. These
// are the private TCC calls insidegui/AudioCap uses:
// https://github.com/insidegui/AudioCap/blob/6f609e8ad1b1e11fa0e8edbe91864cb099f00de3/AudioCap/ProcessTap/AudioRecordingPermission.swift#L56-L123
// When they are missing the state is `unknown`, which the recorder treats as not granted.
import AVFoundation
import MeetingCore

enum Permissions {
    private typealias Preflight = @convention(c) (CFString, CFDictionary?) -> Int
    private typealias Request = @convention(c) (CFString, CFDictionary?, @escaping @convention(block) (Bool) -> Void) -> Void
    private static let audioCaptureService = "kTCCServiceAudioCapture"

    static func microphone() -> PermissionState {
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized: .granted
        case .denied, .restricted: .denied
        case .notDetermined: .notDetermined
        @unknown default: .unknown
        }
    }

    static func requestMicrophone() async {
        _ = await AVCaptureDevice.requestAccess(for: .audio)
    }

    static func audioCapture() -> PermissionState {
        guard let symbol = tccSymbol("TCCAccessPreflight") else { return .unknown }
        // 0 granted, 1 denied, 2 not determined.
        switch unsafeBitCast(symbol, to: Preflight.self)(audioCaptureService as CFString, nil) {
        case 0: return .granted
        case 1: return .denied
        case 2: return .notDetermined
        default: return .unknown
        }
    }

    /// Shows the system dialog when the state is not determined; false when the call is missing.
    static func requestAudioCapture() async -> Bool {
        guard let symbol = tccSymbol("TCCAccessRequest") else { return false }
        let request = unsafeBitCast(symbol, to: Request.self)
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            request(audioCaptureService as CFString, nil) { _ in continuation.resume() }
        }
        return true
    }

    private static func tccSymbol(_ name: String) -> UnsafeMutableRawPointer? {
        dlopen("/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC", RTLD_NOW).flatMap { dlsym($0, name) }
    }
}
