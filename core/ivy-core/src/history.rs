//! Message history from the phone at linking ("link and sync"). When this device offers the
//! capability, the phone uploads a backup to the transit CDN, encrypted with a key it put in the
//! provisioning message; this device downloads it, checks its MAC with libsignal's reader and stores
//! what it can show: contacts' names and profile keys, groups, and the messages of each chat.

use std::collections::HashMap;

use libsignal_account_keys::BackupKey;
use libsignal_core::Aci;
use libsignal_message_backup::frame::{CursorFactory, FramesReader, VerifyHmac as _};
use libsignal_message_backup::key::MessageBackupKey;
use libsignal_message_backup::parse::VarintDelimitedReader;
use prost::Message as _;
use rusqlite::{Connection, params};

use crate::CoreError;
use crate::proto::backup as proto;

/// The largest archive accepted.
// shortcut: the archive is held in memory while importing; stream it from a file if real histories exceed this.
pub const MAX_ARCHIVE: usize = 512 * 1024 * 1024;

/// The key the archive is encrypted with: from the provisioning message's ephemeral backup key and
/// this account's ACI, as in the Swift app.
pub fn key(ephemeral: &[u8], aci: &str) -> Option<MessageBackupKey> {
    let backup_key: BackupKey = BackupKey(ephemeral.try_into().ok()?);
    let aci = Aci::parse_from_service_id_string(aci)?;
    Some(MessageBackupKey::derive(
        &backup_key,
        &backup_key.derive_backup_id(&aci),
        None,
    ))
}

/// The archive's frames once its MAC checks out, after its BackupInfo.
pub fn frames(key: &MessageBackupKey, archive: &[u8]) -> Result<Vec<proto::Frame>, CoreError> {
    let bad = |e: String| CoreError::Network(format!("history: {e}"));
    // libsignal's reader is async, but over bytes in memory it never waits.
    futures_util::FutureExt::now_or_never(async {
        let reader = FramesReader::new(key, CursorFactory::new(archive))
            .await
            .map_err(|e| bad(e.to_string()))?;
        let mut reader = VarintDelimitedReader::new(reader);
        let info = reader
            .read_next()
            .await
            .map_err(|e| bad(e.to_string()))?
            .ok_or_else(|| bad("empty".into()))?;
        proto::BackupInfo::decode(&info[..]).map_err(|e| bad(e.to_string()))?;
        let mut frames = Vec::new();
        while let Some(bytes) = reader.read_next().await.map_err(|e| bad(e.to_string()))? {
            frames.push(proto::Frame::decode(&bytes[..]).map_err(|e| bad(e.to_string()))?);
        }
        reader
            .into_inner()
            .verify_hmac()
            .await
            .map_err(|e| bad(e.to_string()))?;
        Ok(frames)
    })
    .expect("reading from memory never waits")
}

enum Who {
    Me,
    Person(String),
    Group(i64),
}

fn aci(bytes: &[u8]) -> Option<String> {
    Some(Aci::from_uuid_bytes(bytes.try_into().ok()?).service_id_string())
}

