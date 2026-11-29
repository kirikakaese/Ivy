//! Receiving: decrypting what the server delivers and storing the messages it carries.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::FutureExt as _;
use libsignal_core::ServiceId;
use libsignal_protocol::{
    CiphertextMessageType, DeviceId, IdentityKeyPair, PreKeySignalMessage, ProtocolAddress, PublicKey,
    SenderKeyDistributionMessage, SignalMessage, SignalProtocolError, Timestamp, group_decrypt, message_decrypt_prekey,
    message_decrypt_signal, process_sender_key_distribution_message, sealed_sender_decrypt_to_usmc,
};
use prost::Message as _;
use rand::{TryRngCore as _, rngs::OsRng};
use rusqlite::{Connection, OptionalExtension as _, params};
use zkgroup::groups::{GroupMasterKey, GroupSecretParams};

use crate::CoreError;
use crate::account::Account;
use crate::proto::service::{Content, DataMessage, Envelope, envelope};
use crate::store::{self, Store};
use crate::updates;

/// Signal's production sealed sender trust roots, as in the Swift app (TSConstants.kUDTrustRoots).
const TRUST_ROOTS: [&str; 2] = [
    "BXu6QIKVz5MA8gstzfOgRQGqyLqOwNKHL6INkv3IHWMF",
    "BUkY0I+9+oPgDCn4+Ac6Iu813yvqkDr/ga8DzLxFxuk6",
];

pub fn trust_roots() -> Vec<PublicKey> {
    TRUST_ROOTS
        .iter()
        .map(|key| PublicKey::deserialize(&STANDARD.decode(key).expect("base64")).expect("valid key"))
        .collect()
}

/// The stores only touch SQLite, so libsignal's futures finish without waiting.
fn now<T>(future: impl Future<Output = T>) -> T {
    future.now_or_never().expect("the stores never wait")
}

fn service_id(binary: Option<&[u8]>, text: Option<&str>) -> Option<ServiceId> {
    binary
        .and_then(ServiceId::parse_from_service_id_binary)
        .or_else(|| text.and_then(ServiceId::parse_from_service_id_string))
}

/// Who sent a decrypted message, and its `Content`.
struct Decrypted {
    sender: ProtocolAddress,
    e164: Option<String>,
    content: Vec<u8>,
}

fn local_store<'a>(db: &'a Connection, account: &Account, pni: bool) -> Result<Store<'a>, CoreError> {
    let invalid = || CoreError::Database("account keys".into());
    let (identity, keys, registration_id) = match pni {
        false => (store::ACI, &account.aci_identity, account.aci_registration_id),
        true => (
            store::PNI,
            account.pni_identity.as_ref().ok_or_else(invalid)?,
            account.pni_registration_id.ok_or_else(invalid)?,
        ),
    };
    let keys = IdentityKeyPair::try_from(keys.as_slice()).map_err(|_| invalid())?;
    Ok(Store {
        db,
        identity,
        keys,
        registration_id,
    })
}

fn decrypt_session(
    store: &Store,
    kind: CiphertextMessageType,
    bytes: &[u8],
    sender: &ProtocolAddress,
    local: &ProtocolAddress,
) -> Result<Vec<u8>, SignalProtocolError> {
    let mut rng = OsRng.unwrap_err();
    let (mut a, mut b, mut c, d, mut e) = (
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
    );
    match kind {
        CiphertextMessageType::Whisper => now(message_decrypt_signal(
            &SignalMessage::try_from(bytes)?,
            sender,
            local,
            &mut a,
            &mut b,
            &mut rng,
        )),
        CiphertextMessageType::PreKey => now(message_decrypt_prekey(
            &PreKeySignalMessage::try_from(bytes)?,
            sender,
            local,
            &mut a,
            &mut b,
            &mut c,
            &d,
            &mut e,
            &mut rng,
        )),
        CiphertextMessageType::SenderKey => now(group_decrypt(bytes, &mut a, sender)),
        other => Err(SignalProtocolError::InvalidMessage(
            other,
            "not a message with content".into(),
        )),
    }
}

/// `Ok(None)` for envelopes without a message: receipts, decryption errors, our own sealed sends.
fn decrypt(
    store: &Store,
    account: &Account,
    envelope: &Envelope,
    local: &ProtocolAddress,
    server_time: Timestamp,
    roots: &[PublicKey],
) -> Result<Option<Decrypted>, SignalProtocolError> {
    let bytes = envelope.content.as_deref().unwrap_or_default();
    let session_kind = match envelope.r#type() {
        envelope::Type::Ciphertext => Some(CiphertextMessageType::Whisper),
        envelope::Type::PrekeyBundle => Some(CiphertextMessageType::PreKey),
        envelope::Type::UnidentifiedSender => None,
        _ => return Ok(None),
    };
    if let Some(kind) = session_kind {
        let source = service_id(
            envelope.source_service_id_binary.as_deref(),
            envelope.source_service_id.as_deref(),
        )
        .ok_or_else(|| SignalProtocolError::InvalidArgument("envelope without a sender".into()))?;
        let device = DeviceId::try_from(envelope.source_device())
            .map_err(|_| SignalProtocolError::InvalidArgument("bad sender device".into()))?;
        let sender = ProtocolAddress::new(source.service_id_string(), device);
        let content = decrypt_session(store, kind, bytes, &sender, local)?;
        return Ok(Some(Decrypted {
            sender,
            e164: None,
            content,
        }));
    }

    let usmc = now(sealed_sender_decrypt_to_usmc(bytes, store))?;
    let certificate = usmc.sender()?;
    // Checked against every root, so which one signed isn't revealed by timing.
    if !certificate.validate_with_trust_roots(roots, server_time)? {
        return Err(SignalProtocolError::InvalidSealedSenderMessage(
            "not signed by a trust root".into(),
        ));
    }
    let sender = ProtocolAddress::new(certificate.sender_uuid()?.to_owned(), certificate.sender_device_id()?);
    if sender.name() == account.aci && u32::from(sender.device_id()) == account.device_id {
        return Ok(None);
    }
    let e164 = certificate.sender_e164()?.map(str::to_owned);
    match usmc.msg_type()? {
        CiphertextMessageType::Plaintext => Ok(None),
        kind => {
            let content = decrypt_session(store, kind, usmc.contents()?, &sender, local)?;
            Ok(Some(Decrypted { sender, e164, content }))
        }
    }
}

