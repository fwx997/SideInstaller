import Foundation
import XCTest
@testable import SideInstaller

final class IPADownloadProgressTests: XCTestCase {
    func testKnownSizeTracksActualBytesAndIntervalRate() {
        var tracker = IPADownloadTracker(at: 10)
        let first = tracker.record(received: 1_000, expected: 4_000, at: 11)
        XCTAssertEqual(first.received, 1_000)
        XCTAssertEqual(first.fraction, 0.25)
        XCTAssertEqual(first.speed(at: 11), 1_000)
        let next = tracker.record(received: 2_500, expected: 4_000, at: 12)
        XCTAssertEqual(next.speed(at: 12), 1_500)
        XCTAssertEqual(next.speed(at: 15), 0, "A stalled download must not keep its old rate")
        XCTAssertEqual(next.received, 2_500)
    }

    func testUnknownOrInvalidLengthNeverInventsAPercentage() {
        var tracker = IPADownloadTracker(at: 0)
        XCTAssertNil(tracker.progress.fraction)
        for total: Int64? in [nil, -1, 0, 999] {
            let current = tracker.record(received: 1_000, expected: total, at: 1)
            XCTAssertEqual(current.received, 1_000)
            XCTAssertNil(current.total)
            XCTAssertNil(current.fraction)
        }
        let discovered = tracker.record(received: 1_000, expected: 2_000, at: 2)
        XCTAssertEqual(discovered.fraction, 0.5)
    }

    func testRangeResumeKeepsBytesAndFullResponseRestartResetsRate() {
        var tracker = IPADownloadTracker(at: 0)
        _ = tracker.record(received: 2_000, expected: 4_000, at: 1)
        let resumed = tracker.record(received: 2_500, expected: 4_000, at: 5)
        XCTAssertEqual(resumed.received, 2_500)
        XCTAssertEqual(resumed.fraction, 0.625)
        let restarted = tracker.record(received: 0, expected: nil, at: 6)
        XCTAssertEqual(restarted.speed(at: 6), 0)
        XCTAssertNil(restarted.lastDataTime)
        XCTAssertNil(restarted.fraction)
        let next = tracker.record(received: 500, expected: 5_000, at: 7)
        XCTAssertEqual(next.speed(at: 7), 500)
        XCTAssertEqual(next.fraction, 0.1)
    }

    func testCompletionKeepsByteCountAndStopsTransferSpeed() {
        var tracker = IPADownloadTracker(at: 0)
        _ = tracker.record(received: 4_000, expected: nil, at: 1)
        let finished = tracker.processing()
        XCTAssertEqual(finished.phase, .processing)
        XCTAssertEqual(finished.received, 4_000)
        XCTAssertNil(finished.fraction, "Completion does not make an unknown length known")
        XCTAssertEqual(finished.speed(at: 1), 0)
    }

    func testDirectDownloadDelegateUsesURLSessionByteCounts() {
        let snapshots = TransferSnapshots()
        let delegate = DirectIPADownloadProgress { snapshots.append($0) }
        let session = URLSession(configuration: .ephemeral)
        defer { session.invalidateAndCancel() }
        let task = session.downloadTask(with: URL(string: "https://example.invalid/app.ipa")!)
        delegate.urlSession(session, downloadTask: task, didWriteData: 400,
                            totalBytesWritten: 1_200, totalBytesExpectedToWrite: -1)
        delegate.urlSession(session, downloadTask: task, didWriteData: 800,
                            totalBytesWritten: 2_000, totalBytesExpectedToWrite: 4_000)
        delegate.urlSession(session, downloadTask: task,
                            didFinishDownloadingTo: URL(fileURLWithPath: "/unused-download"))
        let captured = snapshots.values
        XCTAssertEqual(captured.map(\.received), [1_200, 2_000, 2_000])
        XCTAssertNil(captured[0].fraction)
        XCTAssertEqual(captured[1].fraction, 0.5)
        XCTAssertEqual(captured[2].phase, .processing)
    }
}

private final class TransferSnapshots: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: [IPADownloadProgress] = []

    func append(_ value: IPADownloadProgress) {
        lock.lock()
        defer { lock.unlock() }
        stored.append(value)
    }

    var values: [IPADownloadProgress] {
        lock.lock()
        defer { lock.unlock() }
        return stored
    }
}