/// Stores the archive's chats and messages beside what is already here; how many messages were added.
pub fn import(db: &Connection, frames: &[proto::Frame]) -> rusqlite::Result<u32> {
    use proto::chat_item::{DirectionalDetails, Item as ChatItemKind};
    use proto::frame::Item;
    use proto::recipient::Destination;
    use proto::send_status::DeliveryStatus;

    let tx = db.unchecked_transaction()?;
    let mut who = HashMap::new();
    let mut chats = HashMap::new();
    let mut added = 0;
    for frame in frames {
        match &frame.item {
            Some(Item::Recipient(r)) => {
                let person = match &r.destination {
                    Some(Destination::Self_(_)) => Some(Who::Me),
                    Some(Destination::Contact(c)) => c
                        .aci
                        .as_deref()
                        .and_then(aci)
                        .map(|id| {
                            let name = [c.profile_given_name(), c.profile_family_name()].join(" ");
                            let name = crate::profile::clean_text(name.trim());
                            // What this device already learned from messages wins over the snapshot.
                            tx.execute(
                                "INSERT INTO recipient (service_id, e164, profile_key, name) VALUES (?1, ?2, ?3, ?4)
                             ON CONFLICT (service_id) DO UPDATE SET e164 = coalesce(recipient.e164, excluded.e164),
                                 profile_key = coalesce(recipient.profile_key, excluded.profile_key),
                                 name = coalesce(recipient.name, excluded.name)",
                                params![
                                    id,
                                    c.e164.map(|n| format!("+{n}")),
                                    c.profile_key.as_deref().filter(|k| k.len() == 32),
                                    name.filter(|n| !n.is_empty()),
                                ],
                            )
                            .map(|_| Who::Person(id))
                        })
                        .transpose()?,
                    Some(Destination::Group(g)) => group(&tx, g)?.map(Who::Group),
                    _ => None,
                };
                if let Some(person) = person {
                    who.insert(r.id, person);
                }
            }
            Some(Item::Chat(c)) => {
                let thread = match who.get(&c.recipient_id) {
                    Some(Who::Person(id)) => {
                        tx.execute("INSERT OR IGNORE INTO thread (service_id) VALUES (?1)", [id])?;
                        tx.query_row("SELECT id FROM thread WHERE service_id = ?1", [id], |r| r.get(0))?
                    }
                    Some(Who::Group(thread)) => *thread,
                    _ => continue,
                };
                chats.insert(c.id, thread);
            }
            Some(Item::ChatItem(item)) => {
                let Some(&thread) = chats.get(&item.chat_id) else {
                    continue;
                };
                let author = |id: u64| match who.get(&id) {
                    Some(Who::Me) => Some(String::new()),
                    Some(Who::Person(aci)) => Some(aci.clone()),
                    _ => None,
                };
                let Some(from) = author(item.author_id) else { continue };
                let (message, deleted) = match &item.item {
                    Some(ChatItemKind::StandardMessage(m)) => (Some(m), false),
                    Some(ChatItemKind::RemoteDeletedMessage(_)) => (None, true),
                    _ => continue,
                };
                let (received, unread, receipt) = match &item.directional_details {
                    Some(DirectionalDetails::Incoming(d)) => (d.date_received, !d.read, 0),
                    Some(DirectionalDetails::Outgoing(d)) => {
                        // The least any recipient got: read only when everyone read it.
                        let receipt = d
                            .send_status
                            .iter()
                            .filter_map(|s| match s.delivery_status {
                                Some(DeliveryStatus::Skipped(_)) => None,
                                Some(DeliveryStatus::Read(_) | DeliveryStatus::Viewed(_)) => Some(2),
                                Some(DeliveryStatus::Delivered(_)) => Some(1),
                                _ => Some(0),
                            })
                            .min()
                            .unwrap_or(0);
                        (d.date_received.max(item.date_sent), false, receipt)
                    }
                    _ => continue,
                };
                let body = message
                    .and_then(|m| m.text.as_ref())
                    .map(|t| t.body.clone())
                    .unwrap_or_default();
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO message (thread, author, sent_at, received_at, body, receipt, edited, deleted)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        thread,
                        from,
                        item.date_sent as i64,
                        received as i64,
                        body,
                        receipt,
                        !item.revisions.is_empty(),
                        deleted
                    ],
                )? == 1;
                if !inserted {
                    continue;
                }
                added += 1;
                let id = tx.last_insert_rowid();
                if let Some(m) = message {
                    if let Some(quote) = m.quote.as_ref()
                        && let (Some(quoted_author), Some(sent_at)) =
                            (author(quote.author_id), quote.target_sent_timestamp)
                    {
                        tx.execute(
                            "UPDATE message SET quote_author = ?2, quote_sent_at = ?3, quote_text = ?4 WHERE id = ?1",
                            params![
                                id,
                                quoted_author,
                                sent_at as i64,
                                quote.text.as_ref().map(|t| t.body.clone()).unwrap_or_default()
                            ],
                        )?;
                    }
                    for reaction in &m.reactions {
                        if let Some(reactor) = author(reaction.author_id) {
                            tx.execute(
                                "INSERT OR REPLACE INTO reaction VALUES (?1, ?2, ?3)",
                                params![id, reactor, reaction.emoji],
                            )?;
                        }
                    }
                }
                tx.execute(
                    "UPDATE thread SET last_at = max(last_at, ?2), unread = unread + ?3 WHERE id = ?1",
                    params![thread, item.date_sent as i64, unread],
                )?;
            }
            _ => {}
        }
    }
    tx.commit()?;
    Ok(added)
}

