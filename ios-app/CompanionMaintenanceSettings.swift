import Foundation
import ObjectiveC

/// The embedded app reads Live's settings; standalone SideInstaller keeps its own.
enum CompanionMaintenanceSettings {
    @TaskLocal static var isShortcut = false

    static var configuration: [String: Any]? {
        let selector = NSSelectorFromString("configuration")
        guard let bridge = NSClassFromString("LCCombinedSettings"),
              let method = class_getClassMethod(bridge, selector) else { return nil }
        typealias Read = @convention(c) (AnyClass, Selector) -> Unmanaged<NSDictionary>
        let read = unsafeBitCast(method_getImplementation(method), to: Read.self)
        return read(bridge, selector).takeUnretainedValue() as? [String: Any]
    }

    static var isAvailable: Bool { configuration != nil }

    static var networkAssistantEnabled: Bool {
        !isShortcut && configuration?["networkAssistantEnabled"] as? Bool == true
    }

    @MainActor
    static func runNetworkAssistant(_ operation: String) async throws {
        let selector = NSSelectorFromString("run:completion:")
        guard let bridge = NSClassFromString("LCNetworkAssistant"),
              let method = class_getClassMethod(bridge, selector) else {
            throw NSError(domain: "NetworkAssistant", code: 1,
                          userInfo: [NSLocalizedDescriptionKey: "当前宿主未提供网络助手，请更新三合一后重试。"])
        }
        typealias Completion = @convention(block) (NSString, NSString?) -> Void
        // The host copies this completion and invokes it after the IMP call returns.
        typealias Run = @convention(c) (AnyClass, Selector, NSString, @escaping Completion) -> Void
        let run = unsafeBitCast(method_getImplementation(method), to: Run.self)
        let result: (String, String?) = await withCheckedContinuation { continuation in
            run(bridge, selector, operation as NSString) { status, message in
                continuation.resume(returning: (status as String, message as String?))
            }
        }
        if result.0 == "verified" { return }
        if result.0 == "missing" { _ = (bridge as AnyObject).perform(NSSelectorFromString("offerInstallation")) }
        throw NSError(domain: "NetworkAssistant", code: 2,
                      userInfo: [NSLocalizedDescriptionKey: result.1 ?? "未确认网络助手，请在 Live 的“三合一维护”中检测后重试。"])
    }

    static func launchURL(callbackScheme: String) -> URL? {
        let selector = NSSelectorFromString("vpnLaunchURLWithCallbackScheme:")
        guard let bridge = NSClassFromString("LCCombinedSettings"),
              let method = class_getClassMethod(bridge, selector) else { return nil }
        typealias Read = @convention(c) (AnyClass, Selector, NSString) -> Unmanaged<NSURL>?
        let read = unsafeBitCast(method_getImplementation(method), to: Read.self)
        return read(bridge, selector, callbackScheme as NSString)?.takeUnretainedValue() as URL?
    }
}
