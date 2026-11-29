# Ivy Core

`core/` is a Rust workspace that will own everything that is not screen or OS glue. The apps in `apps/` are UI shells over it through UniFFI bindings. The Swift code in `Signal/`, `SignalServiceKit/` and `SignalUI/` stays the reference and the shipping app until the new apps replace it.

## Layout

| Path | What |
|---|---|
| `core/ivy-core` | The core. Uses the `libsignal-protocol` and `libsignal-net` crates directly, at the tag the Podfile pins |
| `core/uniffi-bindgen` | Generates the Swift bindings |
| `apps/mac` | Native Mac app (SwiftUI). `project.yml` is an XcodeGen project; `Scripts/build-core.sh` builds the core and the bindings |
| `docs/DESIGN.md` | The design direction every screen follows |

The protos (`SignalServiceKit/Protos/Specifications`) and the reported client version (`Config/Ivy.xcconfig`) are read by `core/ivy-core/build.rs`, so they have one source.

## Rust or Swift

Rust unless Apple only offers the API to Swift: views, Keychain, app group paths, and later CallKit, notifications, extension entry points, menus. Swift holds no business logic, persistence or networking. What is Swift today:

| File | Why Swift |
|---|---|
| `Notifier.swift` | Notifications and the Dock badge are Apple APIs. What a notification says, and which messages notify, comes from the core (`ConversationsListener::message_arrived`, `Core::unread_total`) |
| `Keychain.swift` | The Keychain is an Apple API. It stores and returns bytes; the key itself is made in Rust (`new_key_spec`) |
| `AppModel.swift` | Finds the app group folder, checks whether the Swift app's database file exists, hands the core's state to SwiftUI and picks the translated text for each core error |
| `LinkView.swift`, `ConversationsView.swift`, `ChatView.swift`, `IvyApp.swift`, `Design.swift` | Views and design tokens. The QR code's modules are computed in Rust and only drawn here; the chat list shows what `Core::conversations` returns and picks the translated fallback for a chat without a name |

## Data

- The core has its own SQLCipher database, `ivy-core/core.sqlite` in the app group folder, with the same parameters as the Swift app's (48-byte raw key spec from the Keychain, 32-byte plaintext header, WAL). Its key is the Keychain item `IvyCoreKeyChainService` / `IvyCoreCipherKeySpec`.
- The Swift app's database (`grdb/signal.sqlite`) is only ever opened read-only (`db::open_legacy`). Existing data will be copied into the core database once, slice by slice; the old file is never changed, so nothing can be lost and the current app keeps working.
- Until that copy exists, the new Mac app does not link when it finds the Swift app's database at all: it shows what it found, or that it could not read it, and stops. So it cannot end up as a second device beside the data it should take over.
- A read-only connection to a database in WAL mode may create the `-shm` file next to it. It never changes the database or its `-wal` file.

### Checking a real database

Reading the Swift app's key-value store means decoding `NSKeyedArchiver` data. The tests use archives built by hand, so the reader must be confirmed against a real database before any migration relies on it:

```bash
cargo run -p ivy-core --example legacy_check -- /path/to/copy/of/signal.sqlite <key spec as 96 hex digits>
```

It prints whether an account with a valid identity key was found, the device id, and the number of chats and messages. It prints no keys. The new Mac app runs the same check on start.

## Building and testing

```bash
cd core && cargo test
```

Needs `protoc`, `cmake` and a C compiler. On Linux it also needs `libsqlcipher-dev`: Apple builds bundle SQLCipher on CommonCrypto, but elsewhere a bundled SQLCipher would need OpenSSL, whose symbols clash with libsignal's BoringSSL in one binary. Linux is for development and CI only.

`cargo test -- --ignored live` opens a provisioning socket on Signal's production server and expects a link address. It needs a network path that does not intercept TLS, because libsignal pins Signal's certificates.

Mac app, on a Mac with Xcode, XcodeGen and the Rust target `aarch64-apple-darwin`:

```bash
cd apps/mac && Scripts/build-core.sh && xcodegen generate && open IvyMac.xcodeproj
```

`build-core.sh` writes the Swift bindings into `apps/mac/Generated`, which the project lists; Xcode runs it again on every build.

## Receiving

`Core::receive` keeps an authenticated connection to Signal through libsignal-net and reconnects with backoff (1 s, doubling to 60 s). Each envelope is decrypted with the protocol stores in the core database (`store.rs`): normal and first-contact messages, sealed sender checked against Signal's trust roots (the same two as the Swift app), and sender-key group messages. A message is stored once per chat, author and timestamp, then acknowledged, so a crash before the acknowledgement means it is delivered again, never lost. Messages sent from this account's other devices arrive as sync messages and are stored as its own. When a message brings a contact's profile key, the core fetches their versioned profile and decrypts the name locally (`profile.rs`); control and direction-override characters are removed so a name can't disguise itself. A new profile key means the name is fetched again.

Updates to stored messages (`updates.rs`) name their message by author and timestamp. Delivery and read receipts count only from someone in that chat and never move back; reactions only from chat members; edits and deletes for everyone only from the message's author. A delete removes the text and the attachment rows, so the keys to the encrypted files are gone. Reads on this account's phone lower the chat's unread count.

This account's own reactions, edits and deletes for everyone go out like a message (`send::wrap`: an edit as `EditMessage` naming the original's timestamp), to the chat and as a transcript to the other devices, and are applied here once sent. Edits and deletes are allowed for own messages up to a day old.

