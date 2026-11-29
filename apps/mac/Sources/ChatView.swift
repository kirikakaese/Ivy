import SwiftUI

/// The open chat: newest message at the bottom, older ones loaded while scrolling up.
struct ChatView: View {
    @ObservedObject var model: AppModel

    /// Who VoiceOver names for incoming messages in a one-to-one chat.
    private var contact: String {
        model.conversations.first { $0.id == model.selected }?.title ?? localized("UNKNOWN_USER")
    }


    /// "Typing…" in a one-to-one chat; in a group, who.
    private var typingText: String {
        let names = model.typing.filter { !$0.isEmpty }
        guard !names.isEmpty else { return IvyLocalizedString("CORE_TYPING") }
        return String(format: IvyLocalizedString("CORE_TYPING_FORMAT"), names.formatted(.list(type: .and)))
    }

    var body: some View {
        VStack(spacing: 0) {
            messages
            Divider()
            if !model.typing.isEmpty {
                Text(typingText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, Design.Space.xl)
                    .padding(.vertical, Design.Space.xs)
            }
            if let reply = model.replyingTo {
                ReplyBanner(message: reply, contact: contact) { model.replyingTo = nil }
            }
            Composer(send: { model.send($0) }, attach: { model.send(file: $0, caption: $1) }, typing: { model.composing($0) })
                .id(model.selected)
        }
        .alert(localized("SEND_FAILED_NOTIFICATION_BODY"), isPresented: $model.updateFailed) {}
    }

    private var messages: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(spacing: Design.Space.s) {
                    if model.hasOlder {
                        ProgressView()
                            .onAppear { model.loadOlder() }
                    }
                    ForEach(model.messages.reversed(), id: \.id) { message in
                        MessageBubble(message: message, contact: contact, model: model) { model.retry(message.id) }
                    }
                }
                .padding(Design.Space.xl)
            }
            // Opening a chat or a new message shows the newest; loading older ones doesn't move the view.
            .onChange(of: model.messages.first?.id) { newest in
                if let newest {
                    proxy.scrollTo(newest, anchor: .bottom)
                }
            }
        }
    }
}

struct MessageBubble: View {
    let message: ChatMessage
    let contact: String
    @ObservedObject var model: AppModel
    let retry: () -> Void
    @State private var editing = false
    @State private var draft = ""
    @State private var confirmingDelete = false

    /// The reactions offered, as in Signal's default set.
    private static let emoji = ["❤️", "👍", "👎", "😂", "😮", "😢"]

    private var text: String {
        if message.deleted {
            return localized(message.outgoing ? "YOU_DELETED_THIS_MESSAGE" : "THIS_MESSAGE_WAS_DELETED")
        }
        return message.body.isEmpty ? localized("ATTACHMENT_LABEL") : message.body
    }

    private var time: String {
        let date = Date(timeIntervalSince1970: TimeInterval(message.sentAtMs) / 1000)
        return Calendar.current.isDateInToday(date)
            ? date.formatted(date: .omitted, time: .shortened)
            : date.formatted(date: .abbreviated, time: .shortened)
    }

    private var status: String? {
        switch message.status {
        case .done:
            switch message.receipt {
            case _ where !message.outgoing: nil
            case .none: localized("MESSAGE_STATUS_SENT")
            case .delivered: localized("MESSAGE_STATUS_DELIVERED")
            case .read: localized("MESSAGE_STATUS_READ")
            }
        case .sending: localized("MESSAGE_STATUS_SENDING")
        case .failed: localized("MESSAGE_STATUS_FAILED_SHORT")
        }
    }

    private func quoteAuthor(_ quote: Quote) -> String {
        quote.fromMe ? localized("YOU") : (quote.author ?? contact)
    }

    /// One tick sent, a ring delivered, a filled ring read.
    private var tick: String? {
        guard message.outgoing, message.status == .done else { return nil }
        switch message.receipt {
        case .none: return "checkmark"
        case .delivered: return "checkmark.circle"
        case .read: return "checkmark.circle.fill"
        }
    }

