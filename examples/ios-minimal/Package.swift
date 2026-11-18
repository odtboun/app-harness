// swift-tools-version:5.9
import PackageDescription

// The smallest possible leftspin client: one file, one dependency, runs on macOS so the
// migration path is executable here rather than described. An iOS app replaces `main.swift`
// with the same three calls inside a SwiftUI view (docs/MIGRATION.md).
let package = Package(
    name: "minimal",
    platforms: [.macOS(.v12)],
    dependencies: [
        .package(path: "../../packages/client-swift")
    ],
    targets: [
        .executableTarget(name: "minimal", dependencies: [.product(name: "LeftspinClient", package: "client-swift")])
    ]
)
