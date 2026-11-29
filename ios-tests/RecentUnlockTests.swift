import Foundation
import SideInstallerFFI
import XCTest
@testable import SideInstaller

@MainActor
final class RecentUnlockTests: XCTestCase {
    func testRecentUnlockCannotTriggerFreshPairing() {
        let failure = DeviceConnection.TunnelError(
            kind: TunnelFailureRecentUnlock, advice: "Unlock and retry",
            underlying: DeviceConnection.FFIError(code: 103, subCode: 8, message: "recent unlock required"))
        XCTAssertFalse(failure.repairingCouldHelp)
        XCTAssertFalse(Engine.shouldRepairPairing(after: failure, reused: true, canSelfPair: true))
        XCTAssertFalse(Engine.shouldRepairPairing(after: failure, reused: true, canSelfPair: false))
    }

    func testActualRejectedPairingStillAllowsExistingRecovery() {
        let failure = DeviceConnection.TunnelError(
            kind: TunnelFailurePairVerify, advice: "Pairing was rejected",
            underlying: DeviceConnection.FFIError(code: 103, subCode: 5, message: "pair verify failed"))
        XCTAssertTrue(Engine.shouldRepairPairing(after: failure, reused: true, canSelfPair: true))
        XCTAssertFalse(Engine.shouldRepairPairing(after: failure, reused: false, canSelfPair: true))
        XCTAssertFalse(Engine.shouldRepairPairing(after: failure, reused: true, canSelfPair: false))
        let unreachable = DeviceConnection.TunnelError(kind: TunnelFailureRsdUnreachable,
            advice: "No route", underlying: failure.underlying)
        XCTAssertFalse(Engine.shouldRepairPairing(after: unreachable, reused: true, canSelfPair: true))
    }
}
