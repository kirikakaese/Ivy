//
// Copyright 2026 kiri
// SPDX-License-Identifier: AGPL-3.0-only
//

import Foundation
import UserNotifications

/// Keeps events working on this device: schedules their alerts.
public final class IvyEventManager {

    public static let shared = IvyEventManager()

    /// Posted on the main thread when events changed.
    public static let eventsDidChange = Notification.Name("IvyEventsDidChange")

    private var isStarted = false

    private var store: IvyDataStore? { IvyData.shared?.store }

    /// Called when the app is ready and whenever it becomes active.
    public func start() {
        AssertIsOnMainThread()
        if !isStarted {
            isStarted = true
            NotificationCenter.default.addObserver(
                self,
                selector: #selector(dataDidChange(_:)),
                name: IvyDataStore.dataDidChange,
                object: nil,
            )
        }
        refresh()
    }

    @objc
    private func dataDidChange(_ notification: Notification) {
        guard let kinds = notification.userInfo?["kinds"] as? Set<String>, kinds.contains(IvyEventStore.kind) else {
            return
        }
        refresh()
    }

    public func refresh() {
        AssertIsOnMainThread()
        let events = IvyEventStore.all(store: store)
        updateSourceTimestamps(events)
        Task {
            await IvyEventNotifications.reschedule(events)
        }
        NotificationCenter.default.post(name: Self.eventsDidChange, object: nil)
    }

    public func allEvents() -> [IvyEvent] {
        return IvyEventStore.all(store: store)
    }

    public func event(id: String) -> IvyEvent? {
        return IvyEventStore.event(id: id, store: store)
    }

    public func save(_ event: IvyEvent) {
        IvyEventStore.save(event, store: store)
        refresh()
    }

    public func delete(id: String) {
        IvyEventStore.delete(id: id, store: store)
        refresh()
    }

    /// Imports the events of an `.ics` file.
    public func importCalendar(_ text: String) throws -> (added: Int, updated: Int) {
        let events = try IvyICS.parse(text)
        let result = IvyEventStore.importEvents(events, store: store)
        refresh()
        return result
    }

    // MARK: - Messages that go away

    private let sourceLock = NSLock()
    private var sourceTimestamps: Set<UInt64>?

    private func updateSourceTimestamps(_ events: [IvyEvent]) {
        let timestamps = Set(events.compactMap { $0.source?.message.timestamp })
        sourceLock.lock()
        sourceTimestamps = timestamps
        sourceLock.unlock()
    }

    func linksToMessage(timestamp: UInt64) -> Bool {
        sourceLock.lock()
        let cached = sourceTimestamps
        sourceLock.unlock()
        // As for tasks: the main app keeps the timestamps, extensions read the store.
        if let cached, CurrentAppContext().isMainApp {
            return cached.contains(timestamp)
        }
        return IvyEventStore.all(store: store).contains { $0.source?.message.timestamp == timestamp }
    }

    func removeSources(_ messages: Set<IvyMessageReference>) {
        let changed = IvyEventStore.removeSources(messages, store: store)
        if !changed.isEmpty {
            refresh()
        }
    }
}

/// Removes the link and quote from tasks and events whose message goes away,
/// and the message's star.
public enum IvyMessageLinks {

    /// Called when a message is deleted, disappears, or is deleted for
    /// everyone.
    public static func messageWillGoAway(_ message: TSMessage, tx: DBWriteTransaction) {
        let tasks = IvyTaskManager.shared
        let events = IvyEventManager.shared
        let linkedFromTask = tasks.linksToMessage(timestamp: message.timestamp)
        let linkedFromEvent = events.linksToMessage(timestamp: message.timestamp)
        let isStarred = IvyStarManager.shared.linksToMessage(timestamp: message.timestamp)
        guard
            linkedFromTask || linkedFromEvent || isStarred,
            let thread = message.thread(tx: tx),
            let reference = IvyMessageReference(message: message, thread: thread)
        else {
            return
        }
        guard CurrentAppContext().isMainApp else {
            // Extensions keep no managers: the stores change directly, and the app picks it up as it does
            // any change from another process.
            tx.addSyncCompletion {
                let store = IvyData.shared?.store
                if linkedFromTask {
                    _ = IvyTaskStore.removeSources([reference], store: store)
                }
                if linkedFromEvent {
                    _ = IvyEventStore.removeSources([reference], store: store)
                }
                if isStarred {
                    IvyStarStore.delete(message: reference, store: store)
                }
            }
            return
        }
        tx.addSyncCompletion {
            DispatchQueue.main.async {
                if linkedFromTask {
                    IvyTaskManager.shared.removeSources([reference])
                }
                if linkedFromEvent {
                    IvyEventManager.shared.removeSources([reference])
                }
                if isStarred {
                    IvyStarManager.shared.removeStars([reference])
                }
            }
        }
    }
}

