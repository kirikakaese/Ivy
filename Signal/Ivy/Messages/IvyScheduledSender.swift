//
// Copyright 2026 kiri
// SPDX-License-Identifier: AGPL-3.0-only
//

import SignalServiceKit
import SignalUI
import UserNotifications

/// Sends scheduled messages when they are due (see
/// `IvyScheduledMessage.decision(for:now:)` for which device sends).
@MainActor
final class IvyScheduledSender {

    static let shared = IvyScheduledSender()

    /// Posted on the main thread when scheduled messages changed.
    static let scheduledDidChange = Notification.Name("IvyScheduledDidChange")

    private var isStarted = false
    private var timer: Timer?
    /// Whether messages queued while this device was away have been received. Until then its copy can be stale:
    /// another device may already have sent, rescheduled or deleted a message.
    private var isCaughtUp = false
    /// True only during a check that runs right after the connection was open and the queue drained. Sending and
    /// taking over wait for it: a device that is open but offline would queue its copy while another device takes over.
    private var isConfirmedOnline = false
    private var isConfirming = false

    private var store: IvyDataStore? { IvyData.shared?.store }

    /// Called when the app is ready and whenever it becomes active.
    func start() {
        if !isStarted {
            isStarted = true
            NotificationCenter.default.addObserver(self, selector: #selector(dataDidChange(_:)), name: IvyDataStore.dataDidChange, object: nil)
        }
        IvyScheduledStore.removeOldSent(store: store)
        isCaughtUp = false
        Task {
            try? await SSKEnvironment.shared.messageProcessorRef.waitForFetchingAndProcessing()
            isCaughtUp = true
            check()
        }
    }

    @objc
    private nonisolated func dataDidChange(_ notification: Notification) {
        guard let kinds = notification.userInfo?["kinds"] as? Set<String>, kinds.contains(IvyScheduledStore.kind) else {
            return
        }
        Task { @MainActor [weak self] in
            self?.check()
            NotificationCenter.default.post(name: Self.scheduledDidChange, object: nil)
        }
    }

    // MARK: - Changing

    func schedule(_ body: MessageBody, in thread: TSThread, at date: Date) {
        guard
            let chat = IvyChatReference(thread: thread),
            let data = try? NSKeyedArchiver.archivedData(withRootObject: body, requiringSecureCoding: true)
        else {
            return
        }
        IvyScheduledStore.save(IvyScheduledMessage(
            chat: chat,
            body: data,
            previewText: body.text,
            sendAt: date,
            createdBy: IvyData.localDeviceId(),
        ), store: store)
        changed()
    }

    func reschedule(id: String, to date: Date) {
        guard var message = IvyScheduledStore.message(id: id, store: store), message.state == .pending else {
            return
        }
        message.sendAt = date
        // The device that changes the time sends it.
        message.createdBy = IvyData.localDeviceId()
        message.claimedBy = nil
        message.claimedAt = nil
        IvyScheduledStore.save(message, store: store)
        changed()
    }

    func sendNow(id: String) {
        reschedule(id: id, to: Date())
    }

    func delete(id: String) {
        IvyScheduledStore.delete(id: id, store: store)
        changed()
    }

    private func changed() {
        check()
        NotificationCenter.default.post(name: Self.scheduledDidChange, object: nil)
    }

    // MARK: - Sending

    private func check() {
        guard isCaughtUp else {
            return
        }
        timer?.invalidate()
        timer = nil
        let device = IvyData.localDeviceId()
        guard device != 0 else {
            return
        }
        let now = Date()
        var nextCheck: Date?
        var needsConfirmation = false
        let pending = IvyScheduledStore.pending(store: store)
        updateReminders(pending.filter { $0.createdBy == device && $0.sendAt > now })
        for message in pending {
            let decision = message.decision(for: device, now: now)
            if decision == .claim || decision == .send, !isConfirmedOnline {
                needsConfirmation = true
                continue
            }
            switch decision {
            case .none:
                break
            case .wait(let date):
                nextCheck = min(nextCheck ?? date, date)
            case .claim:
                var claimed = message
                claimed.claimedBy = device
                claimed.claimedAt = now
                IvyScheduledStore.save(claimed, store: store)
                let settled = now.addingTimeInterval(IvyScheduledMessage.claimSettleTime)
                nextCheck = min(nextCheck ?? settled, settled)
            case .send:
                send(message, now: now)
            }
        }
        if let nextCheck {
            let timer = Timer(fire: max(nextCheck, Date().addingTimeInterval(1)), interval: 0, repeats: false) { _ in
                Task { @MainActor in IvyScheduledSender.shared.check() }
            }
            RunLoop.main.add(timer, forMode: .common)
            self.timer = timer
        }
        if needsConfirmation {
            confirmOnlineThenCheck()
        }
    }

    /// Waits for an open connection and the messages queued meanwhile, then checks again.
    private func confirmOnlineThenCheck() {
        guard !isConfirming else {
            return
        }
        isConfirming = true
        Task {
            try? await DependenciesBridge.shared.chatConnectionManager.waitForIdentifiedConnectionToOpen()
            try? await SSKEnvironment.shared.messageProcessorRef.waitForFetchingAndProcessing()
            isConfirming = false
            isConfirmedOnline = true
            check()
            isConfirmedOnline = false
        }
    }

    // MARK: - Reminders

    private static let reminderPrefix = "ivy-scheduled-"
    /// Ivy sends at the time itself while it runs; the reminder only shows when iOS kept it from running.
    private static let reminderDelay: TimeInterval = 60

    /// One notification per message this device sends, a minute after its time, so a message waiting for a
    /// suspended app isn't silently late.
    private func updateReminders(_ messages: [IvyScheduledMessage]) {
        let prefix = Self.reminderPrefix
        let wanted = Dictionary(messages.map { (prefix + $0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let center = UNUserNotificationCenter.current()
        center.getPendingNotificationRequests { requests in
            let stale = requests.map(\.identifier).filter { $0.hasPrefix(prefix) && wanted[$0] == nil }
            center.removePendingNotificationRequests(withIdentifiers: stale)
        }
        for (identifier, message) in wanted {
            let content = UNMutableNotificationContent()
            content.body = IvyLocalizedString(
                "SCHEDULED_OPEN_TO_SEND",
                comment: "Notification when a scheduled message is due but Ivy was not running to send it.",
            )
            let fireAt = message.sendAt.addingTimeInterval(Self.reminderDelay)
            let trigger = UNTimeIntervalNotificationTrigger(timeInterval: max(fireAt.timeIntervalSinceNow, 1), repeats: false)
            center.add(UNNotificationRequest(identifier: identifier, content: content, trigger: trigger))
        }
    }

    private func send(_ message: IvyScheduledMessage, now: Date) {
        let thread = SSKEnvironment.shared.databaseStorageRef.read { tx in message.chat.thread(tx: tx) }
        guard
            let body = try? NSKeyedUnarchiver.unarchivedObject(ofClass: MessageBody.self, from: message.body),
            let thread
        else {
            Logger.warn("A scheduled message's chat or text is missing")
            return
        }
        // Marked sent first, so other devices learn of it as early as
        // possible; Signal's send queue retries until it goes out.
        var sent = message
        sent.state = .sent
        sent.sentAt = now
        IvyScheduledStore.save(sent, store: store)
        UNUserNotificationCenter.current().removePendingNotificationRequests(withIdentifiers: [Self.reminderPrefix + message.id])
        ThreadUtil.enqueueMessage(body: body, thread: thread)
        NotificationCenter.default.post(name: Self.scheduledDidChange, object: nil)
    }
}
