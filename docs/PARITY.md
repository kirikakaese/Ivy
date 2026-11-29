# Feature Parity Matrix

Every feature must work on iOS (iPhone and iPad) and macOS before it counts as done. Every pull request that touches a feature updates this table.

Status values: `planned`, `in progress`, `done`, `removed`, `disabled` (temporarily off on both platforms, with a reason).

## Foundation and upstream

| Feature | Phase | iPhone | iPad | macOS | Notes |
|---|---|---|---|---|---|
| Builds and launches | 1 | done | done | done | macOS via Mac Catalyst, iPad interface; Apple Silicon only |
| Ivy branding (name, icon, bundle IDs) | 1 | done | done | done | Placeholder icon and green palette |
| "Ivy" in upstream strings that name the app | 1 | done | done | done | Reviewed rule list, applied at build time |
| Alternate app icons | 1 | disabled | disabled | disabled | Hidden until Ivy has its own variants |
| All upstream locales (47) | 1 | done | done | done | |
| Custom string table with English fallback | 2 | done | done | done | English and German |
| RTL layouts | 1 | done | done | done | As upstream |
| Per-app language setting | 1 | done | done | done | System setting |
| Registration (primary) | 2 | done | – | – | Primary is the iPhone; without push, Signal asks for a captcha |
| Linking (secondary) | 2 | – | done | done | The Mac always links, like the iPad |
| Send and receive messages | 2 | done | done | done | |
| Upstream messaging, media, calls, groups | 2 | done | done | done | As upstream |
| Notifications | 2 | done | done | done | No Apple push: macOS keeps a live connection; iOS in the foreground and through Background App Refresh |
| Launch at login | 2 | – | – | done | Settings > Notifications > Open at Login |
| App icon / Dock unread badge | 2 | done | done | done | As upstream |
| Client identity | 2 | done | done | done | Reports the upstream release, set in `Config/Ivy.xcconfig` |
| Stories | 2 | removed | removed | removed | Hidden; the synced account setting is left unchanged |
| Payments | 2 | removed | removed | removed | Hidden; the profile keeps its payment address |
| Donation prompts | 2 | removed | removed | removed | Settings rows, badge sheet button and donation megaphones |
| Local-only diagnostics | 2 | done | done | done | Debug logs are exported, never uploaded. They note slow work ("Slow: … took N ms"): start, switching sections, the chat list, opening a chat, frames dropped while a chat or the chat list scrolls, and how long loading a chat's messages takes |
| About, license, privacy statement | 2 | done | done | done | Settings > Help > About Ivy; Help points to Ivy's issue tracker |

## Platform differences

Upstream features that exist on the Mac in a reduced form, because the underlying Apple API does not exist there. Code paths are marked with `// Ivy:` comments.

| Feature | macOS behavior |
|---|---|
| Device transfer and quick restore | Uses MultipeerConnectivity only; Wi-Fi Aware is iPhone and iPad only |
| Multitasking camera access | Not needed; the Mac camera works while other windows are in front |
| Limited contact access picker | Not shown; contact access is all or nothing |
| Quick Look support check | Skipped; Quick Look shows a generic view for files it cannot render |
| File protection classes | The strictest iOS classes are not available; FileVault encrypts the files instead |
| Mute until a chosen time | The time is a compact field instead of wheels, which the Mac does not have |
| Voice message, video and photo editor sliders | Use the iPad's slider, so they keep their own thumb and colours; the Mac's slider does not take them |

## Organization

| Feature | Phase | iPhone | iPad | macOS | Notes |
|---|---|---|---|---|---|
| Chat folders (official format) | 3a | done | done | done | Synced as storage service `ChatFolderRecord`; chips above the chats on iPhone and a narrow iPad, in the sidebar on the Mac and a wide iPad |
| Folder unread badge | 3a | done | done | done | Number of chats with unread messages |
| Folder emoji and color | 3b | done | done | done | Stored in the Ivy data store |
| Folder reordering and bulk actions | 3a | done | done | done | Mark all as read, mute, unmute |
| Suggested folders | 3a | done | done | done | Unread, 1:1 chats, groups |
| Per-folder pins | 3b | done | done | done | Up to 4 per folder, above the other pinned chats |
| Pinned chat reordering | 3a | done | done | done | Drag and drop, plus Move Up and Move Down |
| Dropping files into a chat | 3a | – | – | done | Files, pictures and videos dragged from the Finder or another app onto a chat's messages open the same preview as pasted ones. iPhone and iPad use the attachment button and paste |
| Ivy data store and device sync | 3b | done | done | done | Own SQLCipher database; end-to-end encrypted sync messages to the user's own devices, per-field last edit wins |
| Ivy data export and import | 3b | done | done | done | Passphrase-encrypted file (PBKDF2, AES-GCM) |
| Remind me in… (messages and chats) | 3b | done | done | done | Presets, custom date with repeat, notification actions, list, markers; shown in the calendar |

