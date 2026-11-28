// The call app's sound: a mono, private process tap inside a private aggregate device that holds
// only the tap. An output device in the aggregate keeps Zoom and Slack from starting
// (https://github.com/screenpipe/screenpipe/blob/f403c81b8fb6da5336275a817a396f93bdfda4ec/crates/screenpipe-audio/src/core/process_tap/macos.rs#L834-L860).
// Tap, aggregate, IO block and in-place retargeting follow fastrepl/anarlog
// https://github.com/fastrepl/anarlog/blob/3594c02666ddbcc130ae5d993b65687cfb928a78/tools/meeting-capture/Sources/CaptureCore/CallAudio.swift#L58-L69
// and L298-L443. Buffers stay in memory.
import AVFoundation
import CoreAudio
import MeetingCore

struct CoreAudioError: Error, CustomStringConvertible {
    let call: String
    let status: OSStatus
    var description: String { "\(call) failed (OSStatus \(status))" }
}

private func check(_ status: OSStatus, _ call: String) throws {
    guard status == noErr else { throw CoreAudioError(call: call, status: status) }
}

func propertyAddress(_ selector: AudioObjectPropertySelector) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress(
        mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
}

/// Every process that has opened audio. Reading the list needs no permission.
func audioProcesses() -> [AudioProcessRef] {
    let system = AudioObjectID(kAudioObjectSystemObject)
    var address = propertyAddress(kAudioHardwarePropertyProcessObjectList)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(system, &address, 0, nil, &size) == noErr, size > 0 else { return [] }
    var objects = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
    guard AudioObjectGetPropertyData(system, &address, 0, nil, &size, &objects) == noErr else { return [] }
    return objects.prefix(Int(size) / MemoryLayout<AudioObjectID>.size).compactMap { object in
        var pid: pid_t = 0
        var pidSize = UInt32(MemoryLayout<pid_t>.size)
        var pidAddress = propertyAddress(kAudioProcessPropertyPID)
        guard AudioObjectGetPropertyData(object, &pidAddress, 0, nil, &pidSize, &pid) == noErr else { return nil }
        return AudioProcessRef(object: object, pid: pid)
    }
}

/// The process macOS holds responsible for `pid`, such as Chrome for its audio helper. The
/// libsystem call is private and looked up at run time, as Zanei's recorder does
/// (`crates/zanei-macos/src/ffi/audio_process.rs`).
func responsiblePID(_ pid: Int32) -> Int32? {
    typealias Responsible = @convention(c) (pid_t) -> pid_t
    guard let symbol = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "responsibility_get_pid_responsible_for_pid") else {
        return nil
    }
    let responsible = unsafeBitCast(symbol, to: Responsible.self)(pid)
    return responsible > 0 ? responsible : nil
}

/// Delivers a buffer with its host time (mach ticks), on the capture's own queue.
typealias Deliver = @Sendable (AVAudioPCMBuffer, UInt64) -> Void

@available(macOS 26.0, *)
final class ProcessTap {
    private let uuid = UUID()
    private var tap = AudioObjectID(kAudioObjectUnknown)
    private var aggregate = AudioObjectID(kAudioObjectUnknown)
    private var procID: AudioDeviceIOProcID?
    private let queue = DispatchQueue(label: "dev.zanei.meeting.tap", qos: .userInitiated)
    private var formatAddress = propertyAddress(kAudioTapPropertyFormat)
    private var formatListener: AudioObjectPropertyListenerBlock?