/// A group's chat with its name and members from the snapshot, until the group server says more.
fn group(db: &Connection, g: &proto::Group) -> rusqlite::Result<Option<i64>> {
    use proto::group::group_attribute_blob::Content;
    let Some(params) = crate::groups::secret_params(&g.master_key) else {
        return Ok(None);
    };
    let id = params.get_group_identifier();
    db.execute(
        "INSERT OR IGNORE INTO thread (group_id, master_key) VALUES (?1, ?2)",
        params![id.as_slice(), g.master_key],
    )?;
    let thread: i64 = db.query_row("SELECT id FROM thread WHERE group_id = ?1", [id.as_slice()], |r| {
        r.get(0)
    })?;
    if let Some(snapshot) = g.snapshot.as_ref() {
        let title = match snapshot.title.as_ref().and_then(|t| t.content.as_ref()) {
            Some(Content::Title(title)) => crate::profile::clean_text(title).filter(|t| !t.is_empty()),
            _ => None,
        };
        let state = crate::groups::GroupState {
            title,
            members: snapshot.members.iter().filter_map(|m| aci(&m.user_id)).collect(),
            profile_keys: Vec::new(),
            revision: snapshot.version,
        };
        crate::groups::save_state(db, thread, &state)?;
    }
    Ok(Some(thread))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use signal_crypto::CryptographicMac;

    use super::*;
    use crate::db;

    const OURS: &str = "00000000-0000-4000-8000-0000000000aa";
    const ALICE: &str = "00000000-0000-4000-8000-0000000000a1";

    fn uuid(aci: &str) -> Vec<u8> {
        Aci::parse_from_service_id_string(aci).unwrap().service_id_binary()
    }

    /// An archive as the phone writes it: varint-delimited frames, gzipped, AES-CBC with the IV in
    /// front, and an HMAC over all of it.
    fn archive(key: &MessageBackupKey, frames: &[proto::Frame]) -> Vec<u8> {
        let mut plain = proto::BackupInfo {
            version: 1,
            ..Default::default()
        }
        .encode_length_delimited_to_vec();
        for frame in frames {
            plain.extend(frame.encode_length_delimited_to_vec());
        }
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&plain).unwrap();
        let iv = [7u8; 16];
        let mut file = iv.to_vec();
        file.extend(signal_crypto::aes_256_cbc_encrypt(&gzip.finish().unwrap(), &key.aes_key, &iv).unwrap());
        let mac = CryptographicMac::new("HmacSha256", &key.hmac_key)
            .unwrap()
            .update_and_get(&file)
            .finalize();
        file.extend(mac);
        file
    }

    fn frame(item: proto::frame::Item) -> proto::Frame {
        proto::Frame { item: Some(item) }
    }

    fn history() -> Vec<proto::Frame> {
        use proto::chat_item::{DirectionalDetails, IncomingMessageDetails, Item, OutgoingMessageDetails};
        use proto::frame::Item as F;
        use proto::recipient::Destination;
        let text = |body: &str| proto::Text {
            body: body.into(),
            ..Default::default()
        };
        vec![
            frame(F::Recipient(proto::Recipient {
                id: 1,
                destination: Some(Destination::Self_(Default::default())),
            })),
            frame(F::Recipient(proto::Recipient {
                id: 2,
                destination: Some(Destination::Contact(proto::Contact {
                    aci: Some(uuid(ALICE)),
                    profile_given_name: Some("Alice".into()),
                    profile_key: Some(vec![3; 32]),
                    ..Default::default()
                })),
            })),
            frame(F::Chat(proto::Chat {
                id: 1,
                recipient_id: 2,
                ..Default::default()
            })),
            frame(F::ChatItem(proto::ChatItem {
                chat_id: 1,
                author_id: 2,
                date_sent: 10,
                directional_details: Some(DirectionalDetails::Incoming(IncomingMessageDetails {
                    date_received: 11,
                    read: false,
                    ..Default::default()
                })),
                item: Some(Item::StandardMessage(proto::StandardMessage {
                    text: Some(text("lunch?")),
                    ..Default::default()
                })),
                ..Default::default()
            })),
            frame(F::ChatItem(proto::ChatItem {
                chat_id: 1,
                author_id: 1,
                date_sent: 20,
                directional_details: Some(DirectionalDetails::Outgoing(OutgoingMessageDetails::default())),
                item: Some(Item::StandardMessage(proto::StandardMessage {
                    text: Some(text("yes")),
                    reactions: vec![proto::Reaction {
                        emoji: "👍".into(),
                        author_id: 2,
                        ..Default::default()
                    }],
                    quote: Some(proto::Quote {
                        target_sent_timestamp: Some(10),
                        author_id: 2,
                        text: Some(text("lunch?")),
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
                ..Default::default()
            })),
        ]
    }

    #[test]
    fn the_phones_history_arrives_with_names_reactions_and_quotes() {
        let dir = tempfile::tempdir().unwrap();
        let db = db::open_core(&dir.path().join("core.sqlite"), &[4; db::KEY_SPEC_LEN]).unwrap();
        let key = key(&[9; 32], OURS).unwrap();
        let frames = frames(&key, &archive(&key, &history())).unwrap();

        assert_eq!(import(&db, &frames).unwrap(), 2);
        assert_eq!(import(&db, &frames).unwrap(), 0, "imported once");
        let list = crate::receive::conversations(&db).unwrap();
        assert_eq!(
            (list[0].title.as_deref(), list[0].snippet.as_str(), list[0].unread),
            (Some("Alice"), "yes", 1)
        );
        let shown = crate::receive::messages(&db, 1, None, 10).unwrap();
        assert_eq!((shown[0].outgoing, shown[0].reactions.len()), (true, 1));
        assert_eq!(shown[0].quote.as_ref().map(|q| q.body.as_str()), Some("lunch?"));
        assert!(
            crate::send::access_key(&db, ALICE).unwrap().is_some(),
            "profile key kept"
        );
    }

    #[test]
    fn an_archive_for_another_key_is_refused() {
        let theirs = key(&[1; 32], OURS).unwrap();
        let ours = key(&[2; 32], OURS).unwrap();
        assert!(frames(&ours, &archive(&theirs, &history())).is_err());
    }
}
