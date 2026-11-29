import AppKit
import Foundation
import SwiftUI
import UniformTypeIdentifiers

/// Bridges the core to SwiftUI: holds what the core reports, decides nothing.
@MainActor
final class AppModel: ObservableObject {
    enum Screen {
        case starting
        case failed(String)
        /// The Swift app's data is on this Mac; this version cannot take it over yet and must not link beside it.
        case existingData(LegacySummary)
        case link
        case linked(AccountSummary)
    }

    enum Link {
        case connecting
        case code(QrCode)
        case registering
        case failed(title: String, message: String)
    }

    @Published var screen: Screen = .starting
    @Published var link: Link = .connecting
    @Published var conversations: [Conversation] = []
    @Published var selected: Int64?
    /// The open chat's messages, newest first.
    @Published var messages: [ChatMessage] = []
    @Published var hasOlder = false
    /// Nil until linked.
    @Published var settings: Settings?
    private var receiving: Task<Void, Never>?
    private let notifier = Notifier()

    private var core: Core?
    /// The running link attempt; callbacks from any other attempt are ignored.
    private var attempt: Int?
    private var attempts = 0

    func start() {
        // The window's task runs again each time the window reopens.
        guard case .starting = screen else { return }
        Task.detached {
            let (core, screen) = Self.open()
            await MainActor.run {
                self.core = core
                self.screen = screen
                switch screen {
                case .link: self.startLinking()
                case .linked: self.startReceiving()
                default: break
                }
            }
        }
    }

    /// Off the main thread: Keychain, database open and the old database's counts can take a while.
    private nonisolated static func open() -> (Core?, Screen) {
        let files = FileManager.default
        let appGroup = Bundle.main.object(forInfoDictionaryKey: "IvyAppGroup") as? String ?? ""
        guard let group = files.containerURL(forSecurityApplicationGroupIdentifier: appGroup) else {
            return (nil, .failed(IvyLocalizedString("CORE_NO_APP_GROUP_MESSAGE")))
        }

        // Any trace of the Swift app's database stops here, so this Mac never links beside data it should take over.
        let legacy = group.appendingPathComponent("grdb/signal.sqlite")
        if files.fileExists(atPath: legacy.path) {
            guard
                let key = try? Keychain.read(Keychain.legacy),
                let summary = try? legacySummary(databasePath: legacy.path, keySpec: key)
            else {
                return (nil, .failed(IvyLocalizedString("CORE_EXISTING_DATA_UNREADABLE_MESSAGE")))
            }
            return (nil, .existingData(summary))
        }

        do {
            // Not `grdb…`: the Swift app deletes folders with that prefix.
            let folder = group.appendingPathComponent("ivy-core", isDirectory: true)
            try files.createDirectory(at: folder, withIntermediateDirectories: true)
            let key: Data
            if let stored = try Keychain.read(Keychain.core) {
                key = stored
            } else {
                key = newKeySpec()
                try Keychain.add(key, Keychain.core)
            }
            let version = ProcessInfo.processInfo.operatingSystemVersion
            let core = try Core(
                databasePath: folder.appendingPathComponent("core.sqlite").path,
                keySpec: key,
                osVersion: "macOS/\(version.majorVersion).\(version.minorVersion)"
            )
            if let account = try core.account() {
                return (core, .linked(account))
            }
            return (core, .link)
        } catch {
            return (nil, .failed(error.localizedDescription))
        }
    }

    func startLinking() {
        guard let core, attempt == nil else { return }
        attempts += 1
        let current = attempts
        attempt = current
        link = .connecting
        let name = Host.current().localizedName ?? "Mac"
        let listener = Listener { [weak self] state in
            Task { @MainActor in
                guard let self, self.attempt == current else { return }
                switch state {
                case .showCode(let code): self.link = .code(code)
                case .registering: self.link = .registering
                }
            }
        }
        Task {
            do {
                let account = try await core.link(deviceName: name, listener: listener)
                attempt = nil
                screen = .linked(account)
                startReceiving()
            } catch {
                attempt = nil
                link = Self.failure(error)
            }
        }
    }

