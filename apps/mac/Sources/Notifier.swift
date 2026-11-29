import AppKit
import UserNotifications

/// System notifications and the Dock badge; what they say comes from the core.
@MainActor
final class Notifier: NSObject, UNUserNotificationCenterDelegate {
    /// Opens a chat when its notification is clicked.
    var open: (Int64) -> Void = { _ in }
    private let center = UNUserNotificationCenter.current()

    func start() {
        center.delegate = self
        center.requestAuthorization(options: [.alert, .sound, .badge]) { _, _ in }
    }

    // shortcut: always name and text, the Swift app's default; the settings slice adds the preview choice.
    func post(_ arrival: Arrival) {
        let content = UNMutableNotificationContent()
        content.title = arrival.conversationTitle
            ?? (arrival.isGroup ? IvyLocalizedString("CORE_GROUP_UNNAMED") : localized("UNKNOWN_USER"))
        if let sender = arrival.sender {
            content.subtitle = sender
        }
        content.body = arrival.body.isEmpty ? localized("ATTACHMENT_LABEL") : arrival.body
        content.sound = .default
        content.threadIdentifier = String(arrival.conversation)
        content.userInfo = ["conversation": arrival.conversation]
        center.add(UNNotificationRequest(identifier: String(arrival.message), content: content, trigger: nil))
    }

    func setBadge(_ unread: UInt32) {
        NSApp.dockTile.badgeLabel = unread > 0 ? unread.formatted() : nil
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        if let conversation = response.notification.request.content.userInfo["conversation"] as? Int64 {
            Task { @MainActor in
                NSApp.activate(ignoringOtherApps: true)
                self.open(conversation)
            }
        }
        completionHandler()
    }
}
