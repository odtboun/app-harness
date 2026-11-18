// swift-tools-version:5.9
import PackageDescription

/// The Swift API client for the Leftspin App Harness. Apache-2.0, like the other
/// API clients; the embedded library (`leftspin-sdk`) is a different, MIT package.
let package = Package(
    name: "LeftspinClient",
    platforms: [.iOS(.v15), .macOS(.v12)],
    products: [
        .library(name: "LeftspinClient", targets: ["LeftspinClient"])
    ],
    targets: [
        .target(name: "LeftspinClient"),
        .testTarget(name: "LeftspinClientTests", dependencies: ["LeftspinClient"]),
    ],
    swiftLanguageVersions: [.v5]
)
