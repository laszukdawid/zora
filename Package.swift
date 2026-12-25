// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "Zora",
    platforms: [.macOS("26.0")],
    products: [
        .executable(name: "zora", targets: ["zora"]),
        .executable(name: "zora-platform", targets: ["zora-platform"]),
    ],
    targets: [
        .target(
            name: "ZoraMac",
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),
        .executableTarget(
            name: "zora",
            dependencies: ["ZoraMac"],
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),
        .executableTarget(
            name: "zora-platform",
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),
    ]
)
