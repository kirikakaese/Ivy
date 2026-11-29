import AppKit
import UserNotifications

/// System notifications and the Dock badge; what they say comes from the core.
@MainActor
final class Notifier: NSObject, UNUserNotificationCenterDelegate {
    /// Opens a chat when its notification is clicked.
    var open: (Int64) -> Void = { _ in }
    var preview: NotificationPreview = .nameAndMessage
    private let center = UNUserNotificationCenter.current()

    func start() {
        center.delegate = self
        center.requestAuthorization(options: [.alert, .sound, .badge]) { _, _ in }
    }

    /// Shows as much as the preview setting allows; with nothing, neither who wrote nor what.
    func post(_ arrival: Arrival) {
        let content = UNMutableNotificationContent()
        if preview == .nothing {
            content.title = Bundle.main.object(forInfoDictionaryKey: "CFBundleName") as? String ?? ""
        } else {
            content.title = arrival.conversationTitle
                ?? (arrival.isGroup ? IvyLocalizedString("CORE_GROUP_UNNAMED") : localized("UNKNOWN_USER"))
            if let sender = arrival.sender {
                content.subtitle = sender
            }
        }
        if preview == .nameAndMessage {
            content.body = arrival.body.isEmpty ? localized("ATTACHMENT_LABEL") : arrival.body
        } else {
            content.body = localized("APN_Message")
        }
        content.sound = .default
        content.threadIdentifier = preview == .nothing ? "" : String(arrival.conversation)
        content.userInfo = ["conversation": arrival.conversation]
        center.add(UNNotificationRequest(identifier: String(arrival.message), content: content, trigger: nil))
    }

    func setBadge(_ unread: UInt32) {
        NSApp.dockTile.badgeLabel = unread > 0 ? unread.formatted() : nil
    }

    /// Shown while Ivy is in front too: the app only posts for chats other than the open one.
    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .sound, .list])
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
