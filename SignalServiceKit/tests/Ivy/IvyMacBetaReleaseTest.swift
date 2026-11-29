//
// Copyright 2026 kiri
// SPDX-License-Identifier: AGPL-3.0-only
//

import CryptoKit
import XCTest

@testable import SignalServiceKit

final class IvyMacBetaReleaseTest: XCTestCase {

    private let sha = String(repeating: "ab", count: 32)
    private let key = Curve25519.Signing.PrivateKey()

    private func signature(_ tag: String, sha: String? = nil) -> String {
        let number = Int(tag.dropFirst("mac-beta-".count)) ?? 0
        let message = IvyMacBetaRelease.signedMessage(number: number, sha256: sha ?? self.sha)
        return try! key.signature(for: message).base64EncodedString()
    }

    private func release(_ tag: String, notes: String? = nil, asset: String = "Ivy-Mac-Beta.zip", draft: Bool = false) -> [String: Any] {
        [
            "tag_name": tag,
            "draft": draft,
            "body": notes ?? "Mac beta built from abc123.\n\nSHA-256: \(sha)\nSignature: \(signature(tag))\n",
            "assets": [["name": asset, "browser_download_url": "https://github.com/x/\(tag)/\(asset)"]],
        ]
    }

    func testPicksTheNewestBeta() throws {
        let json = try JSONSerialization.data(withJSONObject: [
            release("mac-beta-134"),
            release("catalyst-libsignal-v0.105.0-2", asset: "libsignal.tar.gz"),
            release("mac-beta-136"),
            release("mac-beta-140", draft: true),
            release("mac-beta-139", notes: "no checksum"),
            release("mac-beta-135"),
        ])
        let newest = try XCTUnwrap(IvyMacBetaRelease.newest(inReleasesJSON: json, signedBy: key.publicKey))
        XCTAssertEqual(newest.number, 136)
        XCTAssertEqual(newest.sha256, sha)
        XCTAssertEqual(newest.zipURL.absoluteString, "https://github.com/x/mac-beta-136/Ivy-Mac-Beta.zip")
    }

    func testChangesComeFromTheNotes() throws {
        let notes = "Mac beta built from abc.\n\nChanges:\n- Cleaner window\n- Fix a crash\n\nSHA-256: \(sha)\nSignature: \(signature("mac-beta-150"))\n"
        XCTAssertEqual(IvyMacBetaRelease.changes(inNotes: notes), ["Cleaner window", "Fix a crash"])
        XCTAssertEqual(IvyMacBetaRelease.changes(inNotes: "SHA-256: \(sha)"), [])
        let json = try JSONSerialization.data(withJSONObject: [release("mac-beta-150", notes: notes)])
        XCTAssertEqual(
            try XCTUnwrap(IvyMacBetaRelease.newest(inReleasesJSON: json, signedBy: key.publicKey)).changes,
            ["Cleaner window", "Fix a crash"],
        )
    }

    func testOnlySignedBetasAreOffered() throws {
        let other = Curve25519.Signing.PrivateKey()
        let forged = "SHA-256: \(sha)\nSignature: \(try other.signature(for: IvyMacBetaRelease.signedMessage(number: 200, sha256: sha)).base64EncodedString())"
        // A newer number with an older beta's signature: the number is signed too.
        let renumbered = "SHA-256: \(sha)\nSignature: \(signature("mac-beta-136"))"
        let json = try JSONSerialization.data(withJSONObject: [
            release("mac-beta-136"),
            release("mac-beta-200", notes: forged),
            release("mac-beta-201", notes: renumbered),
            release("mac-beta-202", notes: "SHA-256: \(sha)"),
        ])
        XCTAssertEqual(IvyMacBetaRelease.newest(inReleasesJSON: json, signedBy: key.publicKey)?.number, 136)
    }

    func testChecksumComesFromTheNotes() {
        XCTAssertEqual(IvyMacBetaRelease.sha256(inNotes: "SHA-256: \(sha)"), sha)
        XCTAssertNil(IvyMacBetaRelease.sha256(inNotes: "SHA-256: short"))
        XCTAssertNil(IvyMacBetaRelease.newest(inReleasesJSON: Data("not json".utf8)))
    }
}
