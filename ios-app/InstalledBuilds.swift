import Foundation

struct BuildFacts: Codable, Equatable, Sendable {
    var version: String?
    var build: String?
    var executable: String?
    var xcode: String?
    var sdk: String?
    var machine: String?

    init(plist: [String: Any] = [:]) {
        func text(_ key: String) -> String? {
            (plist[key] as? String).flatMap { $0.isEmpty ? nil : $0 }
        }
        version = text("CFBundleShortVersionString")
        build = text("CFBundleVersion")
        executable = text("CFBundleExecutable")
        xcode = text("DTXcodeBuild")
        sdk = text("DTSDKBuild")
        machine = text("BuildMachineOSBuild")
    }

    func agrees(with other: BuildFacts) -> Bool {
        [\BuildFacts.version, \.build, \.executable, \.xcode, \.sdk, \.machine].allSatisfy { fact in
            guard let mine = self[keyPath: fact], let theirs = other[keyPath: fact] else { return true }
            return mine == theirs
        }
    }

    func matches(_ other: BuildFacts) -> Bool {
        version != nil && build != nil && other.version != nil && other.build != nil && agrees(with: other)
    }
}

struct InstalledBuild: Codable, Equatable, Sendable {
    let ipa: String?
    let facts: BuildFacts
}

enum InstalledBuildLedger {
    private static let key = "installedBuilds"

    static func all(_ defaults: UserDefaults = .standard) -> [String: InstalledBuild] {
        guard let data = defaults.data(forKey: key) else { return [:] }
        return (try? JSONDecoder().decode([String: InstalledBuild].self, from: data)) ?? [:]
    }

    private static func write(_ builds: [String: InstalledBuild], _ defaults: UserDefaults) {
        guard let data = try? JSONEncoder().encode(builds) else { return }
        defaults.set(data, forKey: key)
    }

    static func record(_ bundleID: String, _ build: InstalledBuild, flush: Bool = false,
                       defaults: UserDefaults = .standard) {
        var builds = all(defaults)
        builds[bundleID] = build
        write(builds, defaults)
        if flush { defaults.synchronize() }
    }

    static func keep(_ onDevice: Set<String>, defaults: UserDefaults = .standard) {
        let builds = all(defaults)
        let kept = builds.filter { onDevice.contains($0.key) }
        if kept.count != builds.count { write(kept, defaults) }
    }
}

enum RefreshIPA {
    struct Candidate {
        let url: URL
        let content: String?
        let facts: BuildFacts
    }

    static func pick(for device: BuildFacts, installedAs record: InstalledBuild?,
                     from candidates: [Candidate]) -> URL? {
        if let record, let ipa = record.ipa, record.facts.agrees(with: device) {
            return candidates.first(where: { $0.content == ipa })?.url
        }
        let same = candidates.filter { $0.content != nil && $0.facts.matches(device) }
        let contentIDs = Set(same.compactMap(\.content))
        guard contentIDs.count == 1 else { return nil }
        return same.first?.url
    }
}