//! Ivy's core: everything that is not screen or OS glue. See docs/CORE.md.

mod account;
mod attachment;
mod db;
mod groups;
mod history;
mod legacy;
mod link;
mod net;
mod profile;
mod provisioning;
mod receive;
mod send;
mod store;
mod updates;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account::Account;

pub use account::NotificationPreview;
pub use attachment::Attachment;
pub use legacy::LegacySummary;
pub use receive::{Arrival, ChatMessage, Conversation, MessageStatus, Receipt};
pub use updates::ReactionCount;

#[allow(clippy::all, dead_code)]
mod proto {
    include!(concat!(env!("OUT_DIR"), "/provisioning_protos.rs"));
    include!(concat!(env!("OUT_DIR"), "/ios_protos.rs"));
    pub mod service {
        include!(concat!(env!("OUT_DIR"), "/signal_service_protos.rs"));
    }
    pub mod groups {
        include!(concat!(env!("OUT_DIR"), "/groups_protos.rs"));
    }
    pub mod backup {
        include!(concat!(env!("OUT_DIR"), "/signal.backup.rs"));
    }
}

uniffi::setup_scaffolding!();

/// Errors the apps show. The message is for logs; the UI picks its own localized text per case.
#[derive(Debug, thiserror::Error, uniffi::Error)]
#[uniffi(flat_error)]
pub enum CoreError {
    #[error("database: {0}")]
    Database(String),
    #[error("network: {0}")]
    Network(String),
    #[error("the primary device sent an invalid link message")]
    InvalidProvisioning,
    #[error("the account has too many linked devices")]
    DeviceLimit,
    #[error("this version is too old to link")]
    Obsolete,
    #[error("the server refused the link: {0}")]
    LinkRefused(u16),
    #[error("this device is no longer linked")]
    Unlinked,
    #[error("the contact's safety number changed; sending again works in a moment")]
    IdentityChanged,
    #[error("not possible yet in this version")]
    Unsupported,
}

impl From<rusqlite::Error> for CoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Database(e.to_string())
    }
}

/// A QR code as dark/light modules, row by row, without the quiet zone.
#[derive(uniffi::Record)]
pub struct QrCode {
    pub size: u32,
    pub modules: Vec<bool>,
}

fn qr_code(text: &str) -> QrCode {
    let code = qrcode::QrCode::new(text).expect("a link URL fits a QR code");
    QrCode {
        size: code.width() as u32,
        modules: code.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect(),
    }
}

/// What the link screen shows while `Core::link` runs.
#[derive(uniffi::Enum)]
pub enum LinkState {
    /// Scan this with the primary device.
    ShowCode { code: QrCode },
    /// The primary device answered; registering with the server.
    Registering,
}

#[uniffi::export(with_foreign)]
pub trait LinkListener: Send + Sync {
    fn link_state(&self, state: LinkState);
}

/// The linked account, as screens show it.
#[derive(uniffi::Record)]
pub struct AccountSummary {
    pub phone_number: Option<String>,
    pub device_id: u32,
}

impl From<&account::Account> for AccountSummary {
    fn from(a: &account::Account) -> Self {
        Self {
            phone_number: a.number.clone(),
            device_id: a.device_id,
        }
    }
}

#[uniffi::export(with_foreign)]
pub trait ConversationsListener: Send + Sync {
    /// Something in the conversation list changed; read it again with `Core::conversations`.
    fn conversations_changed(&self);
    /// A message from someone else arrived, for a notification.
    fn message_arrived(&self, arrival: Arrival);
}

#[derive(uniffi::Object)]
pub struct Core {
    db: Mutex<rusqlite::Connection>,
    /// Downloaded attachments, encrypted, next to the database.
    files: std::path::PathBuf,
    net: net::Net,
    /// The authenticated connection while `receive` holds one; sends go through it.
    chat: Mutex<Option<Arc<libsignal_net::chat::ChatConnection>>>,
    /// An unauthenticated connection for sealed sender, opened on the first sealed send.
    unauth: tokio::sync::Mutex<Option<Arc<libsignal_net::chat::ChatConnection>>>,
    /// Wakes `receive` to send queued receipts.
    receipts: tokio::sync::Notify,
    /// When "typing" was last sent to each chat.
    typing_sent: Mutex<std::collections::HashMap<i64, u64>>,
}

#[derive(uniffi::Record, Debug, PartialEq)]
pub struct Settings {
    pub read_receipts: bool,
    pub typing_indicators: bool,
    pub notification_preview: NotificationPreview,
}

/// What is being sent, for the server: whether to wake the recipient's phone (urgent) and whether to
/// drop it for devices that aren't connected (online only), as in the Swift app.
#[derive(Clone, Copy)]
enum How {
    Message,
    Receipt,
    Typing,
}

impl How {
    fn urgent(self) -> bool {
        matches!(self, How::Message)
    }

    fn online_only(self) -> bool {
        matches!(self, How::Typing)
    }
}

/// Why a sealed send didn't go out.
enum SealedError {
    /// The access key was refused (an old profile key): send identified instead.
    Unauthorized,
    Core(CoreError),
}

impl From<CoreError> for SealedError {
    fn from(e: CoreError) -> Self {
        Self::Core(e)
    }
}

