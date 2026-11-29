import SwiftUI

/// The open chat: newest message at the bottom, older ones loaded while scrolling up.
struct ChatView: View {
    @ObservedObject var model: AppModel

    /// Who VoiceOver names for incoming messages in a one-to-one chat.
    private var contact: String {
        model.conversations.first { $0.id == model.selected }?.title ?? localized("UNKNOWN_USER")
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(spacing: Design.Space.s) {
                    if model.hasOlder {
                        ProgressView()
                            .onAppear { model.loadOlder() }
                    }
                    ForEach(model.messages.reversed(), id: \.id) { message in
                        MessageBubble(message: message, contact: contact)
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

    private var text: String {
        message.body.isEmpty ? localized("ATTACHMENT_LABEL") : message.body
    }

    private var time: String {
        let date = Date(timeIntervalSince1970: TimeInterval(message.sentAtMs) / 1000)
        return Calendar.current.isDateInToday(date)
            ? date.formatted(date: .omitted, time: .shortened)
            : date.formatted(date: .abbreviated, time: .shortened)
    }

    var body: some View {
        HStack {
            if message.outgoing { Spacer(minLength: Design.Space.xxxl) }
            VStack(alignment: .leading, spacing: Design.Space.xs) {
                if let author = message.author {
                    Text(author)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                }
                Text(text)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                Text(time)
                    .font(.caption2)
                    .monospacedDigit()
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
        .accessibilityValue("\(text), \(time)")
    }
}
