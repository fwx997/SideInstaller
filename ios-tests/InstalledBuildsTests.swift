import Foundation
import Testing
@testable import SideInstaller

@Suite("Refresh IPA selection")
struct InstalledBuildsTests {
    private func facts(_ version: String = "3.8.1", _ build: String = "1", _ xcode: String = "26A1") -> BuildFacts {
        BuildFacts(plist: [
            "CFBundleShortVersionString": version,
            "CFBundleVersion": build,
            "CFBundleExecutable": "LiveContainer",
            "DTXcodeBuild": xcode
        ])
    }

    @Test("A recorded install keeps its own IPA when another fork has the same bundle ID")
    func recordedIPA() {
        let original = URL(fileURLWithPath: "/tmp/original.ipa")
        let fork = URL(fileURLWithPath: "/tmp/fork.ipa")
        let record = InstalledBuild(ipa: "fork", facts: facts())
        let candidates = [
            RefreshIPA.Candidate(url: original, content: "original", facts: facts("3.9.0")),
            RefreshIPA.Candidate(url: fork, content: "fork", facts: facts())
        ]

        #expect(RefreshIPA.pick(for: facts(), installedAs: record, from: candidates) == fork)
    }

    @Test("An unknown or ambiguous build is not refreshed from an unrelated IPA")
    func rejectsUnknownBuild() {
        let first = URL(fileURLWithPath: "/tmp/first.ipa")
        let second = URL(fileURLWithPath: "/tmp/second.ipa")
        let candidates = [
            RefreshIPA.Candidate(url: first, content: "first", facts: facts()),
            RefreshIPA.Candidate(url: second, content: "second", facts: facts())
        ]

        #expect(RefreshIPA.pick(for: facts(), installedAs: nil, from: candidates) == nil)
    }

    @Test("Without a record only one uniquely matching build is selected")
    func matchesLegacyInstall() {
        let match = URL(fileURLWithPath: "/tmp/match.ipa")
        let different = URL(fileURLWithPath: "/tmp/different.ipa")
        let candidates = [
            RefreshIPA.Candidate(url: match, content: "match", facts: facts()),
            RefreshIPA.Candidate(url: different, content: "different", facts: facts("3.9.0"))
        ]

        #expect(RefreshIPA.pick(for: facts(), installedAs: nil, from: candidates) == match)
    }

    @Test("The IPA identity matches copies and distinguishes changed bytes")
    func contentIdentity() throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("InstalledBuildsTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }

        let first = directory.appendingPathComponent("first.ipa")
        let copy = directory.appendingPathComponent("copy.ipa")
        let changed = directory.appendingPathComponent("changed.ipa")
        try Data("first IPA bytes".utf8).write(to: first)
        try FileManager.default.copyItem(at: first, to: copy)
        try Data("different IPA bytes".utf8).write(to: changed)

        #expect(IPALibrary.contentID(of: first) == IPALibrary.contentID(of: copy))
        #expect(IPALibrary.contentID(of: first) != IPALibrary.contentID(of: changed))
    }

    private func refreshFixture() throws -> URL {
        let original = FileManager.default.temporaryDirectory
            .appendingPathComponent("Refresh-\(UUID().uuidString).ipa")
        try Data("approved bytes".utf8).write(to: original)
        return original
    }

    @Test("A same-name replacement before refresh never reaches the signer")
    func rejectsReplacedRefreshIPA() throws {
        let original = try refreshFixture()
        defer { try? FileManager.default.removeItem(at: original) }
        let expected = try #require(IPALibrary.sha256(of: original))
        let replacement = Data("replaced bytes".utf8)
        try replacement.write(to: original, options: .atomic)

        #expect(throws: (any Error).self) {
            try IPALibrary.withVerifiedRefreshIPA(from: original, expected: expected) { _ in
                Issue.record("The signer received an unapproved IPA")
            }
        }
        let remaining = try Data(contentsOf: original)
        #expect(remaining == replacement)
    }

    @Test("Refresh signs the verified copy even if the original changes during signing")
    func signsVerifiedRefreshSnapshot() throws {
        let original = try refreshFixture()
        defer { try? FileManager.default.removeItem(at: original) }
        let expected = try #require(IPALibrary.sha256(of: original))
        let replacement = Data("replaced bytes".utf8)

        let copy = try IPALibrary.withVerifiedRefreshIPA(from: original, expected: expected) { snapshot in
            #expect(snapshot != original)
            try replacement.write(to: original)
            #expect(IPALibrary.sha256(of: snapshot) == expected)
            return snapshot
        }
        #expect(!FileManager.default.fileExists(atPath: copy.path))
        let remaining = try Data(contentsOf: original)
        #expect(remaining == replacement)
    }

    @Test("A signing error removes the snapshot and preserves the original IPA")
    func cleansFailedRefreshSnapshot() throws {
        enum SigningFailure: Error { case refused }
        let original = try refreshFixture()
        defer { try? FileManager.default.removeItem(at: original) }
        let expected = try #require(IPALibrary.sha256(of: original))
        var captured: URL?

        do {
            try IPALibrary.withVerifiedRefreshIPA(from: original, expected: expected) { snapshot -> Void in
                captured = snapshot
                throw SigningFailure.refused
            }
            Issue.record("The signing error was swallowed")
        } catch SigningFailure.refused {}
        let copy = try #require(captured)
        #expect(copy != original)
        #expect(!FileManager.default.fileExists(atPath: copy.path))
        #expect(IPALibrary.sha256(of: original) == expected)
    }

    private func refreshJob(id: String = "example.app", team: String? = "TEAMID1234",
                            digest: String = "original", name: String = "Original",
                            state: RefreshJob.State = .pending) -> RefreshJob {
        RefreshJob(bundleID: id, name: name, ipa: URL(fileURLWithPath: "/tmp/\(name).ipa"),
                   ipaSHA256: digest, teamID: team, state: state)
    }

    @Test("A new build of the same app invalidates the previously selected refresh")
    func rejectsStaleRefreshBuild() {
        let selected = refreshJob()
        let updated = refreshJob(digest: "updated")
        #expect(!selected.isCurrent(in: [updated]))
        #expect(!selected.isCurrent(in: []))
    }

    @Test("An identical IPA cannot substitute another app or a different signing team")
    func rejectsChangedRefreshIdentity() {
        let selected = refreshJob()
        let otherApp = refreshJob(id: "example.other")
        let otherTeam = refreshJob(team: "OTHER12345")
        #expect(!selected.isCurrent(in: [otherApp, otherTeam]))
        #expect(!selected.isCurrent(in: [refreshJob(team: nil)]))
    }

    @Test("Renaming an unchanged IPA keeps the selection without adding newly listed apps")
    func keepsOriginalRefreshSelection() {
        let selected = refreshJob()
        let renamed = refreshJob(name: "Renamed", state: .working)
        let added = refreshJob(id: "example.new", name: "New")
        let latest = [added, renamed]
        #expect(selected.isCurrent(in: latest))
        #expect(selected.currentMatch(in: latest)?.ipa == renamed.ipa)
        let retained = [selected].filter { $0.isCurrent(in: latest) }
        #expect(retained == [selected])
        #expect(!added.isCurrent(in: [selected]))
    }
}