    /// Keeps the core connected for as long as the app runs; it returns only when this Mac was unlinked.
    private func startReceiving() {
        guard let core, receiving == nil else { return }
        notifier.open = { [weak self] in self?.open($0) }
        notifier.start()
        loadSettings()
        syncHistory()
        reloadConversations()
        let listener = ConversationsListenerImpl(
            onChange: { [weak self] in
                Task { @MainActor in self?.reloadConversations() }
            },
            onArrival: { [weak self] arrival in
                Task { @MainActor in
                    guard let self else { return }
                    // Not for the chat being looked at.
                    if NSApp.isActive && self.selected == arrival.conversation { return }
                    self.notifier.post(arrival)
                }
            }
        )
        receiving = Task {
            do {
                try await core.receive(listener: listener)
            } catch {}
            screen = .failed(localized("UNLINKED_WARNING"))
        }
    }

    func loadSettings() {
        settings = try? core?.settings()
        notifier.preview = settings?.notificationPreview ?? .nameAndMessage
    }

    func setNotificationPreview(_ preview: NotificationPreview) {
        try? core?.setNotificationPreview(preview: preview)
        loadSettings()
    }

    private func reloadConversations() {
        if let selected {
            // New messages in the open chat are seen as they arrive.
            _ = try? core?.markRead(conversation: selected)
            loadMessages(count: max(Self.page, messages.count))
        }
        conversations = (try? core?.conversations()) ?? conversations
        loadTyping()
        if let unread = try? core?.unreadTotal() {
            notifier.setBadge(unread)
        }
    }

    private static let page = 50

    func open(_ conversation: Int64?) {
        selected = conversation
        messages = []
        replyingTo = nil
        loadTyping()
        guard let conversation else { return }
        _ = try? core?.markRead(conversation: conversation)
        loadMessages(count: Self.page)
        conversations = (try? core?.conversations()) ?? conversations
    }

    func loadOlder() {
        guard let selected, let oldest = messages.last?.id,
            let older = try? core?.messages(conversation: selected, before: oldest, limit: UInt32(Self.page))
        else { return }
        messages += older
        hasOlder = older.count == Self.page
    }

    /// Names of those typing in the open chat ('' when unknown).
    @Published var typing: [String] = []
    private var typingRefresh: Task<Void, Never>?

    /// Asks the core who is typing; while someone is, again once their indicator may have expired.
    private func loadTyping() {
        typing = selected.flatMap { try? core?.typing(conversation: $0) } ?? []
        typingRefresh?.cancel()
        guard !typing.isEmpty else { return }
        typingRefresh = Task {
            // The core's TYPING_SHOWN_MS.
            try? await Task.sleep(for: .seconds(15))
            if !Task.isCancelled { loadTyping() }
        }
    }

    func composing(_ typing: Bool) {
        guard let core, let selected else { return }
        Task { try? await core.composing(conversation: selected, typing: typing) }
    }

    enum History {
        case none
        case syncing
        /// It may still work at the next launch.
        case failed
    }

    @Published var history: History = .none

    /// Imports the phone's message history after linking, while messages keep arriving.
    private func syncHistory() {
        guard let core, (try? core.historyPending()) == true else { return }
        history = .syncing
        Task {
            do {
                _ = try await core.syncHistory()
                history = .none
            } catch {
                history = .failed
            }
            reloadConversations()
        }
    }

    /// The message the composer replies to.
    @Published var replyingTo: ChatMessage?

    func send(_ text: String) {
        guard let core, let selected,
            let message = try? core.queueText(conversation: selected, text: text, replyTo: replyingTo?.id)
        else { return }
        replyingTo = nil
        composing(false)
        reloadConversations()
        deliver(message)
    }

    /// Sends a file the user picked; the composer's text goes with it as its caption.
    func send(file url: URL, caption: String) {
        guard let core, let selected, let data = try? Data(contentsOf: url) else { return }
        let type = UTType(filenameExtension: url.pathExtension)?.preferredMIMEType ?? "application/octet-stream"
        guard let message = try? core.queueAttachment(
            conversation: selected, data: data, contentType: type, fileName: url.lastPathComponent, caption: caption)
        else { return }
        reloadConversations()
        deliver(message)
    }

