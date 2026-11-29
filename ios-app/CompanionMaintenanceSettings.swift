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

    static func launchURL(callbackScheme: String) -> URL? {
        let selector = NSSelectorFromString("vpnLaunchURLWithCallbackScheme:")
        guard let bridge = NSClassFromString("LCCombinedSettings"),
              let method = class_getClassMethod(bridge, selector) else { return nil }
        typealias Read = @convention(c) (AnyClass, Selector, NSString) -> Unmanaged<NSURL>?
        let read = unsafeBitCast(method_getImplementation(method), to: Read.self)
        return read(bridge, selector, callbackScheme as NSString)?.takeUnretainedValue() as URL?
    }
}
