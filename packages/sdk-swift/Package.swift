// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "AgentOS",
    platforms: [.iOS(.v15), .macOS(.v12)],
    products: [
        .library(name: "AgentOS", targets: ["AgentOS"])
    ],
    targets: [
        .target(name: "AgentOS"),
        .testTarget(name: "AgentOSTests", dependencies: ["AgentOS"]),
    ],
    swiftLanguageVersions: [.v5]
)
