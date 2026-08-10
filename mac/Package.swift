// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "AppleCider",
    platforms: [.macOS(.v13)],
    targets: [
        .target(name: "IPCKit"),
        .executableTarget(
            name: "AppleCider",
            dependencies: ["IPCKit"]
        ),
        .testTarget(name: "IPCKitTests", dependencies: ["IPCKit"]),
    ]
)