    var body: some View {
        VStack(alignment: message.outgoing ? .trailing : .leading, spacing: Design.Space.xs) {
            bubble
            if !message.reactions.isEmpty {
                HStack(spacing: Design.Space.xs) {
                    ForEach(message.reactions, id: \.emoji) { reaction in
                        Text(reaction.count > 1 ? "\(reaction.emoji) \(reaction.count)" : reaction.emoji)
                            .font(.caption)
                            .padding(.horizontal, Design.Space.s)
                            .padding(.vertical, Design.Space.xs / 2)
                            .background(Color(nsColor: .controlBackgroundColor), in: Capsule())
                            .overlay(Capsule().strokeBorder(reaction.mine ? Design.accent : Color(nsColor: .separatorColor)))
                    }
                }
                .accessibilityElement(children: .combine)
            }
            if message.status == .failed {
                HStack(spacing: Design.Space.s) {
                    Label(localized("MESSAGE_STATUS_FAILED_SHORT"), systemImage: "exclamationmark.circle")
                        .foregroundStyle(.red)
                    Button(localized("SEND_AGAIN_BUTTON"), action: retry)
                }
                .font(.caption)
            }
        }
        .frame(maxWidth: .infinity, alignment: message.outgoing ? .trailing : .leading)
        .contextMenu { if !message.deleted && message.status == .done { actions } }
        .confirmationDialog(
            localized("MESSAGE_ACTION_DELETE_FOR_EVERYONE_CONFIRMATION"), isPresented: $confirmingDelete
        ) {
            Button(localized("MESSAGE_ACTION_DELETE_FOR_EVERYONE"), role: .destructive) {
                model.deleteForEveryone(message.id)
            }
        }
        .sheet(isPresented: $editing) {
            VStack(alignment: .leading, spacing: Design.Space.m) {
                Text(localized("MESSAGE_ACTION_EDIT_MESSAGE")).font(.headline)
                TextField("", text: $draft, axis: .vertical)
                    .lineLimit(1...8)
                    .accessibilityLabel(localized("MESSAGE_ACTION_EDIT_MESSAGE"))
                HStack {
                    Spacer()
                    Button(localized("TXT_CANCEL_TITLE"), role: .cancel) { editing = false }
                        .keyboardShortcut(.cancelAction)
                    Button(localized("ALERT_SAVE")) {
                        model.edit(message.id, draft)
                        editing = false
                    }
                    .keyboardShortcut(.defaultAction)
                    .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || draft == message.body)
                }
            }
            .padding(Design.Space.xl)
            .frame(width: Design.textColumn)
        }
    }

    /// Reactions for any message; edit and delete for everyone for own recent ones.
    @ViewBuilder private var actions: some View {
        let mine = message.reactions.first { $0.mine }?.emoji
        ForEach(Self.emoji, id: \.self) { emoji in
            // Choosing the reaction already given takes it back.
            Button(emoji == mine ? "\(emoji) ✓" : emoji) { model.react(message.id, emoji == mine ? nil : emoji) }
        }
        Divider()
        Button(localized("MESSAGE_ACTION_REPLY")) { model.replyingTo = message }
        if !message.body.isEmpty {
            Button(localized("MESSAGE_ACTION_COPY_TEXT")) {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(message.body, forType: .string)
            }
        }
        if message.changeable {
            if !message.body.isEmpty {
                Button(localized("MESSAGE_ACTION_EDIT_MESSAGE")) {
                    draft = message.body
                    editing = true
                }
            }
            Button(localized("MESSAGE_ACTION_DELETE_FOR_EVERYONE"), role: .destructive) { confirmingDelete = true }
        }
    }

    private var bubble: some View {
        HStack {
            if message.outgoing { Spacer(minLength: Design.Space.xxxl) }
            VStack(alignment: .leading, spacing: Design.Space.xs) {
                if let author = message.author {
                    Text(author)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                }
                if let quote = message.quote, !message.deleted {
                    QuoteView(author: quoteAuthor(quote), text: quote.body)
                }
                ForEach(message.attachments, id: \.id) { attachment in
                    AttachmentView(attachment: attachment, model: model)
                }
                if message.deleted {
                    Text(text).italic().opacity(0.7)
                } else if !message.body.isEmpty || message.attachments.isEmpty {
                    Text(text)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
                HStack(spacing: Design.Space.xs) {
                    Text(message.status == .sending ? localized("MESSAGE_STATUS_SENDING") : time)
                        .monospacedDigit()
                    if message.edited && !message.deleted {
                        Text(localized("MESSAGE_STATUS_EDITED"))
                    }
                    if let tick {
                        Image(systemName: tick)
                    }
                }
                .font(.caption2)
                .opacity(0.7)
            }
            .foregroundStyle(message.outgoing ? Color.white : Color.primary)
            .padding(.horizontal, Design.Space.m)
            .padding(.vertical, Design.Space.s)
            .background(
                message.outgoing ? Design.ownBubble : Color(nsColor: .controlBackgroundColor),
                in: RoundedRectangle(cornerRadius: Design.Radius.card)
            )
            .overlay {
                if !message.outgoing {
                    RoundedRectangle(cornerRadius: Design.Radius.card).strokeBorder(.separator)
                }
            }
            .frame(maxWidth: 520, alignment: message.outgoing ? .trailing : .leading)
            if !message.outgoing { Spacer(minLength: Design.Space.xxxl) }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(message.outgoing ? localized("YOU") : (message.author ?? contact))
        .accessibilityValue(
            [
                (message.deleted ? nil : message.quote).map {
                    String(format: localized("QUOTED_REPLY_ACCESSIBILITY_LABEL_FORMAT"), quoteAuthor($0), $0.body)
                },
                text, time, message.edited && !message.deleted ? localized("MESSAGE_STATUS_EDITED") : nil, status,
            ]
                .compactMap { $0 }.joined(separator: ", ")
        )
    }
}

/// The quoted message inside a reply: who wrote it and the start of its text, marked by the accent rule.
struct QuoteView: View {
    let author: String
    let text: String

    var body: some View {
        VStack(alignment: .leading, spacing: Design.Space.xs / 2) {
            Text(author).font(.caption.weight(.semibold))
            Text(text.isEmpty ? localized("QUOTED_REPLY_TYPE_ATTACHMENT") : text).font(.caption).lineLimit(2)
        }
        .padding(.leading, Design.Space.s)
        .overlay(alignment: .leading) { Rectangle().fill(Design.accent).frame(width: 2) }
        .opacity(0.85)
    }
}

/// Above the composer while replying, with a way out.
struct ReplyBanner: View {
    let message: ChatMessage
    let contact: String
    let cancel: () -> Void

    var body: some View {
        HStack {
            QuoteView(author: message.outgoing ? localized("YOU") : (message.author ?? contact), text: message.body)
                .accessibilityElement(children: .combine)
                .accessibilityLabel(localized("MESSAGE_ACTION_REPLY"))
            Spacer()
            Button(action: cancel) { Image(systemName: "xmark.circle.fill") }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .keyboardShortcut(.cancelAction)
                .accessibilityLabel(localized("TXT_CANCEL_TITLE"))
        }
        .padding(.horizontal, Design.Space.m)
        .padding(.top, Design.Space.s)
    }
}

/// Where a message is written; Return sends it.
struct Composer: View {
    let send: (String) -> Void
    /// A picked file and the text to go with it.
    let attach: (URL, String) -> Void
    /// Whether text is in the composer; the core decides when to tell the chat.
    let typing: (Bool) -> Void
    @State private var text = ""
    @FocusState private var focused: Bool

    private var isEmpty: Bool { text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }

    var body: some View {
        HStack(alignment: .bottom, spacing: Design.Space.s) {
            Button(action: pickFile) {
                Image(systemName: "paperclip")
                    .font(.title3)
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .accessibilityLabel(localized("ATTACHMENT_LABEL"))
            TextField(localized("INPUT_TOOLBAR_MESSAGE_PLACEHOLDER"), text: $text, axis: .vertical)
                .textFieldStyle(.plain)
                .lineLimit(1...6)
                .focused($focused)
                .onSubmit(submit)
            Button(action: submit) {
                Image(systemName: "arrow.up.circle.fill")
                    .font(.title2)
            }
            .buttonStyle(.plain)
            .foregroundStyle(isEmpty ? Color.secondary : Design.accent)
            .disabled(isEmpty)
            .accessibilityLabel(localized("SEND_BUTTON_TITLE"))
        }
        .padding(Design.Space.m)
        .onAppear { focused = true }
        .onChange(of: text) { _ in typing(!isEmpty) }
    }

    // The open panel is the system's; the file is read and encrypted by the core.
    private func pickFile() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        attach(url, text)
        text = ""
    }

    private func submit() {
        guard !isEmpty else { return }
        send(text)
        text = ""
    }
}

/// An image shows inline once downloaded (images download as they come into view); other files get a
/// row with their name and size.
struct AttachmentView: View {
    let attachment: Attachment
    @ObservedObject var model: AppModel
    @State private var image: NSImage?

    private var isImage: Bool { attachment.contentType.hasPrefix("image/") }
    private var failed: Bool { model.failedDownloads.contains(attachment.id) }
    private var name: String { attachment.fileName ?? localized("ATTACHMENT_LABEL") }
    private var size: String { ByteCountFormatter.string(fromByteCount: Int64(attachment.size), countStyle: .file) }

    var body: some View {
        if isImage && !failed {
            Group {
                if let image {
                    Image(nsImage: image)
                        .resizable()
                        .aspectRatio(contentMode: .fit)
                        .frame(maxWidth: 320, maxHeight: 320)
                        .clipShape(RoundedRectangle(cornerRadius: Design.Radius.card - Design.Space.xs))
                        .accessibilityLabel(name)
                } else {
                    ProgressView()
                        .frame(width: 160, height: 120)
                }
            }
            .task(id: attachment.downloaded) {
                if attachment.downloaded {
                    image = model.attachmentData(attachment.id).flatMap(NSImage.init(data:))
                } else {
                    model.download(attachment.id)
                }
            }
        } else {
            HStack(spacing: Design.Space.s) {
                Image(systemName: "doc")
                    .accessibilityHidden(true)
                VStack(alignment: .leading) {
                    Text(name).lineLimit(1)
                    Text(failed ? IvyLocalizedString("CORE_DOWNLOAD_FAILED") : size)
                        .font(.caption)
                        .monospacedDigit()
                        .opacity(0.7)
                }
                Spacer(minLength: Design.Space.s)
                if attachment.downloaded {
                    Button(localized("MESSAGE_ACTION_SAVE_MEDIA"), action: save)
                } else {
                    Button(IvyLocalizedString("CORE_DOWNLOAD")) { model.download(attachment.id) }
                }
            }
            .frame(minWidth: 220)
        }
    }

    // The save panel is the system's; the core supplies the decrypted bytes.
    private func save() {
        guard let data = model.attachmentData(attachment.id) else { return }
        let panel = NSSavePanel()
        panel.nameFieldStringValue = attachment.fileName ?? "Attachment"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        try? data.write(to: url)
    }
}
