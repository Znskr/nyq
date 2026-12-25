// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "chat",
    platforms: [.macOS(.v12)],
    dependencies: [.package(name: "Nyq", path: "../../swift")],
    targets: [.executableTarget(name: "chat", dependencies: ["Nyq"])]
)
