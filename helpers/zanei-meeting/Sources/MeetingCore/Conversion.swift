// Captured audio to the transcriber's format, and its level.
@preconcurrency import AVFoundation

/// Converts captured buffers (any rate and channel count) to the analyzer's format, mixing
/// every channel down: a USB interface can carry the voice on its second channel only.
public final class AnalyzerConverter {
    public let format: AVAudioFormat
    private var converter: AVAudioConverter?

    public init(format: AVAudioFormat) {
        self.format = format
    }

    public func convert(_ buffer: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        if buffer.format == format { return buffer }
        if converter?.inputFormat != buffer.format {
            converter = AVAudioConverter(from: buffer.format, to: format)
            converter?.downmix = true
        }
        let frames = (Double(buffer.frameLength) * format.sampleRate / buffer.format.sampleRate).rounded(.up)
        guard let converter, let output = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(frames) + 64) else {
            return nil
        }
        nonisolated(unsafe) var consumed = false
        let status = converter.convert(to: output, error: nil) { _, inputStatus in
            inputStatus.pointee = consumed ? .noDataNow : .haveData
            defer { consumed = true }
            return consumed ? nil : buffer
        }
        return status == .error ? nil : output
    }
}

extension AVAudioPCMBuffer {
    /// The largest absolute sample across all channels, from 0 to 1 (Float32 or Int16).
    public var peak: Float {
        let (frames, channels) = (Int(frameLength), Int(format.channelCount))
        var peak: Float = 0
        if let data = floatChannelData {
            for channel in 0..<channels { for index in 0..<frames { peak = max(peak, abs(data[channel][index])) } }
        } else if let data = int16ChannelData {
            for channel in 0..<channels {
                for index in 0..<frames { peak = max(peak, Float(abs(Int32(data[channel][index]))) / Float(Int16.max)) }
            }
        }
        return peak
    }
}