    /// `formatChanged` runs on the main queue when the tap's format changes under it (a
    /// Bluetooth headset switching profiles); the tap must then be rebuilt.
    init(processes: [AudioObjectID], deliver: @escaping Deliver, formatChanged: @escaping @Sendable () -> Void) throws {
        try check(AudioHardwareCreateProcessTap(Self.description(processes, uuid: uuid), &tap), "AudioHardwareCreateProcessTap")
        do {
            var format = AudioStreamBasicDescription()
            var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
            try check(AudioObjectGetPropertyData(tap, &formatAddress, 0, nil, &size, &format), "reading the tap format")
            guard format.mFormatID == kAudioFormatLinearPCM, format.mFormatFlags & kAudioFormatFlagIsFloat != 0,
                format.mBitsPerChannel == 32, format.mChannelsPerFrame > 0,
                let mono = AVAudioFormat(standardFormatWithSampleRate: format.mSampleRate, channels: 1)
            else { throw CoreAudioError(call: "the tap format", status: kAudioHardwareUnsupportedOperationError) }
            let (channels, interleaved) = (Int(format.mChannelsPerFrame), format.mFormatFlags & kAudioFormatFlagIsNonInterleaved == 0)
            let listener: AudioObjectPropertyListenerBlock = { _, _ in formatChanged() }
            try check(AudioObjectAddPropertyListenerBlock(tap, &formatAddress, .main, listener), "listening to the tap format")
            formatListener = listener
            let aggregateDescription: [String: Any] = [
                kAudioAggregateDeviceNameKey: "Zanei call audio",
                kAudioAggregateDeviceUIDKey: "dev.zanei.meeting.\(uuid.uuidString)",
                kAudioAggregateDeviceIsPrivateKey: true,
                kAudioAggregateDeviceTapAutoStartKey: true,
                kAudioAggregateDeviceTapListKey: [[kAudioSubTapUIDKey: uuid.uuidString, kAudioSubTapDriftCompensationKey: true]],
            ]
            try check(AudioHardwareCreateAggregateDevice(aggregateDescription as CFDictionary, &aggregate), "AudioHardwareCreateAggregateDevice")
            try check(
                AudioDeviceCreateIOProcIDWithBlock(&procID, aggregate, queue) { _, input, inputTime, _, _ in
                    let time = inputTime.pointee
                    guard let buffer = downmix(input, channels: channels, interleaved: interleaved, format: mono) else { return }
                    deliver(buffer, time.mFlags.contains(.hostTimeValid) ? time.mHostTime : mach_absolute_time())
                }, "AudioDeviceCreateIOProcIDWithBlock")
            try check(AudioDeviceStart(aggregate, procID), "AudioDeviceStart")
        } catch {
            close()
            throw error
        }
    }

    /// Retargets the running tap in place, keeping its UUID, so a helper process that starts
    /// playing later joins without a gap.
    func update(processes: [AudioObjectID]) -> Bool {
        var address = propertyAddress(kAudioTapPropertyDescription)
        var description = Self.description(processes, uuid: uuid)
        return withUnsafeMutablePointer(to: &description) { pointer in
            AudioObjectSetPropertyData(tap, &address, 0, nil, UInt32(MemoryLayout<CATapDescription>.size), pointer) == noErr
        }
    }

    /// Never fails: a device mid-change can refuse any teardown call.
    func close() {
        if let formatListener {
            AudioObjectRemovePropertyListenerBlock(tap, &formatAddress, .main, formatListener)
            self.formatListener = nil
        }
        if let procID {
            AudioDeviceStop(aggregate, procID)
            AudioDeviceDestroyIOProcID(aggregate, procID)
            self.procID = nil
        }
        if aggregate != kAudioObjectUnknown {
            AudioHardwareDestroyAggregateDevice(aggregate)
            aggregate = AudioObjectID(kAudioObjectUnknown)
        }
        if tap != kAudioObjectUnknown {
            AudioHardwareDestroyProcessTap(tap)
            tap = AudioObjectID(kAudioObjectUnknown)
        }
    }

    private static func description(_ processes: [AudioObjectID], uuid: UUID) -> CATapDescription {
        let description = CATapDescription(monoMixdownOfProcesses: processes)
        description.uuid = uuid
        description.name = "Zanei call audio"
        description.isPrivate = true
        description.muteBehavior = .unmuted
        return description
    }
}

/// One mono copy of the IO buffer, which belongs to Core Audio and is reused.
private func downmix(
    _ list: UnsafePointer<AudioBufferList>, channels: Int, interleaved: Bool, format: AVAudioFormat
) -> AVAudioPCMBuffer? {
    let buffers = UnsafeMutableAudioBufferListPointer(UnsafeMutablePointer(mutating: list))
    guard let first = buffers.first, let data = first.mData, first.mDataByteSize > 0 else { return nil }
    let frames = Int(first.mDataByteSize) / MemoryLayout<Float>.size / (interleaved ? channels : 1)
    guard frames > 0, let pcm = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(frames)),
        let target = pcm.floatChannelData?[0]
    else { return nil }
    pcm.frameLength = AVAudioFrameCount(frames)
    let samples = data.assumingMemoryBound(to: Float.self)
    let scale = 1 / Float(channels)
    for frame in 0..<frames {
        var sum: Float = 0
        for channel in 0..<channels {
            if interleaved {
                sum += samples[frame * channels + channel]
            } else if channel < buffers.count, let channelData = buffers[channel].mData {
                sum += channelData.assumingMemoryBound(to: Float.self)[frame]
            }
        }
        target[frame] = sum * scale
    }
    return pcm
}
