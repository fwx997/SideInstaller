import Foundation

/// A snapshot of bytes actually delivered by URLSession. An absent size is
/// deliberately different from zero percent.
struct IPADownloadProgress: Equatable, Sendable {
    enum Phase: Equatable, Sendable { case connecting, receiving, processing }

    var phase: Phase = .connecting
    var received: Int64 = 0
    var total: Int64?
    var bytesPerSecond: Double = 0
    var lastDataTime: TimeInterval?
    var updatedAt = ProcessInfo.processInfo.systemUptime

    var fraction: Double? {
        guard let total, total > 0 else { return nil }
        return min(1, max(0, Double(received) / Double(total)))
    }

    func speed(at uptime: TimeInterval) -> Double {
        guard phase == .receiving, let lastDataTime,
              uptime - lastDataTime < 3 else { return 0 }
        return bytesPerSecond
    }

    var title: String {
        switch phase {
        case .connecting: return L("Connecting…")
        case .processing: return L("Processing…")
        case .receiving:
            guard let fraction else { return L("Downloading…") }
            return L("Downloading… %d%%", Int(fraction * 100))
        }
    }

    func detail(at uptime: TimeInterval) -> String {
        let amount = ByteCountFormatter.string(fromByteCount: received, countStyle: .file)
        let size = total.map { ByteCountFormatter.string(fromByteCount: $0, countStyle: .file) }
        let quantity = size.map { "\(amount) / \($0)" } ?? "\(amount) · \(L("Total size unknown"))"
        guard phase == .receiving else { return "\(quantity) · \(title)" }
        let rate = ByteCountFormatter.string(fromByteCount: Int64(speed(at: uptime)), countStyle: .file)
        let waiting = lastDataTime.map { uptime - $0 >= 3 } ?? true
        return "\(quantity) · \(rate)/s" + (waiting ? " · \(L("Waiting for data…"))" : "")
    }
}

/// Kept on the download's serial delegate queue. Restarting a transfer clears
/// its rate sample so a discarded partial file never produces a negative rate.
struct IPADownloadTracker {
    private(set) var progress = IPADownloadProgress()
    private var sampleTime: TimeInterval
    private var sampleBytes: Int64 = 0

    init(at uptime: TimeInterval = ProcessInfo.processInfo.systemUptime) {
        sampleTime = uptime
        progress.updatedAt = uptime
    }

    mutating func record(received: Int64, expected: Int64?,
                         at uptime: TimeInterval = ProcessInfo.processInfo.systemUptime) -> IPADownloadProgress {
        let received = max(0, received)
        if received < progress.received {
            progress = IPADownloadProgress()
            sampleTime = uptime
            sampleBytes = received
        }
        if received > progress.received { progress.lastDataTime = uptime }
        progress.phase = .receiving
        progress.updatedAt = uptime
        progress.received = received
        progress.total = expected.flatMap { $0 > 0 && $0 >= received ? $0 : nil }
        let elapsed = uptime - sampleTime
        if elapsed >= 0.25 {
            progress.bytesPerSecond = max(0, Double(received - sampleBytes) / elapsed)
            sampleTime = uptime
            sampleBytes = received
        }
        return progress
    }

    mutating func processing() -> IPADownloadProgress {
        progress.phase = .processing
        progress.bytesPerSecond = 0
        progress.updatedAt = ProcessInfo.processInfo.systemUptime
        return progress
    }
}

/// Task-scoped delegate for the async download API; cancellation remains tied
/// to the Swift task, and the returned file is moved by its async caller.
final class DirectIPADownloadProgress: NSObject, URLSessionDownloadDelegate, @unchecked Sendable {
    private var tracker = IPADownloadTracker()
    private let report: @Sendable (IPADownloadProgress) -> Void

    init(report: @escaping @Sendable (IPADownloadProgress) -> Void) {
        self.report = report
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask,
                    didWriteData bytesWritten: Int64, totalBytesWritten: Int64,
                    totalBytesExpectedToWrite: Int64) {
        report(tracker.record(received: totalBytesWritten, expected: totalBytesExpectedToWrite))
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask,
                    didFinishDownloadingTo location: URL) {
        report(tracker.processing())
    }
}
