// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "zanei-meeting",
    // Old enough that `status` runs and reports `os_supported: false` where transcription is
    // unavailable; transcription itself needs macOS 26.
    platforms: [.macOS(.v12)],
    products: [.executable(name: "zanei-meeting", targets: ["ZaneiMeeting"])],
    targets: [
        .target(name: "MeetingCore"),
        .executableTarget(name: "ZaneiMeeting", dependencies: ["MeetingCore"]),
        .testTarget(name: "MeetingCoreTests", dependencies: ["MeetingCore"]),
    ]
)
