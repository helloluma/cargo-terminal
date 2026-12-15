// swift-tools-version: 6.2
import PackageDescription

// The recorder Cargo ships as Cargo.app/Contents/MacOS/listen. Built by install.command.
let package = Package(
    name: "listen",
    platforms: [.macOS(.v26)],
    dependencies: [
        // On-device speaker labels; Apple's speech framework has none. Only the diarizer is built.
        .package(url: "https://github.com/FluidInference/FluidAudio.git", exact: "0.18.7", traits: ["Diarizer"]),
    ],
    targets: [
        .executableTarget(name: "listen", dependencies: [.product(name: "FluidAudio", package: "FluidAudio")],
                          path: ".", sources: ["main.swift"], swiftSettings: [.swiftLanguageMode(.v5)]),
    ]
)