// MARK: - Notifications

/// Alerts for events. Only the next occurrence of each event is scheduled,
/// and only the soonest ones, because the system keeps a limited number of
/// pending notifications per app.
public enum IvyEventNotifications {

    public static let categoryIdentifier = "Ivy.event"
    static let identifierPrefix = "ivy-event-"
    public static let eventIdKey = "Ivy.eventId"

    /// At most this many event alerts are pending at a time.
    static let maxScheduled = 24

    public static var categories: Set<UNNotificationCategory> {
        [UNNotificationCategory(identifier: categoryIdentifier, actions: [], intentIdentifiers: [], options: [])]
    }

    public static func isEvent(_ request: UNNotificationRequest) -> Bool {
        request.content.categoryIdentifier == categoryIdentifier
    }

    public static func eventId(of request: UNNotificationRequest) -> String? {
        guard isEvent(request) else {
            return nil
        }
        return request.content.userInfo[eventIdKey] as? String
    }

    /// The soonest alerts after `now`: event, occurrence start and alert date.
    public static func scheduled(_ events: [IvyEvent], after now: Date, calendar: Calendar = .current) -> [(event: IvyEvent, start: Date, alertAt: Date)] {
        var result = [(event: IvyEvent, start: Date, alertAt: Date)]()
        for event in events {
            guard let minutes = event.alertMinutes else {
                continue
            }
            let lead = TimeInterval(minutes * 60)
            let allDayAtStart = event.isAllDay && minutes == 0
            func alert(for start: Date) -> Date {
                guard allDayAtStart else {
                    return start.addingTimeInterval(-lead)
                }
                return calendar.date(bySettingHour: IvyTask.allDayReminderHour, minute: 0, second: 0, of: start) ?? start
            }
            // The first occurrence whose alert is still ahead. An all-day event's "at start" alert comes at 9:00,
            // after its day began, so today's occurrence still counts until then.
            let from = allDayAtStart ? calendar.startOfDay(for: now) : now.addingTimeInterval(lead)
            guard var start = event.nextStart(onOrAfter: from, calendar: calendar) else {
                continue
            }
            if alert(for: start) <= now {
                guard
                    let nextDay = calendar.date(byAdding: .day, value: 1, to: calendar.startOfDay(for: start)),
                    let next = event.nextStart(onOrAfter: nextDay, calendar: calendar)
                else {
                    continue
                }
                start = next
            }
            let alertAt = alert(for: start)
            if alertAt > now {
                result.append((event, start, alertAt))
            }
        }
        return Array(result.sorted { $0.alertAt < $1.alertAt }.prefix(maxScheduled))
    }

    static func reschedule(_ events: [IvyEvent]) async {
        let center = UNUserNotificationCenter.current()
        let wanted = scheduled(events, after: Date())
        let wantedIds = Set(wanted.map { identifierPrefix + $0.event.id })
        let pending = await center.pendingNotificationRequests().filter(isEvent)
        center.removePendingNotificationRequests(withIdentifiers: pending.map(\.identifier).filter { !wantedIds.contains($0) })

        let timeFormatter = DateFormatter()
        timeFormatter.doesRelativeDateFormatting = true
        timeFormatter.dateStyle = .medium
        for (event, start, alertAt) in wanted {
            timeFormatter.timeStyle = event.isAllDay ? .none : .short
            let content = UNMutableNotificationContent()
            content.title = event.title
            content.body = [timeFormatter.string(from: start), event.location].filter { !$0.isEmpty }.joined(separator: " · ")
            content.sound = .default
            content.categoryIdentifier = categoryIdentifier
            content.threadIdentifier = categoryIdentifier
            content.userInfo = [eventIdKey: event.id]
            let trigger = UNTimeIntervalNotificationTrigger(timeInterval: max(alertAt.timeIntervalSinceNow, 1), repeats: false)
            do {
                try await center.add(UNNotificationRequest(identifier: identifierPrefix + event.id, content: content, trigger: trigger))
            } catch {
                Logger.warn("Couldn't schedule an event alert: \(error)")
            }
        }
    }
}