## Sending

A text message is stored as being sent (`Core::queue_text`) so it shows at once, then sent (`Core::deliver`); a failed one is queued again by `Core::retry` and keeps its timestamp, so the recipient sees it once. When the recipient's profile key is known the message goes by sealed sender over an unauthenticated connection, with keys fetched by access key, so the server doesn't learn who wrote; otherwise it is sent identified, as in the Swift app. A transcript then goes to this account's other devices. When the server reports missing, extra or stale devices, sessions are corrected and the message is encrypted again (up to three times). A contact's changed identity key is recorded and the send fails; sending works again five seconds later, the same rule as the Swift app's.

## Attachments

A message's attachment pointers are stored with it. `Core::download` fetches the file from Signal's CDN over HTTP/2 through libsignal-net, pinned to Signal's root certificate as the Swift app pins the CDNs, up to the Swift app's default receive limit (125 MiB). The file is kept only after its HMAC and the sender's SHA-256 digest check out, and it is kept encrypted, as the Swift app keeps attachments; `Core::attachment_data` decrypts it (checking the HMAC again) when it is shown or saved. CDN keys from other people are used only when they are URL-safe. A file to send is encrypted at once with a new key, padded to the Swift app's size buckets (5% steps from 541 bytes), kept encrypted like a downloaded one, uploaded to CDN3 with tus over the same pinned connection (the CDN checks the upload against its SHA-256 digest), and sent as a pointer.

## Groups

A group message records the group's master key and the newest revision it mentions. When that is newer than the state on record, the core fetches the group from `storage.signal.org` over the pinned HTTP/2 connection, authorized with a fresh zero-knowledge presentation of the day's auth credential (fetched for a week at a time and checked against Signal's server parameters, the same ones as the Swift app's), and decrypts the title and member list with the group's secret params. Titles are cleaned like profile names. A group the server won't show (this account left) is left alone until a newer revision arrives. The group state also carries each member's profile key, encrypted; the core decrypts them, so a group message goes to every member by sealed sender, one copy each (with the group's master key and revision), and the transcript to this account's other devices names the group. The Swift app uses sender keys and group send endorsements instead, which costs the server less; to members the result is the same, and no member is sent to identified unless their profile key is missing.

## Not as strong as the Swift app yet

| Area | Swift app | Core today |
|---|---|---|
| fsync | `F_BARRIERFSYNC` through Signal's SQLCipher fork | `fullfsync` and `checkpoint_fullfsync` on stock SQLCipher |
| Routes | Direct, censorship circumvention, user proxy | Direct only |
| History on linking | Link and sync | Not offered (the QR code announces no capability) |
| Undecryptable messages | Retry receipt asks the sender to resend | Dropped and logged |
| Safety number changes | Shown in the chat; verified contacts block sending | The send fails and works again after five seconds; nothing is shown in the chat and verification doesn't exist yet |
| Notification previews | Name and content, name only, or neither | Always name and content; the choice comes with settings |
| Receipts | Delivery and read receipts and the read sync go through durable jobs that retry | Queued in the database and sent while connected, each tried once; one that fails is dropped |
| What is shown | Every message type | Text and attachments, with delivery and read ticks, reactions, edits and deletes for everyone; quotes, stickers, stories, payments and other types are not shown yet |
| Group sending | Sender keys and multi-recipient sealed sender with group send endorsements | One sealed copy per member, using members' profile keys from the group |
| Groups | Every group change applied as it arrives, avatars, descriptions, invites, admins | The current name and members, fetched when a message shows a newer revision; no avatars, changes in the chat, invites or admin actions yet |
| Names | Profiles, system contacts, nicknames, storage service | Profile names of people who wrote, fetched with the profile key their messages carry; otherwise the number from a sealed sender certificate. System contacts, nicknames and people who haven't written come with the storage service |

## Slices

1. Link as a secondary device — core done and its socket checked against Signal in CI; Mac app builds in CI but has not been run with a phone scanning the code
2. Conversation list — receiving, storing, profile names and the list are done and tested in the core; the Mac list builds in CI. Not yet run against a real account. Group names come with groups
3. Open a chat and read — pages of messages newest first, sender names in groups, marked read when opened; tested in the core, the Mac chat builds in CI. Not yet run against a real account
4. Send text — one-to-one chats: sealed sender when possible, identified otherwise, transcript to the other devices, retry with the original timestamp; tested in the core (the recipient decrypts both kinds), the Mac composer builds in CI. Not yet run against a real account. Groups come with groups
5. Attachments — receiving (pinned download, MAC and digest checked, kept encrypted; images inline, files saved through the save panel) and sending (padded like the Swift app, uploaded to CDN3, sent as a pointer) in one-to-one chats. Tested in the core; the Mac views build in CI. Not yet run against a real account
6. Groups — names, members and their profile keys fetched and decrypted; sending to groups one sealed copy per member. Tested in the core with credentials issued by a test server. Not yet run against a real account
7. Calls
8. Settings
9. Backups — on a linked Mac this is the phone's message history at linking (`history.rs`): text messages, quotes, reactions, contacts and groups import; tested in the core with an archive built like the phone's. Not yet run with a phone. Attachments and other item types are not imported yet
10. The rest of `docs/PARITY.md`
11. iOS: iPhone, iPad, notification extension, share extension, widgets