    func retry(_ message: Int64) {
        guard (try? core?.retry(message: message)) == true else { return }
        reloadConversations()
        deliver(message)
    }

    private func deliver(_ message: Int64) {
        guard let core else { return }
        Task {
            // The message's status records the outcome; the chat shows it.
            try? await core.deliver(message: message)
            reloadConversations()
        }
    }

    /// Set when a reaction, edit or delete didn't go out; the chat shows it.
    @Published var updateFailed = false

    /// Reacts with `emoji`, or takes this account's reaction back with nil.
    func react(_ message: Int64, _ emoji: String?) {
        update { try await $0.react(message: message, emoji: emoji) }
    }

    func edit(_ message: Int64, _ text: String) {
        update { try await $0.edit(message: message, text: text) }
    }

    func deleteForEveryone(_ message: Int64) {
        update { try await $0.deleteForEveryone(message: message) }
    }

    private func update(_ send: @escaping (Core) async throws -> Void) {
        guard let core else { return }
        Task {
            do {
                try await send(core)
            } catch {
                updateFailed = true
            }
            reloadConversations()
        }
    }

    @Published var failedDownloads: Set<Int64> = []
    private var downloading: Set<Int64> = []

    func download(_ attachment: Int64) {
        guard let core, downloading.insert(attachment).inserted else { return }
        failedDownloads.remove(attachment)
        Task {
            do {
                try await core.download(attachment: attachment)
            } catch {
                failedDownloads.insert(attachment)
            }
            downloading.remove(attachment)
            reloadConversations()
        }
    }

    func attachmentData(_ attachment: Int64) -> Data? {
        try? core?.attachmentData(attachment: attachment)
    }

    private func loadMessages(count: Int) {
        guard let selected, let page = try? core?.messages(conversation: selected, before: nil, limit: UInt32(count)) else { return }
        messages = page
        hasOlder = page.count == count
    }

    /// Picks the translated text for a core error.
    private static func failure(_ error: Error) -> Link {
        switch error as? CoreError {
        case .DeviceLimit:
            .failed(title: localized("MULTIDEVICE_PAIRING_MAX_DESC"), message: localized("MULTIDEVICE_PAIRING_MAX_RECOVERY"))
        case .Obsolete:
            .failed(
                title: localized("SECONDARY_LINKING_ERROR_OBSOLETE_LINKED_DEVICE_TITLE"),
                message: localized("SECONDARY_LINKING_ERROR_OBSOLETE_LINKED_DEVICE_MESSAGE"))
        case .Network:
            .failed(title: localized("ERROR_NETWORK_FAILURE"), message: IvyLocalizedString("CORE_LINK_NETWORK_MESSAGE"))
        // During linking the database is only written after Signal accepted the device.
        case .Database:
            .failed(
                title: localized("SECONDARY_LINKING_ERROR_WAITING_FOR_SCAN"),
                message: IvyLocalizedString("CORE_LINK_SAVE_FAILED_MESSAGE"))
        default:
            .failed(
                title: localized("SECONDARY_LINKING_ERROR_WAITING_FOR_SCAN"),
                message: IvyLocalizedString("CORE_LINK_FAILED_MESSAGE"))
        }
    }

    private final class ConversationsListenerImpl: ConversationsListener, @unchecked Sendable {
        let onChange: () -> Void
        let onArrival: (Arrival) -> Void
        init(onChange: @escaping () -> Void, onArrival: @escaping (Arrival) -> Void) {
            self.onChange = onChange
            self.onArrival = onArrival
        }
        func conversationsChanged() { onChange() }
        func messageArrived(arrival: Arrival) { onArrival(arrival) }
    }

    private final class Listener: LinkListener, @unchecked Sendable {
        let onState: (LinkState) -> Void
        init(_ onState: @escaping (LinkState) -> Void) { self.onState = onState }
        func linkState(state: LinkState) { onState(state) }
    }
}
