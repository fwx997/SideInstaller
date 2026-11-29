import SwiftUI

struct IPADownloadProgressView: View {
    let progress: IPADownloadProgress
    var showsProgress = true

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if showsProgress {
                ProgressView(value: progress.fraction)
                    .tint(Theme.accent)
            }
            TimelineView(.periodic(from: .now, by: 1)) { _ in
                Text(progress.detail(at: ProcessInfo.processInfo.systemUptime))
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
        }
        .accessibilityElement(children: .combine)
    }
}