fn protocol_error(e: libsignal_protocol::SignalProtocolError) -> CoreError {
    match e {
        libsignal_protocol::SignalProtocolError::UntrustedIdentity(_) => CoreError::IdentityChanged,
        e => CoreError::Network(format!("encrypt: {e}")),
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl Core {
    /// Opens (or creates) the core database. `key_spec` comes from the Keychain; see `new_key_spec`.
    #[uniffi::constructor]
    pub fn new(database_path: String, key_spec: Vec<u8>, os_version: String) -> Result<Arc<Self>, CoreError> {
        let db = db::open_core(Path::new(&database_path), &key_spec)?;
        // A send that was under way when the app ended didn't finish; it can be sent again.
        db.execute("UPDATE message SET status = 2 WHERE status = 1", [])?;
        let files = Path::new(&database_path).with_file_name("attachments");
        Ok(Arc::new(Self {
            db: Mutex::new(db),
            files,
            net: net::Net::new(&os_version),
            chat: Mutex::new(None),
            unauth: tokio::sync::Mutex::new(None),
            receipts: tokio::sync::Notify::new(),
            typing_sent: Mutex::default(),
        }))
    }

    pub fn account(&self) -> Result<Option<AccountSummary>, CoreError> {
        Ok(account::load(&self.db.lock().expect("not poisoned"))?
            .as_ref()
            .map(Into::into))
    }

    /// Links this installation as a secondary device. Returns once the account is stored.
    /// shortcut: cannot be cancelled (UniFFI's Swift bindings don't support it); add when a screen needs Cancel.
    pub async fn link(
        &self,
        device_name: String,
        listener: Arc<dyn LinkListener>,
    ) -> Result<AccountSummary, CoreError> {
        let linked = link::link(
            &self.net,
            &device_name,
            &|url| listener.link_state(LinkState::ShowCode { code: qr_code(&url) }),
            &|| listener.link_state(LinkState::Registering),
        )
        .await?;
        let mut db = self.db.lock().expect("not poisoned");
        account::save(&mut db, &linked.account, &linked.aci_keys, linked.pni_keys.as_ref())?;
        Ok((&linked.account).into())
    }

    /// A page of a chat's messages, newest first; pass the oldest shown message's id for the page before it.
    pub fn messages(&self, conversation: i64, before: Option<i64>, limit: u32) -> Result<Vec<ChatMessage>, CoreError> {
        Ok(receive::messages(
            &self.db.lock().expect("not poisoned"),
            conversation,
            before,
            limit,
        )?)
    }

    /// Marks a chat read when it is shown. True when its unread count changed.
    pub fn mark_read(&self, conversation: i64) -> Result<bool, CoreError> {
        let changed = receive::mark_read(&self.db.lock().expect("not poisoned"), conversation)?;
        if changed {
            self.receipts.notify_one();
        }
        Ok(changed)
    }

    /// Reacts to a message with an emoji, or takes this account's reaction back with `None`.
    pub async fn react(&self, message: i64, emoji: Option<String>) -> Result<(), CoreError> {
        self.update_message(
            message,
            |account, original| {
                let (emoji, remove) = match &emoji {
                    Some(emoji) => (emoji.clone(), false),
                    // Signal names the emoji being taken back.
                    None => (original.my_reaction.clone().ok_or(CoreError::Unsupported)?, true),
                };
                let author = if original.author.is_empty() {
                    &account.aci
                } else {
                    &original.author
                };
                let reaction = proto::service::data_message::Reaction {
                    emoji: Some(emoji),
                    remove: Some(remove),
                    target_author_aci: Some(author.clone()),
                    timestamp: Some(original.sent_at),
                    ..Default::default()
                };
                Ok((
                    proto::service::DataMessage {
                        reaction: Some(reaction),
                        ..Default::default()
                    },
                    None,
                ))
            },
            |db, account, _, sent| match &sent.reaction {
                Some(reaction) => updates::reaction(db, "", &account.aci, reaction),
                None => Ok(false),
            },
        )
        .await
    }

    /// Changes the text of an own message, for everyone, within a day of sending it.
    pub async fn edit(&self, message: i64, text: String) -> Result<(), CoreError> {
        let text = text.trim().to_owned();
        self.update_message(
            message,
            |_, original| {
                if text.is_empty() || !original.changeable() {
                    return Err(CoreError::Unsupported);
                }
                let new = proto::service::DataMessage {
                    body: Some(text),
                    ..Default::default()
                };
                Ok((new, Some(original.sent_at)))
            },
            |db, _, original, sent| updates::edit(db, "", original.sent_at, sent),
        )
        .await
    }

    /// Deletes an own message for everyone, within a day of sending it.
    pub async fn delete_for_everyone(&self, message: i64) -> Result<(), CoreError> {
        self.update_message(
            message,
            |_, original| {
                if !original.changeable() {
                    return Err(CoreError::Unsupported);
                }
                let delete = proto::service::data_message::Delete {
                    target_sent_timestamp: Some(original.sent_at),
                };
                Ok((
                    proto::service::DataMessage {
                        delete: Some(delete),
                        ..Default::default()
                    },
                    None,
                ))
            },
            |db, _, original, _| updates::delete(db, "", original.sent_at),
        )
        .await
    }

    /// Who is typing in a chat: their names, empty when unknown. Each shows for at most
    /// `TYPING_SHOWN_MS` after they last said so; ask again then.
    pub fn typing(&self, conversation: i64) -> Result<Vec<String>, CoreError> {
        Ok(updates::typists(&self.db.lock().expect("not poisoned"), conversation)?)
    }

    /// Tells the chat whether this account is writing: "started" at most every 10 seconds while text is
    /// in the composer, "stopped" once when it is emptied or sent. Nothing when typing indicators are off.
    // shortcut: no "stopped" after a pause in typing; recipients stop showing it after 15 seconds anyway.
    pub async fn composing(&self, conversation: i64, typing: bool) -> Result<(), CoreError> {
        let now = store::now_ms();
        {
            let mut sent = self.typing_sent.lock().expect("not poisoned");
            let last = sent.get(&conversation).copied();
            if typing && last.is_some_and(|last| now.saturating_sub(last) < 10_000) || !typing && last.is_none() {
                return Ok(());
            }
            if typing {
                sent.insert(conversation, now);
            } else {
                sent.remove(&conversation);
            }
        }
        let (account, target) = {
            let db = self.db.lock().expect("not poisoned");
            if !account::typing_indicators(&db)? {
                return Ok(());
            }
            let account = account::load(&db)?.ok_or(CoreError::Unlinked)?;
            let target = send::target(&db, conversation, &account.aci)?.ok_or(CoreError::Unsupported)?;
            (account, target)
        };
        let chat = self
            .chat
            .lock()
            .expect("not poisoned")
            .clone()
            .ok_or_else(|| CoreError::Network("not connected".into()))?;
        let message = send::typing_contents(&target, typing, now);
        let recipients = match &target {
            send::Target::Contact(name) => std::slice::from_ref(name),
            send::Target::Group { members, .. } => members.as_slice(),
        };
        for name in recipients {
            if let Err(e) = self.send_to(&chat, &account, name, &message, now, How::Typing).await {
                log::warn!("typing not sent: {e}");
            }
        }
        Ok(())
    }

    /// Whether the phone's message history is still to be imported.
    pub fn history_pending(&self) -> Result<bool, CoreError> {
        Ok(account::load(&self.db.lock().expect("not poisoned"))?.is_some_and(|a| a.ephemeral_backup_key.is_some()))
    }

    /// Imports the phone's message history once after linking, when the phone offered it: waits on the
    /// open connection until the phone has uploaded it (this can take minutes), downloads it and stores
    /// its chats. True when history was imported; false when there was none to import.
    pub async fn sync_history(&self) -> Result<bool, CoreError> {
        let account = account::load(&self.db.lock().expect("not poisoned"))?.ok_or(CoreError::Unlinked)?;
        let Some(ephemeral) = account.ephemeral_backup_key.clone() else {
            return Ok(false);
        };
        let key = history::key(&ephemeral, &account.aci).ok_or(CoreError::InvalidProvisioning)?;
        let upload = self.wait_for_history().await?;
        let imported = match upload {
            Some((cdn, cdn_key)) => {
                let archive = self
                    .net
                    .cdn_get(cdn, &format!("/attachments/{cdn_key}"), history::MAX_ARCHIVE)
                    .await?;
                let frames = history::frames(&key, &archive)?;
                history::import(&self.db.lock().expect("not poisoned"), &frames)?;
                true
            }
            None => false,
        };
        // Done either way: the phone uploads once, and a declined transfer isn't offered again.
        let db = self.db.lock().expect("not poisoned");
        if let Some(mut account) = account::load(&db)? {
            account.ephemeral_backup_key = None;
            account::update(&db, &account)?;
        }
        Ok(imported)
    }

    /// This device's settings. Read receipts follow the phone, which owns that setting.
    pub fn settings(&self) -> Result<Settings, CoreError> {
        let db = self.db.lock().expect("not poisoned");
        Ok(Settings {
            read_receipts: account::load(&db)?.is_some_and(|a| a.read_receipts),
            typing_indicators: account::typing_indicators(&db)?,
            notification_preview: account::notification_preview(&db)?,
        })
    }

    pub fn set_notification_preview(&self, preview: NotificationPreview) -> Result<(), CoreError> {
        Ok(account::set_notification_preview(
            &self.db.lock().expect("not poisoned"),
            preview,
        )?)
    }

    /// Stores a text message in a one-to-one chat as being sent, so it shows at once; `deliver` sends it.
    /// None for empty text.
    /// `reply_to` makes it a reply quoting that message of the same chat.
    pub fn queue_text(&self, conversation: i64, text: String, reply_to: Option<i64>) -> Result<Option<i64>, CoreError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let db = self.db.lock().expect("not poisoned");
        Self::check_target(&db, conversation)?;
        let message = send::save_outgoing(&db, conversation, text, store::now_ms())?;
        if let Some(quoted) = reply_to {
            send::set_quote(&db, message, quoted)?;
        }
        Ok(Some(message))
    }

    /// Stores a file to send in a one-to-one chat, encrypted at once, with an optional caption; `deliver`
    /// uploads and sends it.
    pub fn queue_attachment(
        &self,
        conversation: i64,
        data: Vec<u8>,
        content_type: String,
        file_name: Option<String>,
        caption: String,
    ) -> Result<i64, CoreError> {
        // The Swift app's default limit for files it sends.
        if data.len() > 100 * 1024 * 1024 {
            return Err(CoreError::Unsupported);
        }
        let db = self.db.lock().expect("not poisoned");
        Self::check_target(&db, conversation)?;
        let message = send::save_outgoing(&db, conversation, caption.trim(), store::now_ms())?;
        attachment::save_outgoing(&db, &self.files, message, &data, &content_type, file_name.as_deref())?;
        Ok(message)
    }

    /// Queues a failed message again; `deliver` then sends it. False when it wasn't failed.
    pub fn retry(&self, message: i64) -> Result<bool, CoreError> {
        Ok(send::requeue(&self.db.lock().expect("not poisoned"), message)?)
    }

    /// Sends a queued message; afterwards it is sent or failed.
    pub async fn deliver(&self, message: i64) -> Result<(), CoreError> {
        let result = self.deliver_queued(message).await;
        send::set_status(
            &self.db.lock().expect("not poisoned"),
            message,
            if result.is_ok() { 0 } else { 2 },
        )?;
        result
    }

    /// Downloads an attachment and keeps it, encrypted, once its MAC and digest check out.
    pub async fn download(&self, attachment: i64) -> Result<(), CoreError> {
        let source = attachment::source(&self.db.lock().expect("not poisoned"), attachment)?;
        let (cdn, path, key, digest, size) = source.ok_or(CoreError::Unsupported)?;
        let encrypted = self.net.cdn_get(cdn, &path, attachment::MAX_ENCRYPTED).await?;
        attachment::decrypt(&key, Some(&digest), &encrypted, size)
            .ok_or_else(|| CoreError::Network("attachment failed its integrity check".into()))?;
        attachment::store_file(&self.files, attachment, &encrypted)?;
        Ok(attachment::mark_downloaded(
            &self.db.lock().expect("not poisoned"),
            attachment,
        )?)
    }

    /// A downloaded attachment's content, decrypted for showing or saving.
    pub fn attachment_data(&self, attachment: i64) -> Result<Vec<u8>, CoreError> {
        let source = attachment::source(&self.db.lock().expect("not poisoned"), attachment)?;
        let (_, _, key, _, size) = source.ok_or(CoreError::Unsupported)?;
        let encrypted = attachment::read_file(&self.files, attachment)?;
        attachment::decrypt(&key, None, &encrypted, size)
            .ok_or_else(|| CoreError::Database("attachment file damaged".into()))
    }

    /// Unread messages in all chats.
    pub fn unread_total(&self) -> Result<u32, CoreError> {
        Ok(receive::unread_total(&self.db.lock().expect("not poisoned"))?)
    }

    /// The chats, most recent first.
    pub fn conversations(&self) -> Result<Vec<Conversation>, CoreError> {
        Ok(receive::conversations(&self.db.lock().expect("not poisoned"))?)
    }

    /// Stays connected to Signal and stores incoming messages, reconnecting as needed.
    /// Returns only when this device was unlinked.
    pub async fn receive(&self, listener: Arc<dyn ConversationsListener>) -> Result<(), CoreError> {
        use libsignal_net::chat::server_requests::ServerEvent;
        use libsignal_net::chat::{AuthenticatedChatHeaders, LanguageList};
        use libsignal_net::env::constants::CHAT_WEBSOCKET_PATH;

        let account = account::load(&self.db.lock().expect("not poisoned"))?.ok_or(CoreError::Unlinked)?;
        let aci = libsignal_core::Aci::parse_from_service_id_string(&account.aci).ok_or(CoreError::Unlinked)?;
        let device = libsignal_core::DeviceId::try_from(account.device_id).map_err(|_| CoreError::Unlinked)?;
        let roots = receive::trust_roots();
        // Messages already stored when receiving starts were seen before; only new ones notify.
        let mut notified = receive::newest_message(&self.db.lock().expect("not poisoned"))?;
        let mut backoff = Duration::from_secs(1);
        loop {
            let headers = AuthenticatedChatHeaders {
                aci,
                device_id: device,
                password: account.password.clone(),
                receive_stories: false.into(),
                languages: LanguageList::default(),
            };
            let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
            let connection = self
                .net
                .connect(
                    CHAT_WEBSOCKET_PATH,
                    Some(headers.into()),
                    Box::new(move |event| match ServerEvent::try_from(event) {
                        Ok(event) => drop(events.send(event)),
                        Err(e) => log::warn!("unexpected server request: {e}"),
                    }),
                )
                .await;
            match connection {
                Err(CoreError::Unlinked) => return Err(CoreError::Unlinked),
                Err(e) => log::warn!("receiving: {e}"),
                Ok(connection) => {
                    let connection = Arc::new(connection);
                    *self.chat.lock().expect("not poisoned") = Some(connection.clone());
                    backoff = Duration::from_secs(1);
                    let mut tried = std::collections::HashSet::new();
                    let names = self.fetch_names(&connection, &mut tried).await;
                    if self.refresh_groups(&connection, &mut tried).await || names {
                        listener.conversations_changed();
                    }
                    self.send_receipts(&connection, &account).await;
                    loop {
                        let event = tokio::select! {
                            event = inbox.recv() => event,
                            () = self.receipts.notified() => {
                                self.send_receipts(&connection, &account).await;
                                continue;
                            }
                        };
                        let Some(event) = event else { break };
                        match event {
                            ServerEvent::IncomingMessage {
                                envelope,
                                server_delivery_timestamp,
                                send_ack,
                                ..
                            } => {
                                let changed = {
                                    let db = self.db.lock().expect("not poisoned");
                                    receive::process(&db, &account, &envelope, server_delivery_timestamp, &roots)
                                };
                                // Only after it is stored, so a crash before this means it is delivered again.
                                let _ = send_ack(http::StatusCode::OK);
                                if changed {
                                    self.send_receipts(&connection, &account).await;
                                    self.fetch_names(&connection, &mut tried).await;
                                    self.refresh_groups(&connection, &mut tried).await;
                                    listener.conversations_changed();
                                    let arrived = receive::arrivals(&self.db.lock().expect("not poisoned"), notified)
                                        .unwrap_or_default();
                                    for arrival in arrived {
                                        notified = notified.max(arrival.message);
                                        listener.message_arrived(arrival);
                                    }
                                }
                            }
                            ServerEvent::Stopped(_) => break,
                            _ => {}
                        }
                    }
                    *self.chat.lock().expect("not poisoned") = None;
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }
}

impl Core {
    /// Long-polls until the phone has uploaded its history: the archive's CDN and key, or None when the
    /// phone gave up or the user declined.
    async fn wait_for_history(&self) -> Result<Option<(u32, String)>, CoreError> {
        const POLL_SECONDS: u64 = 300;
        let mut waited = 0;
        loop {
            let chat = self.chat.lock().expect("not poisoned").clone();
            let Some(chat) = chat else {
                // `receive` opens the connection; give it a while.
                if waited > 120 {
                    return Err(CoreError::Network("not connected".into()));
                }
                waited += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let request = libsignal_net::chat::Request {
                method: http::Method::GET,
                path: format!("/v1/devices/transfer_archive?timeout={POLL_SECONDS}")
                    .parse()
                    .map_err(|_| CoreError::Network("bad path".into()))?,
                headers: http::HeaderMap::new(),
                body: None,
            };
            let response = chat
                .send(request, Duration::from_secs(POLL_SECONDS + 10))
                .await
                .map_err(|e| CoreError::Network(e.to_string()))?;
            match response.status.as_u16() {
                200 => {
                    let body: serde_json::Value =
                        serde_json::from_slice(response.body.as_deref().unwrap_or_default()).unwrap_or_default();
                    return Ok(match (body["cdn"].as_u64(), body["key"].as_str()) {
                        (Some(cdn), Some(key)) => Some((cdn as u32, key.to_owned())),
                        _ => None,
                    });
                }
                // Nothing yet; ask again.
                204 => continue,
                status => return Err(CoreError::Network(format!("transfer archive: {status}"))),
            }
        }
    }

    /// Sends queued receipts, each tried once while connected: delivery receipts always, read receipts
    /// when the account allows them, and the read sync to this account's other devices.
    async fn send_receipts(&self, chat: &libsignal_net::chat::ChatConnection, account: &Account) {
        let (pending, read_receipts) = {
            let db = self.db.lock().expect("not poisoned");
            // Loaded again: the phone may have changed the setting since receiving started.
            let read_receipts = account::load(&db).ok().flatten().is_some_and(|a| a.read_receipts);
            (send::pending_receipts(&db).unwrap_or_default(), read_receipts)
        };
        for (author, kind, times) in pending {
            let (receipt, sync) = send::receipt_contents(&author, kind, &times);
            let timestamp = store::now_ms();
            if (kind == 1 || read_receipts)
                && let Err(e) = self
                    .send_to(chat, account, &author, &receipt, timestamp, How::Receipt)
                    .await
            {
                log::warn!("receipt not sent: {e}");
            }
            if let Some(sync) = sync
                && let Err(e) = self
                    .send_identified(chat, account, &account.aci, &sync, timestamp, true, How::Receipt)
                    .await
            {
                log::warn!("read sync not sent: {e}");
            }
            if let Err(e) = send::clear_receipts(&self.db.lock().expect("not poisoned"), &author, kind, &times) {
                log::warn!("receipts not cleared: {e}");
            }
        }
    }

    /// A chat can be sent to: a contact, or a group whose members are known.
    fn check_target(db: &rusqlite::Connection, conversation: i64) -> Result<(), CoreError> {
        let account = account::load(db)?.ok_or(CoreError::Unlinked)?;
        send::target(db, conversation, &account.aci)?
            .map(drop)
            .ok_or(CoreError::Unsupported)
    }

    async fn deliver_queued(&self, message: i64) -> Result<(), CoreError> {
        let (account, target, body, timestamp, quote) = {
            let db = self.db.lock().expect("not poisoned");
            let (thread, body, timestamp) = send::queued_message(&db, message)?.ok_or(CoreError::Unsupported)?;
            let account = account::load(&db)?.ok_or(CoreError::Unlinked)?;
            let target = send::target(&db, thread, &account.aci)?.ok_or(CoreError::Unsupported)?;
            let quote = send::quote_of(&db, message, &account.aci)?;
            (account, target, body, timestamp, quote)
        };
        let attachments = self.upload_attachments(message).await?;
        let data = proto::service::DataMessage {
            body: Some(body).filter(|b| !b.is_empty()),
            attachments,
            quote,
            ..Default::default()
        };
        let contents = send::wrap(&account, &target, data, None, timestamp);
        self.deliver_to(&account, &target, contents, timestamp).await
    }

    /// Sends a reaction, an edit or a delete for an own message in `message`'s chat, then applies it here.
    async fn update_message(
        &self,
        message: i64,
        build: impl FnOnce(&Account, &updates::Target) -> Result<(proto::service::DataMessage, Option<u64>), CoreError>,
        apply: impl FnOnce(
            &rusqlite::Connection,
            &Account,
            &updates::Target,
            &proto::service::DataMessage,
        ) -> rusqlite::Result<bool>,
    ) -> Result<(), CoreError> {
        let (account, chat, original) = {
            let db = self.db.lock().expect("not poisoned");
            let account = account::load(&db)?.ok_or(CoreError::Unlinked)?;
            let original = updates::target(&db, message)?.ok_or(CoreError::Unsupported)?;
            let chat = send::target(&db, original.thread, &account.aci)?.ok_or(CoreError::Unsupported)?;
            (account, chat, original)
        };
        let (data, edit_of) = build(&account, &original)?;
        let timestamp = store::now_ms();
        let contents = send::wrap(&account, &chat, data.clone(), edit_of, timestamp);
        self.deliver_to(&account, &chat, contents, timestamp).await?;
        apply(&self.db.lock().expect("not poisoned"), &account, &original, &data)?;
        Ok(())
    }
}

impl Core {
    /// Fetches the state of groups a message showed to be newer than known: name and members.
    /// Each group at most once per connection; true when one changed.
    async fn refresh_groups(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        tried: &mut std::collections::HashSet<String>,
    ) -> bool {
        let stale = groups::stale(&self.db.lock().expect("not poisoned")).unwrap_or_default();
        let mut changed = false;
        for (thread, master_key) in stale {
            if !tried.insert(format!("group:{thread}")) {
                continue;
            }
            match self.fetch_group(chat, &master_key).await {
                Ok(Some(state)) => {
                    changed |= groups::save_state(&self.db.lock().expect("not poisoned"), thread, &state).is_ok();
                }
                // Not a member (anymore): nothing to show until a newer revision arrives.
                Ok(None) => drop(groups::mark_fetched(&self.db.lock().expect("not poisoned"), thread)),
                Err(e) => log::warn!("group state: {e}"),
            }
        }
        changed
    }

    /// The group's current state, or None when the server won't show it to this account.
    async fn fetch_group(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        master_key: &[u8],
    ) -> Result<Option<groups::GroupState>, CoreError> {
        use prost::Message as _;
        let secret = groups::secret_params(master_key).ok_or(CoreError::Unsupported)?;
        let params = groups::server_params();
        let credential = self.group_credential(chat, &params).await?;
        let mut headers = http::HeaderMap::new();
        let authorization = groups::authorization(&params, &secret, &credential);
        headers.insert(
            http::header::AUTHORIZATION,
            authorization.parse().map_err(|_| CoreError::Unsupported)?,
        );
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/x-protobuf"),
        );
        let answer = self
            .net
            .https(
                net::Host::Storage,
                http::Method::GET,
                "/v2/groups",
                headers,
                Vec::new(),
                4 << 20,
            )
            .await;
        let body = match answer {
            Ok(body) => body,
            Err(CoreError::Network(e)) if e.contains("403") || e.contains("404") => return Ok(None),
            Err(e) => return Err(e),
        };
        let response = proto::groups::GroupResponse::decode(body.as_slice())
            .map_err(|e| CoreError::Network(format!("group: {e}")))?;
        Ok(response.group.map(|group| groups::decrypt(&secret, &group)))
    }

    async fn group_credential(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        params: &zkgroup::ServerPublicParams,
    ) -> Result<zkgroup::auth::AuthCredentialWithPni, CoreError> {
        let (today, end) = groups::credential_range(store::now_ms() / 1000);
        if let Some(credential) = groups::cached_credential(&self.db.lock().expect("not poisoned"), today) {
            return Ok(credential);
        }
        let account = account::load(&self.db.lock().expect("not poisoned"))?.ok_or(CoreError::Unlinked)?;
        let path = format!("/v1/certificate/auth/group?redemptionStartSeconds={today}&redemptionEndSeconds={end}");
        let body = Self::get(chat, &path).await?;
        let credential = groups::credential(&body, &account, today, params)
            .ok_or_else(|| CoreError::Network("unreadable group credential".into()))?;
        groups::cache_credential(&self.db.lock().expect("not poisoned"), today, &credential)?;
        Ok(credential)
    }

    /// Fetches and decrypts the profile names of contacts whose profile key arrived but whose name
    /// isn't known, each at most once per connection. True when a name was added.
    async fn fetch_names(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        tried: &mut std::collections::HashSet<String>,
    ) -> bool {
        use base64::Engine as _;
        let missing = profile::missing(&self.db.lock().expect("not poisoned")).unwrap_or_default();
        let mut added = false;
        for (aci, key) in missing {
            if !tried.insert(aci.clone()) {
                continue;
            }
            let Some(path) = profile::path(&aci, &key).and_then(|p| p.parse().ok()) else {
                continue;
            };
            let request = libsignal_net::chat::Request {
                method: http::Method::GET,
                path,
                headers: http::HeaderMap::new(),
                body: None,
            };
            let Ok(response) = chat.send(request, Duration::from_secs(10)).await else {
                continue;
            };
            let name = (response.status == http::StatusCode::OK)
                .then_some(response.body)
                .flatten()
                .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
                .and_then(|profile| profile["name"].as_str().map(str::to_owned))
                .and_then(|encrypted| base64::engine::general_purpose::STANDARD.decode(encrypted).ok())
                .and_then(|encrypted| profile::decrypt_name(&key, &encrypted));
            if let Some(name) = name {
                added |= profile::save(&self.db.lock().expect("not poisoned"), &aci, &name).is_ok();
            }
        }
        added
    }
}

impl Core {
    /// Uploads a message's attachments that aren't on the CDN yet; returns all its pointers.
    async fn upload_attachments(&self, message: i64) -> Result<Vec<proto::service::AttachmentPointer>, CoreError> {
        use base64::Engine as _;
        use libsignal_net_chat::api::Auth;
        use libsignal_net_chat::api::messages::AuthenticatedChatApi as _;

        let attachments = attachment::outgoing(&self.db.lock().expect("not poisoned"), message)?;
        let mut pointers = Vec::new();
        for (id, mut pointer) in attachments {
            if pointer.cdn_key.is_none() {
                let chat = self
                    .chat
                    .lock()
                    .expect("not poisoned")
                    .clone()
                    .ok_or_else(|| CoreError::Network("not connected".into()))?;
                let file = attachment::read_file(&self.files, id)?;
                let form = Auth(&*chat)
                    .get_upload_form(file.len() as u64)
                    .await
                    .map_err(|e| CoreError::Network(format!("{e:?}")))?;
                // shortcut: CDN3 (tus) only, which the server hands out today; add CDN2 if it ever answers with it.
                let path = form
                    .signed_upload_url
                    .strip_prefix("https://cdn3.signal.org")
                    .filter(|_| form.cdn == 3)
                    .ok_or(CoreError::Unsupported)?;
                let mut headers = http::HeaderMap::new();
                for (name, value) in &form.headers {
                    if let (Ok(name), Ok(value)) = (name.parse::<http::HeaderName>(), value.parse()) {
                        headers.insert(name, value);
                    }
                }
                let digest = base64::engine::general_purpose::STANDARD.encode(pointer.digest());
                for (name, value) in [
                    ("tus-resumable", "1.0.0".to_owned()),
                    ("upload-offset", "0".to_owned()),
                    ("upload-length", file.len().to_string()),
                    ("content-type", "application/offset+octet-stream".to_owned()),
                    // The CDN checks the upload against the digest the recipient will check.
                    ("x-signal-checksum-sha256", digest),
                ] {
                    headers.insert(name, value.parse().map_err(|_| CoreError::Network("header".into()))?);
                }
                self.net
                    .https(net::Host::Cdn3, http::Method::POST, path, headers, file, 64 * 1024)
                    .await?;
                attachment::mark_uploaded(&self.db.lock().expect("not poisoned"), id, 3, &form.key)?;
                pointer.cdn_number = Some(3);
                pointer.cdn_key = Some(form.key);
            }
            pointers.push(pointer);
        }
        Ok(pointers)
    }

    /// Sends to every recipient (each copy sealed when their profile key is known), then the transcript
    /// to this account's other devices. Fails if any recipient failed; a retry keeps the timestamp,
    /// so those who already have it see it once.
    async fn deliver_to(
        &self,
        account: &Account,
        target: &send::Target,
        (message, transcript): (Vec<u8>, Vec<u8>),
        timestamp: u64,
    ) -> Result<(), CoreError> {
        let chat = self
            .chat
            .lock()
            .expect("not poisoned")
            .clone()
            .ok_or_else(|| CoreError::Network("not connected".into()))?;
        let recipients = match target {
            send::Target::Contact(name) => std::slice::from_ref(name),
            send::Target::Group { members, .. } => members.as_slice(),
        };
        let mut failure = None;
        for name in recipients {
            if let Err(e) = self
                .send_to(&chat, account, name, &message, timestamp, How::Message)
                .await
            {
                log::warn!("not delivered to a recipient: {e}");
                failure.get_or_insert(e);
            }
        }
        self.send_identified(&chat, account, &account.aci, &transcript, timestamp, true, How::Message)
            .await?;
        failure.map_or(Ok(()), Err)
    }

    async fn send_to(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        account: &Account,
        name: &str,
        message: &[u8],
        timestamp: u64,
        how: How,
    ) -> Result<(), CoreError> {
        let access = send::access_key(&self.db.lock().expect("not poisoned"), name)?;
        if let Some(access) = access {
            match self
                .send_sealed(chat, account, name, access, message, timestamp, how)
                .await
            {
                Ok(()) => return Ok(()),
                Err(SealedError::Unauthorized) => {}
                Err(SealedError::Core(e)) => return Err(e),
            }
        }
        self.send_identified(chat, account, name, message, timestamp, false, how)
            .await
    }

    fn local(account: &Account) -> Result<libsignal_protocol::ProtocolAddress, CoreError> {
        let device = libsignal_core::DeviceId::try_from(account.device_id).map_err(|_| CoreError::Unlinked)?;
        Ok(libsignal_protocol::ProtocolAddress::new(account.aci.clone(), device))
    }

    /// `GET` on the authenticated connection; the body of a 200 answer.
    async fn get(chat: &libsignal_net::chat::ChatConnection, path: &str) -> Result<Vec<u8>, CoreError> {
        let request = libsignal_net::chat::Request {
            method: http::Method::GET,
            path: path.parse().map_err(|_| CoreError::Network("bad path".into()))?,
            headers: http::HeaderMap::new(),
            body: None,
        };
        let response = chat
            .send(request, Duration::from_secs(20))
            .await
            .map_err(|e| CoreError::Network(e.to_string()))?;
        match response.status.as_u16() {
            200 => Ok(response.body.map(|b| b.to_vec()).unwrap_or_default()),
            404 => Err(CoreError::Network("not found".into())),
            status => Err(CoreError::Network(format!("{path}: {status}"))),
        }
    }

    /// Starts sessions with `devices` of `name` (all when `None`), from keys fetched on the authenticated connection.
    async fn fetch_sessions(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        account: &Account,
        name: &str,
        devices: Option<&[libsignal_core::DeviceId]>,
        skip: Option<libsignal_core::DeviceId>,
    ) -> Result<usize, CoreError> {
        let body = Self::get(chat, &format!("/v2/keys/{name}/*")).await?;
        let (identity, mut bundles) =
            send::bundles(&body, skip).ok_or_else(|| CoreError::Network("unreadable prekeys".into()))?;
        if let Some(devices) = devices {
            bundles.retain(|(device, _)| devices.contains(device));
        }
        let db = self.db.lock().expect("not poisoned");
        send::start_sessions(
            &send::local_store(&db, account)?,
            &Self::local(account)?,
            name,
            &identity,
            &bundles,
        )?;
        Ok(bundles.len())
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_identified(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        account: &Account,
        name: &str,
        plaintext: &[u8],
        timestamp: u64,
        to_own_devices: bool,
        how: How,
    ) -> Result<(), CoreError> {
        use libsignal_net_chat::api::messages::{
            AuthenticatedChatApi as _, SingleOutboundMessage, UnsealedSendFailure,
        };
        use libsignal_net_chat::api::{Auth, RequestError};

        let local = Self::local(account)?;
        let skip = to_own_devices.then_some(local.device_id());
        let target = send::service_id(name)?;
        let time = libsignal_protocol::Timestamp::from_epoch_millis(timestamp);
        for _ in 0..3 {
            let encrypted = {
                let db = self.db.lock().expect("not poisoned");
                let devices = send::devices(&db, name, skip)?;
                if devices.is_empty() {
                    None
                } else {
                    let store = send::local_store(&db, account)?;
                    Some(send::encrypt(&store, &local, name, &devices, plaintext, None).map_err(protocol_error)?)
                }
            };
            let Some(send::Encrypted::Plain(messages)) = encrypted else {
                // A linked device with no other devices has nobody to tell.
                if self.fetch_sessions(chat, account, name, None, skip).await? == 0 && to_own_devices {
                    return Ok(());
                }
                continue;
            };
            let outbound: Vec<_> = messages
                .into_iter()
                .map(|(device_id, registration_id, contents)| SingleOutboundMessage {
                    device_id,
                    registration_id,
                    contents,
                })
                .collect();
            let mismatch = if to_own_devices {
                match Auth(chat).send_sync_message(time, &outbound, how.urgent()).await {
                    Ok(()) => return Ok(()),
                    Err(RequestError::Other(mismatch)) => mismatch,
                    Err(e) => return Err(CoreError::Network(format!("{:?}", e))),
                }
            } else {
                match Auth(chat)
                    .send_message(target, time, &outbound, how.online_only(), how.urgent())
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(RequestError::Other(UnsealedSendFailure::MismatchedDevices(mismatch))) => mismatch,
                    Err(RequestError::Other(UnsealedSendFailure::ServiceIdNotFound)) => {
                        return Err(CoreError::Network("no longer on Signal".into()));
                    }
                    Err(e) => return Err(CoreError::Network(e.to_string())),
                }
            };
            self.fix_devices(
                chat,
                account,
                name,
                &mismatch.extra_devices,
                &mismatch.missing_devices,
                &mismatch.stale_devices,
                skip,
            )
            .await?;
        }
        Err(CoreError::Network("the recipient's devices kept changing".into()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn fix_devices(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        account: &Account,
        name: &str,
        extra: &[libsignal_core::DeviceId],
        missing: &[libsignal_core::DeviceId],
        stale: &[libsignal_core::DeviceId],
        skip: Option<libsignal_core::DeviceId>,
    ) -> Result<(), CoreError> {
        send::forget_devices(&self.db.lock().expect("not poisoned"), name, &[extra, stale].concat())?;
        let wanted = [missing, stale].concat();
        if !wanted.is_empty() {
            self.fetch_sessions(chat, account, name, Some(&wanted), skip).await?;
        }
        Ok(())
    }

    async fn sender_certificate(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
    ) -> Result<libsignal_protocol::SenderCertificate, CoreError> {
        use base64::Engine as _;
        if let Some(certificate) = send::cached_certificate(&self.db.lock().expect("not poisoned")) {
            return Ok(certificate);
        }
        let body = Self::get(chat, "/v1/certificate/delivery?includeE164=false").await?;
        let bytes = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v["certificate"]
                    .as_str()
                    .and_then(|c| base64::engine::general_purpose::STANDARD.decode(c).ok())
            })
            .ok_or_else(|| CoreError::Network("unreadable sender certificate".into()))?;
        let certificate = libsignal_protocol::SenderCertificate::deserialize(&bytes).map_err(protocol_error)?;
        send::cache_certificate(&self.db.lock().expect("not poisoned"), &bytes)?;
        Ok(certificate)
    }

    async fn unauth_connection(&self) -> Result<Arc<libsignal_net::chat::ChatConnection>, CoreError> {
        use libsignal_net::chat::{LanguageList, UnauthenticatedChatHeaders};
        use libsignal_net::env::constants::CHAT_WEBSOCKET_PATH;
        let mut cached = self.unauth.lock().await;
        if let Some(connection) = cached.as_ref() {
            return Ok(connection.clone());
        }
        let headers = UnauthenticatedChatHeaders {
            languages: LanguageList::default(),
        };
        let connection = Arc::new(
            self.net
                .connect(CHAT_WEBSOCKET_PATH, Some(headers.into()), Box::new(|_| {}))
                .await?,
        );
        *cached = Some(connection.clone());
        Ok(connection)
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_sealed(
        &self,
        chat: &libsignal_net::chat::ChatConnection,
        account: &Account,
        name: &str,
        access: [u8; 16],
        plaintext: &[u8],
        timestamp: u64,
        how: How,
    ) -> Result<(), SealedError> {
        use std::borrow::Cow;

        use libsignal_net_chat::api::keys::{DeviceSpecifier, GetPreKeysFailure, UnauthenticatedChatApi as _};
        use libsignal_net_chat::api::messages::{
            SealedSendFailure, SingleOutboundMessage, UnauthenticatedChatApi as _, UserBasedSendAuthorization,
        };
        use libsignal_net_chat::api::{RequestError, Unauth, UserBasedAuthorization};

        let certificate = self.sender_certificate(chat).await?;
        let unauth = self.unauth_connection().await?;
        let local = Self::local(account)?;
        let target = send::service_id(name)?;
        let time = libsignal_protocol::Timestamp::from_epoch_millis(timestamp);
        let network = |e: String| -> SealedError { SealedError::Core(CoreError::Network(e)) };
        for _ in 0..3 {
            let encrypted = {
                let db = self.db.lock().expect("not poisoned");
                let devices = send::devices(&db, name, None).map_err(CoreError::from)?;
                if devices.is_empty() {
                    None
                } else {
                    let store = send::local_store(&db, account)?;
                    Some(
                        send::encrypt(&store, &local, name, &devices, plaintext, Some(&certificate))
                            .map_err(protocol_error)?,
                    )
                }
            };
            let Some(send::Encrypted::Sealed(messages)) = encrypted else {
                // Keys fetched with the access key, so the server doesn't learn who asked.
                let auth = UserBasedAuthorization::AccessKey(access);
                let (identity, bundles) = match Unauth(&*unauth)
                    .get_pre_keys(auth, target, DeviceSpecifier::AllDevices)
                    .await
                {
                    Ok(keys) => keys,
                    Err(RequestError::Other(GetPreKeysFailure::Unauthorized)) => return Err(SealedError::Unauthorized),
                    Err(e) => {
                        *self.unauth.lock().await = None;
                        return Err(network(e.to_string()));
                    }
                };
                let bundles: Vec<_> = bundles
                    .into_iter()
                    .map(|b| (b.device_id().expect("from the server"), b))
                    .collect();
                let db = self.db.lock().expect("not poisoned");
                send::start_sessions(&send::local_store(&db, account)?, &local, name, &identity, &bundles)?;
                continue;
            };
            let contents: Vec<_> = messages
                .iter()
                .map(|(device_id, registration_id, bytes)| SingleOutboundMessage {
                    device_id: *device_id,
                    registration_id: *registration_id,
                    contents: Cow::Borrowed(bytes.as_slice()),
                })
                .collect();
            let auth = UserBasedSendAuthorization::User(UserBasedAuthorization::AccessKey(access));
            match Unauth(&*unauth)
                .send_message(target, time, contents, auth, how.online_only(), how.urgent())
                .await
            {
                Ok(()) => return Ok(()),
                Err(RequestError::Other(SealedSendFailure::Unauthorized)) => return Err(SealedError::Unauthorized),
                Err(RequestError::Other(SealedSendFailure::ServiceIdNotFound)) => {
                    return Err(network("no longer on Signal".into()));
                }
                Err(RequestError::Other(SealedSendFailure::MismatchedDevices(m))) => {
                    self.fix_devices(
                        chat,
                        account,
                        name,
                        &m.extra_devices,
                        &m.missing_devices,
                        &m.stale_devices,
                        None,
                    )
                    .await?;
                }
                Err(e) => {
                    *self.unauth.lock().await = None;
                    return Err(network(e.to_string()));
                }
            }
        }
        Err(network("the recipient's devices kept changing".into()))
    }
}

/// A fresh database key for the Keychain: 256-bit key and 128-bit salt.
#[uniffi::export]
pub fn new_key_spec() -> Vec<u8> {
    use rand::{RngCore as _, TryRngCore as _};
    let mut key = vec![0u8; db::KEY_SPEC_LEN];
    rand::rngs::OsRng.unwrap_err().fill_bytes(&mut key);
    key
}

/// Reads what the Swift app's database holds, without writing to it.
#[uniffi::export]
pub fn legacy_summary(database_path: String, key_spec: Vec<u8>) -> Result<LegacySummary, CoreError> {
    legacy::inspect(Path::new(&database_path), &key_spec)
}

#[cfg(test)]
mod tests {
    /// Swift calls the constructor from a plain thread, with no async runtime around it.
    #[test]
    fn core_opens_without_a_runtime_and_starts_unlinked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.sqlite").to_str().unwrap().to_owned();
        let core = super::Core::new(path, super::new_key_spec(), "macOS/15.0".into()).unwrap();
        assert!(core.account().unwrap().is_none());
    }

    #[test]
    fn qr_code_is_square() {
        let code = super::qr_code("sgnl://linkdevice?uuid=abc&pub_key=Bfv7&capabilities=");
        assert_eq!(code.modules.len() as u32, code.size * code.size);
        // Finder pattern: the top-left corner module is dark.
        assert!(code.modules[0]);
    }
}