## Productivity

| Feature | Phase | iPhone | iPad | macOS | Notes |
|---|---|---|---|---|---|
| Tasks | 4a | done | done | done | From a message or from scratch; notes, due date with reminder, lists, priority, subtasks; the link and quote go when the message is deleted or disappears |
| Calendar views | 4b | done | done | done | Agenda (90 days, overdue tasks first), day, week and month; events, tasks with a due date and open reminders together. The compact "today" overview is the Today section on Home |
| Events from messages and date detection | 4b | done | done | done | "Add to Calendar" in the message menu, prefilled with the first date found on the device (`NSDataDetector`); repeat and alert |
| ICS export, import and sending | 4b | done | done | done | Export one or all events, import with update by UID, send an event to a chat as an `.ics` file |
| Home tab | 4c | done | done | done | Quick actions (message, task, event, reminder), today's agenda, open tasks with check-off, important unread messages (mentions, replies, pinned and chosen chats, due reminders), unread chats by folder |
| Navigation and start tab setting | 4c | done | done | done | Home · Chats · Calendar · Calls. iPhone and a narrow iPad: tab bar, folders as chips above the chats. Mac and a wide iPad: the system sidebar with the sections and the folders (with unread counts and right-click menus), next to the list and the chat; View > Hide Sidebar (⌃⌘S). Opens with Chats unless set in Settings > Home and Navigation |

## Integrations

| Feature | Phase | iPhone | iPad | macOS | Notes |
|---|---|---|---|---|---|
| Apple Calendar and Reminders (one-way) | 5a | done | done | done | Events in a calendar named Ivy, tasks in a list named Ivy; set per device; changes made in Apple are replaced |
| Apple Calendar and Reminders (two-way) | 5a | done | done | done | Changes, new and deleted items in Ivy's calendar and list come back to Ivy; Ivy wins when both sides changed. Alerts, subtasks, lists and linked messages stay in Ivy |
| Widgets | 5b | done | done | in progress | Today, Tasks and Unread on the Home Screen, Lock Screen and Mac desktop. The Mac needs the signed app (Phase 7): the ad hoc beta has no app group |
| Menu bar extra / Control Center control | 5b | done | done | done | Agreed equivalents. iPhone and iPad (iOS 18): a New Task control. Mac: unread count, today's agenda, open tasks, new task or event |
| Shortcuts and Siri | 5c | done | done | done | Add Task (with due date and reminder), What's on Today, Open in Ivy (Home, Chats, Calendar, Calls, Tasks); Siri phrases in English and German; iOS 17 and later |
| Keyboard shortcuts | 5c | – | done | done | iPhone has no hardware keyboard support. ⌘1–⌘4 for Home, Chats, Calendar and Calls, ⌥⌘T new task, ⌥⌘E new event; on the Mac in the View and File menus. Also on the Mac: ⌘N, ⌘F and ⌘, from every section, ⌃⌘U marks the open chat as unread, Escape closes a sheet, and a chat's own window has the chat's shortcuts. The Chat menu lists the open chat's commands, Settings is in the app menu, New Message and New Group lead the File menu, and a double click on a chat opens it in its own window. A click on a notification brings the chat's window forward, and the main window comes back with the chat that was open, unless it has unread messages |
| Text size | 5c | – | done | done | View > Make Text Bigger (⌘+), Make Text Smaller (⌘−), Actual Size (⌘0), kept per device; iPhone uses the system text size |
| Share extension | 5b | done | done | in progress | Upstream's share extension. The Mac needs the signed app (Phase 7) |

## Extras