/// Signal pads content with 0x80 and zeros.
pub(crate) fn unpad(mut bytes: Vec<u8>) -> Vec<u8> {
    if let Some(end) = bytes.iter().rposition(|&b| b != 0)
        && bytes[end] == 0x80
    {
        bytes.truncate(end);
    }
    bytes
}

enum Chat {
    Contact(String),
    Group {
        id: [u8; 32],
        master_key: [u8; 32],
        revision: u32,
    },
}

fn group_of(message: &DataMessage) -> Option<Chat> {
    let context = message.group_v2.as_ref()?;
    let master_key: [u8; 32] = context.master_key.as_deref()?.try_into().ok()?;
    let id = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key)).get_group_identifier();
    Some(Chat::Group {
        id,
        master_key,
        revision: context.revision(),
    })
}

fn thread_id(db: &Connection, chat: &Chat) -> rusqlite::Result<i64> {
    let (column, value): (&str, rusqlite::types::Value) = match chat {
        Chat::Contact(id) => ("service_id", id.clone().into()),
        Chat::Group { id, .. } => ("group_id", id.to_vec().into()),
    };
    db.execute(
        &format!("INSERT OR IGNORE INTO thread ({column}) VALUES (?1)"),
        [&value],
    )?;
    let thread = db.query_row(&format!("SELECT id FROM thread WHERE {column} = ?1"), [&value], |r| {
        r.get(0)
    })?;
    // The group's state is fetched when a message mentions a newer revision than the one known.
    if let Chat::Group {
        master_key, revision, ..
    } = chat
    {
        db.execute(
            "UPDATE thread SET master_key = ?2, revision = max(revision, ?3) WHERE id = ?1",
            params![thread, master_key.as_slice(), revision],
        )?;
    }
    Ok(thread)
}

/// Stores a message once; true when it is new.
fn save_message(
    db: &Connection,
    own: &str,
    chat: &Chat,
    author: &str,
    message: &DataMessage,
    sent_at: u64,
) -> rusqlite::Result<bool> {
    let body = message.body.clone().unwrap_or_default();
    if body.is_empty() && message.attachments.is_empty() && message.sticker.is_none() {
        return Ok(false);
    }
    let thread = thread_id(db, chat)?;
    let received_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let added = db.execute(
        "INSERT OR IGNORE INTO message (thread, author, sent_at, received_at, body) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![thread, author, sent_at as i64, received_at, body],
    )? == 1;
    if added {
        let id = db.last_insert_rowid();
        crate::attachment::save_pointers(db, id, &message.attachments)?;
        if let Some(quote) = &message.quote
            && let Some(author) = aci_string(quote.author_aci_binary.as_deref(), quote.author_aci.as_deref())
        {
            db.execute(
                "UPDATE message SET quote_author = ?2, quote_sent_at = ?3, quote_text = ?4 WHERE id = ?1",
                params![
                    id,
                    if author == own { "" } else { author.as_str() },
                    quote.id.unwrap_or_default() as i64,
                    quote.text.clone().unwrap_or_default()
                ],
            )?;
        }
        if !author.is_empty() {
            db.execute(
                "INSERT OR IGNORE INTO receipt_out VALUES (?1, ?2, 1)",
                params![author, sent_at as i64],
            )?;
        }
        db.execute(
            "UPDATE thread SET last_at = max(last_at, ?2), unread = unread + ?3 WHERE id = ?1",
            params![thread, sent_at as i64, !author.is_empty()],
        )?;
    }
    Ok(added)
}

pub(crate) fn remember(
    db: &Connection,
    sender: &str,
    e164: Option<&str>,
    profile_key: Option<&[u8]>,
) -> rusqlite::Result<()> {
    db.execute("INSERT OR IGNORE INTO recipient (service_id) VALUES (?1)", [sender])?;
    if let Some(e164) = e164 {
        db.execute(
            "UPDATE recipient SET e164 = ?2 WHERE service_id = ?1",
            params![sender, e164],
        )?;
    }
    if let Some(key) = profile_key.filter(|k| k.len() == 32) {
        // A new key means a new profile: the name is fetched again.
        db.execute(
            "UPDATE recipient SET name = CASE WHEN profile_key IS ?2 THEN name END, profile_key = ?2 WHERE service_id = ?1",
            params![sender, key],
        )?;
    }
    Ok(())
}

/// Decrypts one envelope and stores what it says. True when the conversation list changed.
/// A database error is returned: nothing was stored, so the envelope must not be acknowledged and
/// the server delivers it again. Any other error is logged and swallowed: the envelope is
/// acknowledged, or the server would deliver it again forever.
pub fn process(
    db: &Connection,
    account: &Account,
    envelope: &[u8],
    server_time: Timestamp,
    roots: &[PublicKey],
) -> Result<bool, CoreError> {
    match try_process(db, account, envelope, server_time, roots) {
        Ok(changed) => Ok(changed),
        Err(e @ CoreError::Database(_)) => Err(e),
        Err(e) => {
            // shortcut: no retry receipt is sent, so the sender doesn't resend; add with the send slice.
            log::warn!("dropped an envelope: {e}");
            Ok(false)
        }
    }
}

