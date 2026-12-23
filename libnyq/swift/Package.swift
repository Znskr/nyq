// swift-tools-version:5.9
import Foundation
import PackageDescription

// Where libnyq_ffi was built: NYQ_LIB_DIR, or a directory the linker searches.
let libraryDirectory = ProcessInfo.processInfo.environment["NYQ_LIB_DIR"]
let search = libraryDirectory.map { ["-L\($0)", "-Xlinker", "-rpath", "-Xlinker", $0] } ?? []

let package = Package(
    name: "Nyq",
    platforms: [.macOS(.v12)],
    products: [.library(name: "Nyq", targets: ["Nyq"])],
    targets: [
        .systemLibrary(name: "CNyq"),
        .target(name: "Nyq", dependencies: ["CNyq"], linkerSettings: [.unsafeFlags(search)]),
        .testTarget(name: "NyqTests", dependencies: ["Nyq"]),
    ]
)
