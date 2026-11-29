import SwiftUI

/// The Settings window (⌘,). Values are stored by the core.
struct SettingsView: View {
    @ObservedObject var model: AppModel

    var body: some View {
        Form {
            Section(localized("SETTINGS_NOTIFICATIONS")) {
                Picker(localized("SETTINGS_NOTIFICATION_CONTENT_TITLE"), selection: Binding(
                    get: { model.settings?.notificationPreview ?? .nameAndMessage },
                    set: { model.setNotificationPreview($0) }
                )) {
                    Text(localized("NOTIFICATIONS_SENDER_AND_MESSAGE")).tag(NotificationPreview.nameAndMessage)
                    Text(localized("NOTIFICATIONS_SENDER_ONLY")).tag(NotificationPreview.nameOnly)
                    Text(localized("NOTIFICATIONS_NONE")).tag(NotificationPreview.nothing)
                }
            }
            Section {
                Toggle(localized("SETTINGS_READ_RECEIPT"), isOn: .constant(model.settings?.readReceipts ?? false))
                    .disabled(true)
                Toggle(localized("SETTINGS_TYPING_INDICATORS"), isOn: .constant(model.settings?.typingIndicators ?? true))
                    .disabled(true)
            } header: {
                Text(localized("SETTINGS_PRIVACY_TITLE"))
            } footer: {
                Text(IvyLocalizedString("CORE_READ_RECEIPTS_FROM_PHONE"))
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(width: Design.textColumn)
        .disabled(model.settings == nil)
        .onAppear { model.loadSettings() }
    }
}