| Feature | Phase | iPhone | iPad | macOS | Notes |
|---|---|---|---|---|---|
| Scheduled messages | 6a | done | done | done | Hold or right-click the send button: Send Later with the reminder presets or a chosen time. On the Mac, holding opens a sheet that stays open after the click; a right-click opens the menu. Synced; the writing device sends, another device takes over after 10 minutes. Text only. Listed on Home and in chat settings. In the chat, scheduled messages show above the message field as dashed bubbles with their time; clicking one offers Send Now, Change Time and Delete |
| Starred messages | 6a | done | done | done | Star or Remove Star in a message's menu; a star next to the time; list on Home; synced; removed when the message is deleted |
| Chat notes | 6a | done | done | done | Chat settings > Note; synced, only on the user's devices |
| Voice note speed and transcription | 6a | done | done | done | Speed is remembered per chat (as upstream); Transcribe in the message menu, on the device only |
| Hidden chats | 6a | done | done | done | Hide Chat in a chat's menu; hidden chats leave the chat list and search until shown with Face ID, Touch ID or the device passcode (profile menu > Show Hidden Chats), and hide again when Ivy leaves the screen. Their notifications show neither name nor content. Synced |
| Ivy passcode and app lock | 6a | done | done | done | Settings > Privacy > Ivy Passcode (with Screen Lock on): unlocking asks for the Ivy passcode instead of the device's; Face ID or Touch ID can stay as a shortcut. Wrong attempts make the next try wait, from 30 seconds up to an hour. Stored as a salted hash on the device only, never synced. The Mac locks Ivy when the screen locks or the Mac sleeps |
| Instant lock | 6a | done | done | done | Lock Ivy in the profile menu, File menu and ⌃⌘L; needs Screen Lock |
| Duress passcode and decoy mode | 6a | done | done | done | Settings > Privacy > Ivy Passcode > Duress Passcode. Entering it opens a decoy chat list with made-up chats that live only in memory and never send anything; the Notes chat has a button that deletes all Ivy data on the device. Leaving the app returns to the passcode screen |
| Metadata trimming | 6a | done | done | done | As upstream: Signal removes image metadata before sending; link previews can be turned off in Settings > Chats |
| Search with filters | 6b | done | done | done | Profile menu > Search Everything (⇧⌘F): messages, tasks, events and chat notes. A filter button next to the search field opens one menu with Chat, From, Date and Type; the button fills in while a filter is on, and each active filter shows as a chip below it that removes it with a tap, next to Clear. Before typing, shortcuts list Links, Photos, Files, a chat or a person. Uses the device's message index |
| Library of links, files and photos | 6b | done | done | done | Profile menu > Library (⇧⌘L): links, photos and files from all chats, newest first, with the same filter button for chat, person and date. Shown as a list; tapping opens the link or the message |
| Waiting on you | 6b | done | done | done | Home > Waiting on You: the last message of recent chats when it asks the user something and the user hasn't replied, from the last 7 days. In groups only questions that mention or reply to the user. Detection runs on the device; Done puts a question aside on this device |
| Focus per folder | 6b | done | done | done | Folder > Notifications: only at certain days and hours, synced. An Apple Focus can have an Ivy filter that names folders; while it is on, only chats in those folders notify. Applies to message notifications |
| Quiet summary | 6b | done | done | done | Settings > Notifications > Muted Chats Summary: one notification a day at a chosen time with the unread messages in muted chats |
| Snooze a chat | 6b | done | done | done | Snooze in a chat's menu: later today, tonight, tomorrow, next week or a chosen time. The chat leaves the chat list and comes back marked unread. Profile menu > Snoozed Chats lists them. Synced |
| Drafts | 6c | done | done | done | Home > Drafts: unsent messages across chats, newest first. Tap to continue, swipe to discard |
| Snippets | 6c | done | done | done | Settings > Ivy Data > Snippets. Typing ;trigger and a space in any message inserts the text. Synced |
| Plan from the calendar | 6c | done | done | done | Calendar > + > Plan Message, and Plan Message on a draft on Home: choose a chat, a text and a time; Ivy sends it then as a scheduled message. The calendar is a list, so planning uses this action instead of dragging |
| Shared plans | 6c | done | done | done | Chat settings or Calendar > + > Propose a Plan: a title, a place, a length and up to 6 times. Sent as a normal message with the times as text and an `.ics` file. Ivy users pick a time with Answer Plan (a short reply with its number); anyone can reply with the number. Plan Answers counts them; the organizer agrees on a time, Ivy announces it with a calendar file and adds it to every Ivy user's calendar in the chat. Other Signal apps see the text and the files |
| Task from a voice note | 6c | done | done | done | Make Task on a voice note in Note to Self, and on any transcript. Transcribed on the device; the first sentence becomes the title |
| Weekly review | 6c | done | done | done | Home > Weekly Review, and a weekly notification at a chosen day and time (Settings > Ivy Data > Weekly Review): overdue and due tasks, the next 7 days, chats waiting for an answer |
| Dates and tasks in messages | 6c | done | done | done | Dates, times and requests like “Can you…” or „Kannst du…“ (English and German) get a dotted underline. Tapping one offers Add to Calendar, Add Task and Copy, prefilled with that time and linked to the message. Settings > Chats > Detect Dates / Detect Tasks. Read only on the device |
| Multiple windows | 6d | – | done | done | Open in New Window in a chat's menu. Each window shows one chat and comes back with it after relaunch; the main window stays the only one with the chat list. Chat windows cover themselves while Ivy is locked |
| Quick reply from the menu bar | 6d | – | – | done | The menu bar extra lists the 5 latest chats (not hidden, locked or snoozed ones); choosing one opens a small reply window. Nothing is shown while Ivy is locked, and the chats are never written to disk |
| Global hotkey | 6d | – | – | done | Settings > Ivy Data > Global Shortcut: ⌥⌘I, ⌃⌥Space or ⌃⌘I, to bring Ivy to the front or open a new message. Kept on this Mac |
| Lock a chat | 6d | done | done | done | Lock Chat in a chat's menu. Opening it asks for the Ivy passcode, or Face ID, Touch ID or the device passcode; it stays open until Ivy leaves the screen or locks. Notifications show the name only. Synced |
| Disappearing messages per folder | 6d | done | done | done | Folder > Disappearing Messages: sets the timer on every chat in the folder and on chats added later; the change shows in each chat as usual. Groups need permission to change the timer. Synced |
| Link previews per chat | 6d | done | done | done | Chat settings > Link Previews. Synced |
| Report a problem | 6e | done | done | done | Shake the device or Settings > Help > Report a Problem; on the Mac Help > Report a Problem…. A screenshot of the screen, a text and the debug log; opens a prefilled GitHub issue (screenshot copied, log saved first) |
| Accept or decline dates | 6e | done | done | done | Incoming messages from the last two days that name an upcoming date get Accept, Decline and Calendar in the bubble; accepting adds the event and sends a short quoted reply. Settings > Chats > Reply Buttons for Dates |
| Home overview | 6e | done | done | done | State of Ivy's services under the greeting, the rest of today, open tasks, important unread messages |
| My Day widget | 6e | done | done | in progress | Lock Screen (what's next, tasks due, unread) and Home Screen (3 days or the week). The Mac needs the signed app |
| Notification actions | 6e | done | done | done | React with ❤️, remind in an hour; Accept and Decline on messages with an upcoming date |
| Smart folders | 6e | done | done | done | Folder > Fill Automatically: chats that mention the user, have open tasks or a due reminder, are groups or have a word in their name; live preview. Ivy only, synced between Ivy devices |
| One-handed controls | 6e | done | done | – | Hand setting, reaction bar beside the menu, swipe left, menu flipped low on the screen, search and folders at the bottom. For touch screens; the Mac keeps Signal's layout and hides these settings |
| Mac window layout | 6e | – | done | – | Sidebar as its own panel with even gaps, profile and Settings at its bottom, title on the left of the list, no camera button, 40 pt avatars, small gray section labels, hint in the empty conversation area; lock screen with the app icon and a Touch ID button; window buttons inside the sidebar panel; Start, Anrufe and pinned messages tidied; Settings > Updates with what changed and download progress; Start with its quick actions in two rows with whole labels, the next-up card in the accent, and the reason for an important message as an icon beside its time; an open chat has a solid top bar with the name and picture in it and the pinned message docked below, day labels that stay between the messages, reactions under the bubble's near edge and message actions as plain text, and the chat list's highlight, pictures and labels share the sidebar's edges, and Anrufe uses the same rows as Chats; switches instead of checkboxes in settings and a chat's info, whose three buttons are alike and whose media show; Settings in two panes, the list of pages with its search on the left and the chosen page with Done on the right, its row highlighted in the list. Only the Mac; iPhone and iPad keep their layout |
| App icon picker | 6e | done | done | – | Settings › Darstellung › App-Symbol: Ivy i in five colours, seven pride flags, four classic designs; optional pride icon in June. iPhone uses alternate icons; the Mac sets the Dock icon while Ivy runs |
| Appearance options | 6e | done | done | – | Settings › Darstellung: accent colour (nine colours or following the app icon) with a preview, own messages in the accent, accent from the open chat folder, dark mode Dunkel/Schwarz/Gedimmt, chat list density, bubble shape and corner |

## Release

| Feature | Phase | iPhone | iPad | macOS | Notes |
|---|---|---|---|---|---|
| Accessibility review | 7 | planned | planned | planned | |
| TestFlight builds | 7 | done | done | – | Actions > TestFlight; setup in `docs/TESTFLIGHT.md` |
| Signed and notarized builds | 7 | planned | planned | planned | |
| Sparkle updates | 7 | – | – | planned | Platform-only distribution mechanism |

## Rust core and native apps

The rewrite described in [CORE.md](CORE.md). A row is `done` only when it was exercised in the running app; until then the Swift app above is what ships. Status here is for the new apps only.

| Feature | Core (Rust) | macOS (native) | iPhone | iPad | Notes |
|---|---|---|---|---|---|
| Reads the Swift app's database | in progress | in progress | planned | planned | Read-only: account, identity key, chat and message counts. Tested with hand-built data, not yet with a real database |
| Linking (secondary) | in progress | in progress | – | planned | Core: QR link, provisioning message, link request, account and prekeys stored; unit-tested, and CI gets a link address from Signal's provisioning socket. Mac app builds in CI. Not yet run with a phone scanning the code |
| Receive messages | in progress | in progress | – | planned | Core: authenticated connection, decryption (including sealed sender and group sender keys), stored once and then acknowledged; tested with messages encrypted by libsignal. Not yet run against a real account |
| Conversation list | in progress | in progress | – | planned | Chats ordered by the newest message with its text and unread count. Mac list builds in CI. Contact names come from profiles of people who wrote, group names from the group server; system contacts and nicknames are not shown yet |
| Open a chat and read | in progress | in progress | – | planned | Newest at the bottom, older pages while scrolling up, sender names in groups, marked read when opened, with read receipts (if turned on at linking) and the read synced to the phone; delivery receipts for every arrival. Mac chat builds in CI. No quotes yet |
| Send text | in progress | in progress | – | planned | One-to-one: sealed sender when the profile key is known, transcript to the other devices, "Sending…", "Failed" and "Send Again". Groups: one sealed copy per member. Mac composer builds in CI |
| Receive attachments | in progress | in progress | – | planned | Downloaded from the CDN pinned to Signal's root, MAC and digest checked, kept encrypted; images inline, files saved anywhere. No video or voice playback, previews or thumbnails yet |
| Send attachments | in progress | in progress | – | planned | Any file from the open panel with an optional caption, padded like the Swift app, uploaded to CDN3. No camera, photo picker, compression, previews or drag and drop yet |
| Receipts, reactions, edits, deletes (received) | in progress | in progress | – | planned | Delivery and read ticks from people in the chat, reads on the phone clear unread, reaction chips (VoiceOver reads them), "Edited", deleted messages lose text and attachment keys. Edits and deletes count only from the author. Tested in core; Mac builds in CI. Sending reactions, edits and deletes is not done yet |
| Reactions, edits, deletes (sent) | in progress | in progress | – | planned | Context menu on a message: six reactions (choose again to take back), Copy, Edit Message and Delete for Everyone for own messages up to a day old, with confirmation. Sent to the chat and synced to the other devices, then shown here. Tested in core; Mac builds in CI. No emoji picker or edit history; no 10-edit limit |
| Replies (quotes) | in progress | in progress | – | planned | Quotes in received replies (author and text, accent rule, read by VoiceOver); Reply to This Message in the context menu with a banner over the composer, Escape cancels. Text replies only; no jumping to the quoted message, no quoted thumbnails. Tested in core; Mac builds in CI |
| Typing indicators | in progress | in progress | – | planned | Shown under the messages ("Typing…", or who in a group) for people in the chat, gone when they stop, send a message or 15 seconds pass; sent while text is in the composer (at most every 10 seconds, online only, not urgent). Follow the phone's setting, shown in Settings. No "stopped" after a pause yet. Tested in core; Mac builds in CI |
| Message history from the phone (link and sync) | in progress | in progress | – | planned | Offered at linking (`backup5`); the core waits for the phone's upload, downloads it from the transit CDN, checks its MAC with libsignal's reader and imports contacts (names, profile keys), groups (name, members) and messages with quotes, reactions, receipts, edited and deleted marks; banner in the sidebar meanwhile. Tested in core with an archive built like the phone's. Not imported yet: attachments (shown as "Attachment"), stickers, calls, group updates and other item types; contacts known only by phone number |
| Notifications (new app) | in progress | in progress | – | planned | A notification for each message from someone else unless that chat is open in front, grouped by chat; clicking opens it. Dock badge with the unread total. Preview choice (name and content, name only, nothing) in Settings. No quick reply yet |
| Settings (new app) | in progress | in progress | – | planned | Settings window (⌘,): notification content, and read receipts as the phone sets them (it owns that setting and syncs changes). Builds in CI. Nothing else yet: no linked-device name, typing indicators, link previews, appearance or chat settings |
