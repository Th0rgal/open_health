import Security
import XCTest
@testable import OuraApp

/// Replacing the saved ring key must never destroy the last copy of the old one.
@MainActor
final class RingKeyArchiveTests: XCTestCase {
    private let a = "0123456789abcdef0123456789abcdef"
    private let b = "fedcba9876543210fedcba9876543210"
    private let c = "00112233445566778899aabbccddeeff"
    private let defaultsKeys = ["ring.serial", "ring.peripheral-uuid", "ring.last-successful-sync-at", "ring.sync-incomplete"]
    private var savedDefaults: [Any?] = []

    private let realAccount = Keychain.account

    override func setUp() async throws {
        savedDefaults = defaultsKeys.map { UserDefaults.standard.object(forKey: $0) }
        defaultsKeys.forEach { UserDefaults.standard.removeObject(forKey: $0) }
        // A throwaway account: a real ring key on this device is never read or changed.
        Keychain.account = "test-ring-auth-key-\(UUID().uuidString)"
        // Skip only for the missing entitlement; any other failure must fail the tests.
        let probe: [String: Any] = [kSecClass as String: kSecClassGenericPassword,
                                    kSecAttrAccount as String: Keychain.account]
        try XCTSkipIf(SecItemCopyMatching(probe as CFDictionary, nil) == errSecMissingEntitlement,
                      "Unsigned simulator builds have no Keychain")
        XCTAssertTrue(Keychain.saveKey(a))
        XCTAssertEqual(Keychain.loadKey(), a)
    }

    override func tearDown() async throws {
        for slot in Keychain.archivedKeys().map(\.account) + [Keychain.account] {
            SecItemDelete([kSecClass as String: kSecClassGenericPassword,
                           kSecAttrAccount as String: slot] as CFDictionary)
        }
        Keychain.account = realAccount
        for (key, value) in zip(defaultsKeys, savedDefaults) { UserDefaults.standard.set(value, forKey: key) }
    }

    func testReplacedKeysAreArchivedNewestFirst() {
        Keychain.saveKey(b, currentSerial: "RING-A")
        Keychain.saveKey(c, currentSerial: nil)
        XCTAssertEqual(Keychain.loadKey(), c)
        XCTAssertEqual(Keychain.archivedKeys().map(\.hex), [b, a])
        XCTAssertEqual(Keychain.archivedKeys().map(\.serial), [nil, "RING-A"])
    }

    func testSavingTheSameKeyArchivesNothing() {
        Keychain.saveKey(a)
        Keychain.saveKey(a.uppercased())
        XCTAssertTrue(Keychain.archivedKeys().isEmpty)
    }

    func testClearedKeyIsNotArchived() {
        Keychain.clearKey()
        Keychain.saveKey(b)
        XCTAssertTrue(Keychain.archivedKeys().isEmpty)
    }

    func testReenteringAnOldKeyLeavesNoCopyForAFactoryResetToRevive() {
        Keychain.saveKey(b)
        Keychain.saveKey(a)          // typed in again instead of switching back
        Keychain.clearKey()          // what a factory reset does
        XCTAssertEqual(Keychain.archivedKeys().map(\.hex), [b])
    }

    /// The key is saved as soon as the ring accepts it, long before the serial is known.
    func testInterruptedFirstSyncDoesNotKeepTheOldSerial() {
        UserDefaults.standard.set("RING-A", forKey: "ring.serial")
        let ring = RingSync()
        XCTAssertTrue(ring.adoptKey(b))
        XCTAssertNil(ring.knownSerial)
        XCTAssertEqual(ring.previousRing?.serial, "RING-A")
        XCTAssertEqual(ring.switchToPreviousRing(), a)
        XCTAssertEqual(ring.knownSerial, "RING-A")
        XCTAssertEqual(ring.previousRing?.hex, b)
        XCTAssertNil(ring.previousRing?.serial)
    }

    func testAdoptingTheSameKeyKeepsTheRing() {
        UserDefaults.standard.set("RING-A", forKey: "ring.serial")
        let ring = RingSync()
        XCTAssertTrue(ring.adoptKey(a))
        XCTAssertEqual(ring.knownSerial, "RING-A")
        XCTAssertNil(ring.previousRing)
    }

    func testSwitchingBackAndForthKeepsBothKeysOnce() {
        Keychain.saveKey(b, currentSerial: "RING-A")
        UserDefaults.standard.set("RING-B", forKey: "ring.serial")
        let ring = RingSync()
        XCTAssertEqual(ring.previousRing?.serial, "RING-A")
        for (hex, serial, other) in [(a, "RING-A", b), (b, "RING-B", a), (a, "RING-A", b)] {
            XCTAssertEqual(ring.switchToPreviousRing(), hex)
            XCTAssertEqual(Keychain.loadKey(), hex)
            XCTAssertEqual(ring.knownSerial, serial)
            XCTAssertEqual(Keychain.archivedKeys().map(\.hex), [other])
        }
    }

    func testSwitchForgetsTheRingBeingLeft() {
        Keychain.saveKey(b, currentSerial: nil)
        let d = UserDefaults.standard
        d.set("RING-B", forKey: "ring.serial")
        d.set(UUID().uuidString, forKey: "ring.peripheral-uuid")
        d.set(Date().timeIntervalSince1970, forKey: "ring.last-successful-sync-at")
        d.set(true, forKey: "ring.sync-incomplete")
        let ring = RingSync()
        XCTAssertEqual(ring.switchToPreviousRing(), a)
        XCTAssertNil(ring.knownSerial, "a factory reset must not trust the other ring's serial")
        XCTAssertNil(ring.lastSuccessfulSyncAt)
        XCTAssertFalse(ring.hasIncompleteSync)
        for key in defaultsKeys { XCTAssertNil(d.object(forKey: key), key) }
    }

    func testSwitchRefusedWhileBusyOrWithoutAnArchive() {
        let ring = RingSync()
        XCTAssertNil(ring.switchToPreviousRing())
        XCTAssertEqual(Keychain.loadKey(), a)
        Keychain.saveKey(b)
        ring.busy = true
        XCTAssertNil(ring.switchToPreviousRing())
        XCTAssertEqual(Keychain.loadKey(), b)
        XCTAssertEqual(Keychain.archivedKeys().map(\.hex), [a])
    }
}