fn try_process(
    db: &Connection,
    account: &Account,
    bytes: &[u8],
    server_time: Timestamp,
    roots: &[PublicKey],
) -> Result<bool, CoreError> {
    let envelope = Envelope::decode(bytes).map_err(|e| CoreError::Network(format!("envelope: {e}")))?;
    let destination = service_id(
        envelope.destination_service_id_binary.as_deref(),
        envelope.destination_service_id.as_deref(),
    );
    let pni = matches!(destination, Some(ServiceId::Pni(_))) && account.pni.is_some();
    let store = local_store(db, account, pni)?;
    let local_name = if pni {
        account.pni.clone().unwrap_or_default()
    } else {
        account.aci.clone()
    };
    let local = ProtocolAddress::new(
        local_name,
        DeviceId::try_from(account.device_id).map_err(|_| CoreError::InvalidProvisioning)?,
    );
    let protocol_error = |e: SignalProtocolError| match e {
        // The stores failed to read or write: nothing about the message is wrong.
        SignalProtocolError::InvalidState("database", e) => CoreError::Database(e),
        e => CoreError::Network(format!("decrypt: {e}")),
    };

    let tx = db.unchecked_transaction()?;
    let Some(decrypted) = decrypt(&store, account, &envelope, &local, server_time, roots).map_err(protocol_error)?
    else {
        return Ok(false);
    };
    let content = Content::decode(unpad(decrypted.content).as_slice())
        .map_err(|e| CoreError::Network(format!("content: {e}")))?;
    let sender = decrypted.sender.name().to_owned();
    if let Some(skdm) = content.sender_key_distribution_message.as_deref() {
        let skdm = SenderKeyDistributionMessage::try_from(skdm).map_err(protocol_error)?;
        let mut keys = store.clone();
        now(process_sender_key_distribution_message(
            &decrypted.sender,
            &skdm,
            &mut keys,
        ))
        .map_err(protocol_error)?;
    }

    let own = account.aci.as_str();
    let mut changed = false;
    if sender == own {
        // From this account's other devices: what was sent there, and what was read there.
        let sync = content.sync_message.unwrap_or_default();
        // The phone owns the read receipts setting and tells its linked devices when it changes.
        if let Some(on) = sync.configuration.as_ref().and_then(|c| c.read_receipts)
            && u32::from(decrypted.sender.device_id()) == 1
        {
            changed |= crate::account::set_read_receipts(db, on)?;
        }
        changed |= updates::read_elsewhere(db, &sync.read, own)?;
        if let Some(sent) = sync.sent {
            let timestamp = sent
                .timestamp
                .or(sent.message.as_ref().and_then(|m| m.timestamp))
                .unwrap_or_default();
            if let Some(edit) = sent.edit_message.as_ref()
                && let Some(message) = edit.data_message.as_ref()
            {
                changed |= updates::edit(db, "", edit.target_sent_timestamp(), message)?;
            } else if let Some(message) = sent.message.as_ref() {
                changed |= apply_or_save(db, own, "", message, timestamp, || {
                    group_of(message).or_else(|| {
                        service_id(
                            sent.destination_service_id_binary.as_deref(),
                            sent.destination_service_id.as_deref(),
                        )
                        .map(|id| Chat::Contact(id.service_id_string()))
                    })
                })?;
            }
        }
    } else {
        if let Some(receipt) = content.receipt_message.as_ref() {
            changed |= updates::receipt(db, &sender, receipt.r#type(), &receipt.timestamp)?;
        }
        if let Some(edit) = content.edit_message.as_ref()
            && let Some(message) = edit.data_message.as_ref()
        {
            changed |= updates::edit(db, &sender, edit.target_sent_timestamp(), message)?;
        }
        if let Some(message) = content.data_message.as_ref() {
            remember(db, &sender, decrypted.e164.as_deref(), message.profile_key.as_deref())?;
            let timestamp = message.timestamp.or(envelope.timestamp).unwrap_or_default();
            let group = group_of(message);
            if may_post(db, group.as_ref(), &sender)? {
                changed |= apply_or_save(db, own, &sender, message, timestamp, || {
                    Some(group.unwrap_or(Chat::Contact(sender.clone())))
                })?;
            } else {
                log::warn!("dropped a group message from someone who isn't a member");
            }
        }
    }
    tx.commit()?;
    Ok(changed)
}

/// Whether `sender` may write in `chat`. Everyone may in a one-to-one chat. In a group they must be a
/// member, unless its members aren't known yet or the message names a newer revision than the one on
/// record (they may have just joined; the newer state is fetched next).
fn may_post(db: &Connection, chat: Option<&Chat>, sender: &str) -> rusqlite::Result<bool> {
    let Some(Chat::Group { id, revision, .. }) = chat else {
        return Ok(true);
    };
    let known: Option<(i64, bool, bool)> = db
        .query_row(
            "SELECT fetched_revision,
                    EXISTS (SELECT 1 FROM group_member WHERE thread = thread.id),
                    EXISTS (SELECT 1 FROM group_member WHERE thread = thread.id AND service_id = ?2)
             FROM thread WHERE group_id = ?1",
            params![id.as_slice(), sender],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match known {
        Some((fetched, true, member)) if i64::from(*revision) <= fetched => member,
        _ => true,
    })
}

/// A reaction or a delete for everyone applies to an earlier message; anything else is a new one.
fn apply_or_save(
    db: &Connection,
    own: &str,
    author: &str,
    message: &DataMessage,
    timestamp: u64,
    chat: impl FnOnce() -> Option<Chat>,
) -> rusqlite::Result<bool> {
    if let Some(reaction) = message.reaction.as_ref() {
        return updates::reaction(db, author, own, reaction);
    }
    if let Some(delete) = message.delete.as_ref() {
        return updates::delete(db, author, delete.target_sent_timestamp());
    }
    match chat() {
        Some(chat) => save_message(db, own, &chat, author, message, timestamp),
        None => Ok(false),
    }
}

pub(crate) fn aci_string(binary: Option<&[u8]>, text: Option<&str>) -> Option<String> {
    service_id(binary, text).map(|id| id.service_id_string())
}

/// One row of the conversation list.
#[derive(uniffi::Record, Debug, PartialEq)]
pub struct Conversation {
    pub id: i64,
    /// The contact's name or number, or the group's name; absent when not known yet.
    pub title: Option<String>,
    pub is_group: bool,
    /// The newest message's text; empty for a message with only attachments.
    pub snippet: String,
    pub timestamp_ms: u64,
    pub unread: u32,
    /// This account wrote in the chat, so its attachments download by themselves.
    pub accepted: bool,
}

/// The snippet skips messages deleted for everyone.
// shortcut: a chat whose only message was deleted shows the attachment label; give Conversation a deleted flag if that matters.
pub fn conversations(db: &Connection) -> rusqlite::Result<Vec<Conversation>> {
    let mut query = db.prepare(
        "SELECT t.id, coalesce(t.title, r.name, r.e164), t.group_id IS NOT NULL, t.last_at, t.unread,
                (SELECT body FROM message m WHERE m.thread = t.id AND NOT m.deleted ORDER BY m.sent_at DESC LIMIT 1),
                EXISTS (SELECT 1 FROM message m WHERE m.thread = t.id AND m.author = '')
         FROM thread t LEFT JOIN recipient r ON r.service_id = t.service_id
         ORDER BY t.last_at DESC",
    )?;
    query
        .query_map([], |r| {
            Ok(Conversation {
                id: r.get(0)?,
                title: r.get(1)?,
                is_group: r.get(2)?,
                timestamp_ms: r.get::<_, i64>(3)? as u64,
                unread: r.get(4)?,
                snippet: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                accepted: r.get(6)?,
            })
        })?
        .collect()
}

#[derive(uniffi::Enum, Debug, PartialEq, Clone, Copy)]
pub enum MessageStatus {
    /// Received, or sent to the server.
    Done,
    Sending,
    /// Not sent; `Core::retry` sends it again.
    Failed,
}

/// One message in a chat, as the chat shows it.
#[derive(uniffi::Record, Debug, PartialEq)]
pub struct ChatMessage {
    pub id: i64,
    pub outgoing: bool,
    /// The author's name or number in a group chat; absent for this account and in one-to-one chats.
    pub author: Option<String>,
    /// Empty for a message with only attachments.
    pub body: String,
    pub sent_at_ms: u64,
    pub status: MessageStatus,
    pub attachments: Vec<crate::attachment::Attachment>,
    pub receipt: Receipt,
    pub edited: bool,
    /// Deleted for everyone by its author; its text and attachments are gone.
    pub deleted: bool,
    pub reactions: Vec<updates::ReactionCount>,
    /// An own sent message that can still be edited or deleted for everyone.
    pub changeable: bool,
    /// The message this one replies to, as quoted when it was written.
    pub quote: Option<Quote>,
}

#[derive(uniffi::Record, Debug, PartialEq, Clone)]
pub struct Quote {
    pub from_me: bool,
    /// The quoted message's author's name, if known.
    pub author: Option<String>,
    pub body: String,
}

/// How far an own message got.
#[derive(uniffi::Enum, Debug, PartialEq, Clone, Copy)]
pub enum Receipt {
    None,
    Delivered,
    Read,
}

/// A page of a chat's messages, newest first: the newest `limit`, or those just older than `before`.
pub fn messages(db: &Connection, thread: i64, before: Option<i64>, limit: u32) -> rusqlite::Result<Vec<ChatMessage>> {
    let mut query = db.prepare(
        "SELECT m.id, m.author = '', CASE WHEN t.group_id IS NULL OR m.author = '' THEN NULL
                ELSE coalesce(r.name, r.e164, '') END, m.body, m.sent_at, m.status, m.receipt, m.edited, m.deleted,
                m.quote_sent_at IS NOT NULL, m.quote_author = '',
                (SELECT coalesce(name, e164) FROM recipient WHERE service_id = m.quote_author), m.quote_text
         FROM message m JOIN thread t ON t.id = m.thread LEFT JOIN recipient r ON r.service_id = m.author
         WHERE m.thread = ?1 AND (?2 IS NULL OR (m.sent_at, m.id) < (SELECT sent_at, id FROM message WHERE id = ?2))
         ORDER BY m.sent_at DESC, m.id DESC LIMIT ?3",
    )?;
    query
        .query_map(params![thread, before, limit], |r| {
            Ok(ChatMessage {
                id: r.get(0)?,
                outgoing: r.get(1)?,
                author: r.get::<_, Option<String>>(2)?.filter(|a| !a.is_empty()),
                body: r.get(3)?,
                sent_at_ms: r.get::<_, i64>(4)? as u64,
                status: match r.get::<_, u8>(5)? {
                    1 => MessageStatus::Sending,
                    2 => MessageStatus::Failed,
                    _ => MessageStatus::Done,
                },
                attachments: Vec::new(),
                receipt: match r.get::<_, u8>(6)? {
                    0 => Receipt::None,
                    1 => Receipt::Delivered,
                    _ => Receipt::Read,
                },
                edited: r.get(7)?,
                deleted: r.get(8)?,
                reactions: Vec::new(),
                changeable: false,
                quote: if r.get(9)? {
                    Some(Quote {
                        from_me: r.get(10)?,
                        author: r.get(11)?,
                        body: r.get::<_, Option<String>>(12)?.unwrap_or_default(),
                    })
                } else {
                    None
                },
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .and_then(|mut page| {
            for message in &mut page {
                message.attachments = crate::attachment::of_message(db, message.id)?;
                message.reactions = updates::reactions(db, message.id)?;
                message.changeable = message.outgoing
                    && !message.deleted
                    && message.status == MessageStatus::Done
                    && updates::recent(message.sent_at_ms);
            }
            Ok(page)
        })
}

/// A message that arrived from someone else, for a notification.
#[derive(uniffi::Record, Debug, PartialEq)]
pub struct Arrival {
    pub message: i64,
    pub conversation: i64,
    /// The chat's name, when known.
    pub conversation_title: Option<String>,
    /// The sender's name in a group chat.
    pub sender: Option<String>,
    pub is_group: bool,
    /// Empty for a message with only attachments.
    pub body: String,
}

/// Messages from others stored after `after` (a message id), oldest first.
pub fn arrivals(db: &Connection, after: i64) -> rusqlite::Result<Vec<Arrival>> {
    let mut query = db.prepare(
        "SELECT m.id, t.id, coalesce(t.title, r.name, r.e164), t.group_id IS NOT NULL,
                CASE WHEN t.group_id IS NULL THEN NULL ELSE coalesce(a.name, a.e164) END, m.body
         FROM message m JOIN thread t ON t.id = m.thread
         LEFT JOIN recipient r ON r.service_id = t.service_id
         LEFT JOIN recipient a ON a.service_id = m.author
         WHERE m.id > ?1 AND m.author != '' ORDER BY m.id",
    )?;
    query
        .query_map([after], |r| {
            Ok(Arrival {
                message: r.get(0)?,
                conversation: r.get(1)?,
                conversation_title: r.get(2)?,
                is_group: r.get(3)?,
                sender: r.get(4)?,
                body: r.get(5)?,
            })
        })?
        .collect()
}

pub fn newest_message(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row("SELECT coalesce(max(id), 0) FROM message", [], |r| r.get(0))
}

/// Unread messages in all chats, for the Dock badge.
pub fn unread_total(db: &Connection) -> rusqlite::Result<u32> {
    db.query_row("SELECT coalesce(sum(unread), 0) FROM thread", [], |r| r.get(0))
}

/// Marks a chat read and queues read receipts for the messages that were unread.
pub fn mark_read(db: &Connection, thread: i64) -> rusqlite::Result<bool> {
    db.execute(
        "INSERT OR IGNORE INTO receipt_out
         SELECT author, sent_at, 2 FROM message WHERE thread = ?1 AND author != '' AND NOT deleted
         ORDER BY sent_at DESC LIMIT (SELECT unread FROM thread WHERE id = ?1)",
        [thread],
    )?;
    Ok(db.execute("UPDATE thread SET unread = 0 WHERE id = ?1 AND unread > 0", [thread])? == 1)
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) use super::unpad;
    use std::time::SystemTime;

    use libsignal_protocol::{
        CiphertextMessage, GenericSignedPreKey as _, InMemSignalProtocolStore, KeyPair, PreKeyBundle,
        SenderCertificate, ServerCertificate, message_encrypt, process_prekey_bundle, sealed_sender_encrypt,
    };

    use super::*;
    use crate::proto::service::{GroupContextV2, SyncMessage, data_message, sync_message};
    use crate::{account, db, provisioning::LinkKeys};

    /// What a test expects most: the envelope was processed, without a database error.
    fn process(
        db: &Connection,
        account: &Account,
        envelope: &[u8],
        server_time: Timestamp,
        roots: &[PublicKey],
    ) -> bool {
        super::process(db, account, envelope, server_time, roots).unwrap()
    }

    const OURS: &str = "00000000-0000-4000-8000-0000000000aa";
    const ALICE: &str = "00000000-0000-4000-8000-0000000000a1";
    const BOB: &str = "00000000-0000-4000-8000-0000000000b0";

    struct Us {
        _dir: tempfile::TempDir,
        db: Connection,
        account: Account,
        identity: IdentityKeyPair,
        keys: LinkKeys,
    }

    fn us() -> Us {
        let dir = tempfile::tempdir().unwrap();
        let mut db = db::open_core(&dir.path().join("core.sqlite"), &[4; db::KEY_SPEC_LEN]).unwrap();
        let identity = IdentityKeyPair::generate(&mut OsRng.unwrap_err());
        let keys = LinkKeys::generate(&identity);
        let mut account = account::tests::account(keys.registration_id);
        account.aci = OURS.into();
        account.aci_identity = identity.serialize().into_vec();
        account::save(&mut db, &account, &keys, None).unwrap();
        Us {
            _dir: dir,
            db,
            account,
            identity,
            keys,
        }
    }

    /// Someone (`name`, device 1, with `identity`) who fetched our link-time bundle.
    async fn sender(us: &Us, name: &str, identity: IdentityKeyPair) -> InMemSignalProtocolStore {
        let mut store = InMemSignalProtocolStore::new(identity, 9).unwrap();
        let bundle = PreKeyBundle::new(
            us.keys.registration_id,
            DeviceId::new(2).unwrap(),
            None,
            us.keys.signed.id().unwrap(),
            us.keys.signed.public_key().unwrap(),
            us.keys.signed.signature().unwrap(),
            us.keys.last_resort.id().unwrap(),
            us.keys.last_resort.public_key().unwrap(),
            us.keys.last_resort.signature().unwrap(),
            *us.identity.identity_key(),
        )
        .unwrap();
        let (to, from) = (address(OURS, 2), address(name, 1));
        process_prekey_bundle(
            &to,
            &from,
            &mut store.session_store,
            &mut store.identity_store,
            &bundle,
            SystemTime::now(),
            &mut OsRng.unwrap_err(),
        )
        .await
        .unwrap();
        store
    }

    fn address(name: &str, device: u8) -> ProtocolAddress {
        ProtocolAddress::new(name.into(), DeviceId::new(device).unwrap())
    }

    fn padded(content: &Content) -> Vec<u8> {
        let mut bytes = content.encode_to_vec();
        bytes.push(0x80);
        bytes.resize(bytes.len().div_ceil(160) * 160, 0);
        bytes
    }

    fn text(body: &str, sent_at: u64) -> DataMessage {
        DataMessage {
            body: Some(body.into()),
            timestamp: Some(sent_at),
            ..Default::default()
        }
    }

    async fn session_envelope(store: &mut InMemSignalProtocolStore, from: &str, content: &Content) -> Vec<u8> {
        let message = message_encrypt(
            &padded(content),
            &address(OURS, 2),
            &address(from, 1),
            &mut store.session_store,
            &mut store.identity_store,
            SystemTime::now(),
            &mut OsRng.unwrap_err(),
        )
        .await
        .unwrap();
        let kind = match message {
            CiphertextMessage::PreKeySignalMessage(_) => envelope::Type::PrekeyBundle,
            _ => envelope::Type::Ciphertext,
        };
        Envelope {
            r#type: Some(kind as i32),
            source_service_id: Some(from.into()),
            source_device: Some(1),
            destination_service_id: Some(OURS.into()),
            timestamp: Some(1),
            content: Some(message.serialize().to_vec()),
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn time() -> Timestamp {
        Timestamp::from_epoch_millis(1_800_000_000_000)
    }

    #[tokio::test]
    async fn message_from_a_contact_starts_a_conversation() {
        let us = us();
        let mut alice = sender(&us, ALICE, IdentityKeyPair::generate(&mut OsRng.unwrap_err())).await;
        let content = Content {
            data_message: Some(text("hi", 1_700_000_000_000)),
            ..Default::default()
        };
        let envelope = session_envelope(&mut alice, ALICE, &content).await;

        assert!(process(&us.db, &us.account, &envelope, time(), &trust_roots()));
        let expected = Conversation {
            id: 1,
            title: None,
            is_group: false,
            snippet: "hi".into(),
            timestamp_ms: 1_700_000_000_000,
            unread: 1,
            accepted: false,
        };
        assert_eq!(conversations(&us.db).unwrap(), vec![expected]);
        // Delivered twice: stored once.
        assert!(!process(&us.db, &us.account, &envelope, time(), &trust_roots()));
        assert_eq!(conversations(&us.db).unwrap()[0].unread, 1);
    }

    #[tokio::test]
    async fn a_database_error_leaves_the_envelope_unacknowledged() {
        let us = us();
        let mut alice = sender(&us, ALICE, IdentityKeyPair::generate(&mut OsRng.unwrap_err())).await;
        let content = Content {
            data_message: Some(text("hi", 1_700_000_000_000)),
            ..Default::default()
        };
        let envelope = session_envelope(&mut alice, ALICE, &content).await;
        us.db.pragma_update(None, "query_only", true).unwrap();
        assert!(matches!(
            super::process(&us.db, &us.account, &envelope, time(), &trust_roots()),
            Err(CoreError::Database(_))
        ));
        // Delivered again once the database works: stored then.
        us.db.pragma_update(None, "query_only", false).unwrap();
        assert!(process(&us.db, &us.account, &envelope, time(), &trust_roots()));
    }

    #[tokio::test]
    async fn sealed_group_message_checks_the_trust_root() {
        let us = us();
        let mut rng = OsRng.unwrap_err();
        let alice_identity = IdentityKeyPair::generate(&mut rng);
        let mut alice = sender(&us, ALICE, alice_identity).await;
        let (root, server) = (KeyPair::generate(&mut rng), KeyPair::generate(&mut rng));
        let server_cert = ServerCertificate::new(1, server.public_key, &root.private_key, &mut rng).unwrap();
        let certificate = SenderCertificate::new(
            ALICE.into(),
            Some("+4915112345678".into()),
            *alice_identity.public_key(),
            DeviceId::new(1).unwrap(),
            Timestamp::from_epoch_millis(u64::MAX / 2),
            server_cert,
            &server.private_key,
            &mut rng,
        )
        .unwrap();
        let mut message = text("in the group", 1_700_000_000_001);
        message.group_v2 = Some(GroupContextV2 {
            master_key: Some(vec![7; 32]),
            revision: Some(1),
            group_change: None,
        });
        let sealed = sealed_sender_encrypt(
            &address(OURS, 2),
            &certificate,
            &padded(&Content {
                data_message: Some(message),
                ..Default::default()
            }),
            &mut alice.session_store,
            &mut alice.identity_store,
            SystemTime::now(),
            &mut rng,
        )
        .await
        .unwrap();
        let envelope = Envelope {
            r#type: Some(envelope::Type::UnidentifiedSender as i32),
            destination_service_id: Some(OURS.into()),
            content: Some(sealed),
            ..Default::default()
        }
        .encode_to_vec();

        // Not signed by Signal's roots: dropped.
        assert!(!process(&us.db, &us.account, &envelope, time(), &trust_roots()));
        assert!(process(&us.db, &us.account, &envelope, time(), &[root.public_key]));
        let list = conversations(&us.db).unwrap();
        assert_eq!(
            (list.len(), list[0].is_group, list[0].snippet.as_str()),
            (1, true, "in the group")
        );
        // The certificate's number names the sender for later.
        let e164: String = us.db.query_row("SELECT e164 FROM recipient", [], |r| r.get(0)).unwrap();
        assert_eq!(e164, "+4915112345678");
        let shown = messages(&us.db, list[0].id, None, 10).unwrap();
        assert_eq!(
            shown[0].author.as_deref(),
            Some("+4915112345678"),
            "group messages name their sender"
        );

        // The group's state is now known to be missing; once fetched, the chat has its name.
        let thread = list[0].id;
        assert_eq!(crate::groups::stale(&us.db).unwrap(), vec![(thread, vec![7; 32])]);
        let state = crate::groups::GroupState {
            title: Some("Climbing".into()),
            members: vec![ALICE.into(), OURS.into()],
            profile_keys: vec![(ALICE.into(), [5; 32])],
            revision: 1,
        };
        crate::groups::save_state(&us.db, thread, &state).unwrap();
        assert!(crate::groups::stale(&us.db).unwrap().is_empty());
        assert_eq!(conversations(&us.db).unwrap()[0].title.as_deref(), Some("Climbing"));

        // Someone who isn't a member at the known revision can't post into the group.
        let group = |revision| Chat::Group {
            id: GroupSecretParams::derive_from_master_key(GroupMasterKey::new([7; 32])).get_group_identifier(),
            master_key: [7; 32],
            revision,
        };
        assert!(may_post(&us.db, Some(&group(1)), ALICE).unwrap());
        assert!(!may_post(&us.db, Some(&group(1)), BOB).unwrap());
        assert!(
            may_post(&us.db, Some(&group(2)), BOB).unwrap(),
            "a newer revision may have added them"
        );
    }

    #[tokio::test]
    async fn chat_pages_and_reading() {
        let us = us();
        let mut alice = sender(&us, ALICE, IdentityKeyPair::generate(&mut OsRng.unwrap_err())).await;
        for (i, body) in ["one", "two", "three"].into_iter().enumerate() {
            let content = Content {
                data_message: Some(text(body, 1_700_000_000_000 + i as u64)),
                ..Default::default()
            };
            assert!(process(
                &us.db,
                &us.account,
                &session_envelope(&mut alice, ALICE, &content).await,
                time(),
                &trust_roots()
            ));
        }
        let thread = conversations(&us.db).unwrap()[0].id;
        let first = messages(&us.db, thread, None, 2).unwrap();
        assert_eq!(
            first.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
            ["three", "two"]
        );
        assert!(
            first.iter().all(|m| !m.outgoing && m.author.is_none()),
            "no author line in a one-to-one chat"
        );
        let older = messages(&us.db, thread, Some(first[1].id), 2).unwrap();
        assert_eq!(older.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), ["one"]);

        assert_eq!(conversations(&us.db).unwrap()[0].unread, 3);
        assert!(mark_read(&us.db, thread).unwrap());
        assert_eq!(conversations(&us.db).unwrap()[0].unread, 0);
        assert!(!mark_read(&us.db, thread).unwrap(), "nothing changed the second time");
    }

    #[tokio::test]
    async fn attachments_arrive_with_their_message_and_open_from_disk() {
        use crate::attachment;
        use crate::proto::service::AttachmentPointer;

        let us = us();
        let mut alice = sender(&us, ALICE, IdentityKeyPair::generate(&mut OsRng.unwrap_err())).await;
        let key = [8u8; 64];
        let (file, digest) = attachment::tests::encrypt(&key, b"\x89PNG...");
        let mut message = text("", 1_700_000_000_005);
        message.attachments = vec![AttachmentPointer {
            cdn_number: Some(3),
            cdn_key: Some("abc123".into()),
            key: Some(key.to_vec()),
            digest: Some(digest.clone()),
            size: Some(7),
            content_type: Some("image/png".into()),
            width: Some(640),
            height: Some(480),
            ..Default::default()
        }];
        let content = Content {
            data_message: Some(message),
            ..Default::default()
        };
        assert!(process(
            &us.db,
            &us.account,
            &session_envelope(&mut alice, ALICE, &content).await,
            time(),
            &trust_roots()
        ));

        let thread = conversations(&us.db).unwrap()[0].id;
        let shown = &messages(&us.db, thread, None, 1).unwrap()[0];
        let attachment = &shown.attachments[0];
        assert_eq!(
            (
                attachment.content_type.as_str(),
                attachment.width,
                attachment.downloaded
            ),
            ("image/png", 640, false)
        );

        // What `Core::download` does once the CDN answered, and `Core::attachment_data` after.
        let (_, path, key, stored_digest, size) = attachment::source(&us.db, attachment.id).unwrap().unwrap();
        assert_eq!((path.as_str(), stored_digest), ("/attachments/abc123", digest.clone()));
        assert!(attachment::decrypt(&key, Some(&digest), &file, size).is_some());
        attachment::store_file(us._dir.path(), attachment.id, &file).unwrap();
        attachment::mark_downloaded(&us.db, attachment.id).unwrap();
        let on_disk = attachment::read_file(us._dir.path(), attachment.id).unwrap();
        assert_eq!(on_disk, file, "kept encrypted");
        assert_eq!(
            attachment::decrypt(&key, None, &on_disk, size).as_deref(),
            Some(&b"\x89PNG..."[..])
        );
        assert!(messages(&us.db, thread, None, 1).unwrap()[0].attachments[0].downloaded);
    }

    #[tokio::test]
    async fn arrivals_are_others_messages_after_a_point() {
        let us = us();
        let start = newest_message(&us.db).unwrap();
        let mut alice = sender(&us, ALICE, IdentityKeyPair::generate(&mut OsRng.unwrap_err())).await;
        let content = Content {
            data_message: Some(text("ping", 1_700_000_000_010)),
            ..Default::default()
        };
        process(
            &us.db,
            &us.account,
            &session_envelope(&mut alice, ALICE, &content).await,
            time(),
            &trust_roots(),
        );
        let arrived = arrivals(&us.db, start).unwrap();
        assert_eq!(
            (arrived.len(), arrived[0].body.as_str(), arrived[0].is_group),
            (1, "ping", false)
        );
        assert!(
            arrivals(&us.db, arrived[0].message).unwrap().is_empty(),
            "each arrival once"
        );
        assert_eq!(unread_total(&us.db).unwrap(), 1);
    }

    #[test]
    fn a_new_profile_key_means_the_name_is_fetched_again() {
        let us = us();
        remember(&us.db, ALICE, None, Some(&[1; 32])).unwrap();
        crate::profile::save(&us.db, ALICE, "Alice").unwrap();
        remember(&us.db, ALICE, None, Some(&[1; 32])).unwrap();
        assert!(
            crate::profile::missing(&us.db).unwrap().is_empty(),
            "same key keeps the name"
        );
        remember(&us.db, ALICE, None, Some(&[2; 32])).unwrap();
        assert_eq!(
            crate::profile::missing(&us.db).unwrap(),
            vec![(ALICE.to_owned(), [2; 32])]
        );
    }

    #[tokio::test]
    async fn message_sent_from_the_phone_is_ours_and_read() {
        let us = us();
        // The phone is this account's device 1, with the same identity.
        let mut phone = sender(&us, OURS, us.identity).await;
        let sent = sync_message::Sent {
            destination_service_id: Some(BOB.into()),
            timestamp: Some(1_700_000_000_002),
            message: Some(text("see you", 1_700_000_000_002)),
            ..Default::default()
        };
        let content = Content {
            sync_message: Some(SyncMessage {
                sent: Some(sent),
                ..Default::default()
            }),
            ..Default::default()
        };
        let envelope = session_envelope(&mut phone, OURS, &content).await;

        assert!(process(&us.db, &us.account, &envelope, time(), &trust_roots()));
        let list = conversations(&us.db).unwrap();
        assert_eq!(
            (list[0].snippet.as_str(), list[0].unread, list[0].accepted),
            ("see you", 0, true)
        );
        let thread: String = us
            .db
            .query_row("SELECT service_id FROM thread", [], |r| r.get(0))
            .unwrap();
        assert_eq!(thread, BOB);
    }

    #[tokio::test]
    async fn a_delete_from_the_author_reaches_the_stored_message() {
        let us = us();
        let mut alice = sender(&us, ALICE, IdentityKeyPair::generate(&mut OsRng.unwrap_err())).await;
        for message in [
            text("oops", 1_700_000_000_000),
            DataMessage {
                delete: Some(data_message::Delete {
                    target_sent_timestamp: Some(1_700_000_000_000),
                }),
                timestamp: Some(1_700_000_000_001),
                ..Default::default()
            },
        ] {
            let content = Content {
                data_message: Some(message),
                ..Default::default()
            };
            let envelope = session_envelope(&mut alice, ALICE, &content).await;
            assert!(process(&us.db, &us.account, &envelope, time(), &trust_roots()));
        }
        let shown = messages(&us.db, 1, None, 10).unwrap();
        assert_eq!((shown.len(), shown[0].body.as_str(), shown[0].deleted), (1, "", true));
    }

    #[tokio::test]
    async fn arrivals_queue_delivery_receipts_and_reading_queues_read_ones() {
        let us = us();
        let mut alice = sender(&us, ALICE, IdentityKeyPair::generate(&mut OsRng.unwrap_err())).await;
        for sent_at in [1_700_000_000_000, 1_700_000_000_001] {
            let content = Content {
                data_message: Some(text("hi", sent_at)),
                ..Default::default()
            };
            let envelope = session_envelope(&mut alice, ALICE, &content).await;
            assert!(process(&us.db, &us.account, &envelope, time(), &trust_roots()));
        }
        let times = vec![1_700_000_000_000, 1_700_000_000_001];
        let pending = crate::send::pending_receipts(&us.db).unwrap();
        assert_eq!(pending, vec![(ALICE.to_owned(), 1, times.clone())]);
        crate::send::clear_receipts(&us.db, ALICE, 1, &times).unwrap();

        assert!(mark_read(&us.db, 1).unwrap());
        assert!(!mark_read(&us.db, 1).unwrap());
        let pending = crate::send::pending_receipts(&us.db).unwrap();
        assert_eq!(pending, vec![(ALICE.to_owned(), 2, times)]);
    }
}
