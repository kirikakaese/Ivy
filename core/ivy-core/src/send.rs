//! Sending: encrypting a message for every device of the recipient, and a transcript for this
//! account's other devices. Sealed sender whenever the recipient's profile key is known, as in the
//! Swift app; identified otherwise.

use std::time::SystemTime;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use libsignal_core::{DeviceId, ServiceId};
use libsignal_protocol::{
    CiphertextMessage, IdentityKey, IdentityKeyStore as _, PreKeyBundle, ProtocolAddress, PublicKey, SenderCertificate,
    SessionRecord, SignalProtocolError, kem, message_encrypt, process_prekey_bundle, sealed_sender_encrypt,
};
use prost::Message as _;
use rand::{TryRngCore as _, rngs::OsRng};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Deserialize;

use crate::CoreError;
use crate::account::Account;
use crate::proto::service::{Content, DataMessage, SyncMessage, sync_message};
use crate::store::{self, Store, now_ms};

/// Servers send base64 with or without padding.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub fn local_store<'a>(db: &'a Connection, account: &Account) -> Result<Store<'a>, CoreError> {
    let keys = libsignal_protocol::IdentityKeyPair::try_from(account.aci_identity.as_slice())
        .map_err(|_| CoreError::Database("account keys".into()))?;
    Ok(Store {
        db,
        identity: store::ACI,
        keys,
        registration_id: account.aci_registration_id,
    })
}

fn now<T>(future: impl Future<Output = T>) -> T {
    futures_util::FutureExt::now_or_never(future).expect("the stores never wait")
}

/// Content padded the way Signal pads it, to a multiple of 160 bytes.
pub fn padded(content: &Content) -> Vec<u8> {
    let mut bytes = content.encode_to_vec();
    bytes.push(0x80);
    bytes.resize(bytes.len().div_ceil(160) * 160, 0);
    bytes
}

/// `message` for the chat, as an edit of the own message sent at `edit_of` when given, and its
/// transcript. Reactions and deletes are data messages too.
pub fn wrap(
    account: &Account,
    target: &Target,
    mut message: DataMessage,
    edit_of: Option<u64>,
    timestamp: u64,
) -> (Vec<u8>, Vec<u8>) {
    let destination = match target {
        Target::Contact(name) => Some(name.clone()),
        Target::Group {
            master_key, revision, ..
        } => {
            message.group_v2 = Some(crate::proto::service::GroupContextV2 {
                master_key: Some(master_key.clone()),
                revision: Some(*revision),
                group_change: None,
            });
            None
        }
    };
    message.timestamp = Some(timestamp);
    message.profile_key = Some(account.profile_key.clone());
    let edit = edit_of.map(|target| crate::proto::service::EditMessage {
        target_sent_timestamp: Some(target),
        data_message: Some(message.clone()),
    });
    let content = Content {
        data_message: edit.is_none().then(|| message.clone()),
        edit_message: edit.clone(),
        ..Default::default()
    };
    let transcript = SyncMessage {
        sent: Some(sync_message::Sent {
            destination_service_id: destination,
            timestamp: Some(timestamp),
            message: edit.is_none().then_some(message),
            edit_message: edit,
            ..Default::default()
        }),
        ..Default::default()
    };
    (
        padded(&content),
        padded(&Content {
            sync_message: Some(transcript),
            ..Default::default()
        }),
    )
}

/// "Started" or "stopped" typing, naming the group in a group chat.
pub fn typing_contents(target: &Target, started: bool, timestamp: u64) -> Vec<u8> {
    use crate::proto::service::{TypingMessage, typing_message};
    let group_id = match target {
        Target::Contact(_) => None,
        Target::Group { master_key, .. } => {
            crate::groups::secret_params(master_key).map(|p| p.get_group_identifier().to_vec())
        }
    };
    let action = if started {
        typing_message::Action::Started
    } else {
        typing_message::Action::Stopped
    };
    padded(&Content {
        typing_message: Some(TypingMessage {
            timestamp: Some(timestamp),
            action: Some(action as i32),
            group_id,
        }),
        ..Default::default()
    })
}

/// Queued receipts, grouped by author and kind (1 delivered, 2 read).
pub fn pending_receipts(db: &Connection) -> rusqlite::Result<Vec<(String, u8, Vec<u64>)>> {
    let mut query = db.prepare("SELECT author, kind, sent_at FROM receipt_out ORDER BY author, kind, sent_at")?;
    let rows = query.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, u8>(1)?, r.get::<_, i64>(2)? as u64))
    })?;
    let mut grouped: Vec<(String, u8, Vec<u64>)> = Vec::new();
    for row in rows {
        let (author, kind, sent_at) = row?;
        match grouped.last_mut() {
            Some((a, k, times)) if *a == author && *k == kind => times.push(sent_at),
            _ => grouped.push((author, kind, vec![sent_at])),
        }
    }
    Ok(grouped)
}

pub fn clear_receipts(db: &Connection, author: &str, kind: u8, times: &[u64]) -> rusqlite::Result<()> {
    for &time in times {
        db.execute(
            "DELETE FROM receipt_out WHERE author = ?1 AND kind = ?2 AND sent_at = ?3",
            rusqlite::params![author, kind, time as i64],
        )?;
    }
    Ok(())
}

/// A receipt for `author`'s messages, and for read ones the sync telling this account's other devices.
pub fn receipt_contents(author: &str, kind: u8, times: &[u64]) -> (Vec<u8>, Option<Vec<u8>>) {
    use crate::proto::service::{ReceiptMessage, receipt_message};
    let kind_proto = if kind == 1 {
        receipt_message::Type::Delivery
    } else {
        receipt_message::Type::Read
    };
    let receipt = padded(&Content {
        receipt_message: Some(ReceiptMessage {
            r#type: Some(kind_proto as i32),
            timestamp: times.to_vec(),
        }),
        ..Default::default()
    });
    let sync = (kind == 2).then(|| {
        padded(&Content {
            sync_message: Some(SyncMessage {
                read: times
                    .iter()
                    .map(|&t| sync_message::Read {
                        sender_aci: Some(author.to_owned()),
                        timestamp: Some(t),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        })
    });
    (receipt, sync)
}

/// Who a chat's messages go to.
#[derive(Debug, PartialEq)]
pub enum Target {
    Contact(String),
    /// A group, with its members other than this account.
    Group {
        master_key: Vec<u8>,
        revision: u32,
        members: Vec<String>,
    },
}

/// A chat's recipients; None for a group whose members aren't known yet.
pub fn target(db: &Connection, thread: i64, own: &str) -> rusqlite::Result<Option<Target>> {
    let (contact, master_key, revision): (Option<String>, Option<Vec<u8>>, u32) = db.query_row(
        "SELECT service_id, master_key, fetched_revision FROM thread WHERE id = ?1",
        [thread],
        |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?.max(0) as u32)),
    )?;
    if let Some(contact) = contact {
        return Ok(Some(Target::Contact(contact)));
    }
    let Some(master_key) = master_key else { return Ok(None) };
    let mut query = db.prepare("SELECT service_id FROM group_member WHERE thread = ?1 AND service_id != ?2")?;
    let members = query
        .query_map(params![thread, own], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let known = db.query_row("SELECT count(*) FROM group_member WHERE thread = ?1", [thread], |r| {
        r.get::<_, i64>(0)
    })?;
    Ok((known > 0).then_some(Target::Group {
        master_key,
        revision,
        members,
    }))
}

/// Devices of `name` with a session, and their registration ids.
pub fn devices(db: &Connection, name: &str, skip: Option<DeviceId>) -> rusqlite::Result<Vec<(DeviceId, u32)>> {
    let mut query = db.prepare("SELECT device, record FROM session WHERE identity = ?1 AND address = ?2")?;
    let rows = query.query_map(params![store::ACI, name], |r| {
        Ok((r.get::<_, u32>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    Ok(rows
        .filter_map(Result::ok)
        .filter_map(|(device, record)| {
            let device = DeviceId::try_from(device).ok().filter(|d| Some(*d) != skip)?;
            let registration = SessionRecord::deserialize(&record)
                .ok()?
                .remote_registration_id()
                .ok()?;
            Some((device, registration))
        })
        .collect())
}

pub fn forget_devices(db: &Connection, name: &str, devices: &[DeviceId]) -> rusqlite::Result<()> {
    for device in devices {
        db.execute(
            "DELETE FROM session WHERE identity = ?1 AND address = ?2 AND device = ?3",
            params![store::ACI, name, u32::from(*device)],
        )?;
    }
    Ok(())
}

/// One encrypted copy per device: sealed with `certificate`, or plain for an identified send.
pub enum Encrypted {
    Sealed(Vec<(DeviceId, u32, Vec<u8>)>),
    Plain(Vec<(DeviceId, u32, CiphertextMessage)>),
}

pub fn encrypt(
    store: &Store,
    local: &ProtocolAddress,
    name: &str,
    devices: &[(DeviceId, u32)],
    plaintext: &[u8],
    certificate: Option<&SenderCertificate>,
) -> Result<Encrypted, SignalProtocolError> {
    let mut rng = OsRng.unwrap_err();
    let (mut sessions, mut identities) = (store.clone(), store.clone());
    let mut sealed = Vec::new();
    let mut plain = Vec::new();
    for &(device, registration) in devices {
        let to = ProtocolAddress::new(name.to_owned(), device);
        match certificate {
            Some(certificate) => {
                let bytes = now(sealed_sender_encrypt(
                    &to,
                    certificate,
                    plaintext,
                    &mut sessions,
                    &mut identities,
                    SystemTime::now(),
                    &mut rng,
                ))?;
                sealed.push((device, registration, bytes));
            }
            None => {
                let message = now(message_encrypt(
                    plaintext,
                    &to,
                    local,
                    &mut sessions,
                    &mut identities,
                    SystemTime::now(),
                    &mut rng,
                ))?;
                plain.push((device, registration, message));
            }
        }
    }
    Ok(if certificate.is_some() {
        Encrypted::Sealed(sealed)
    } else {
        Encrypted::Plain(plain)
    })
}

/// Starts sessions from fetched prekey bundles. A changed identity key is recorded and reported, so the
/// message fails now and can be sent again once the change has settled (as in the Swift app).
pub fn start_sessions(
    store: &Store,
    local: &ProtocolAddress,
    name: &str,
    identity: &IdentityKey,
    bundles: &[(DeviceId, PreKeyBundle)],
) -> Result<(), CoreError> {
    let mut rng = OsRng.unwrap_err();
    let (mut sessions, mut identities) = (store.clone(), store.clone());
    for (device, bundle) in bundles {
        let to = ProtocolAddress::new(name.to_owned(), *device);
        match now(process_prekey_bundle(
            &to,
            local,
            &mut sessions,
            &mut identities,
            bundle,
            SystemTime::now(),
            &mut rng,
        )) {
            Ok(()) => {}
            Err(SignalProtocolError::UntrustedIdentity(_)) => {
                now(identities.save_identity(&to, identity)).map_err(|e| CoreError::Database(e.to_string()))?;
                return Err(CoreError::IdentityChanged);
            }
            Err(e) => return Err(CoreError::Network(format!("prekey bundle: {e}"))),
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreKeyResponse {
    identity_key: String,
    devices: Vec<DeviceEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceEntry {
    device_id: u32,
    registration_id: u32,
    signed_pre_key: Key,
    #[serde(default)]
    pre_key: Option<Key>,
    pq_pre_key: Key,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Key {
    key_id: u32,
    public_key: String,
    #[serde(default)]
    signature: Option<String>,
}

/// The identity key and per-device bundles of a `GET /v2/keys` answer; `skip` leaves out this device.
pub fn bundles(body: &[u8], skip: Option<DeviceId>) -> Option<(IdentityKey, Vec<(DeviceId, PreKeyBundle)>)> {
    let response: PreKeyResponse = serde_json::from_slice(body).ok()?;
    let identity = IdentityKey::decode(&BASE64.decode(response.identity_key).ok()?).ok()?;
    let mut result = Vec::new();
    for entry in response.devices {
        let device = DeviceId::try_from(entry.device_id).ok()?;
        if Some(device) == skip {
            continue;
        }
        let ec = |key: &Key| PublicKey::deserialize(&BASE64.decode(&key.public_key).ok()?).ok();
        let signature = |key: &Key| BASE64.decode(key.signature.as_ref()?).ok();
        let one_time = match &entry.pre_key {
            Some(key) => Some((key.key_id.into(), ec(key)?)),
            None => None,
        };
        let bundle = PreKeyBundle::new(
            entry.registration_id,
            device,
            one_time,
            entry.signed_pre_key.key_id.into(),
            ec(&entry.signed_pre_key)?,
            signature(&entry.signed_pre_key)?,
            entry.pq_pre_key.key_id.into(),
            kem::PublicKey::deserialize(&BASE64.decode(&entry.pq_pre_key.public_key).ok()?).ok()?,
            signature(&entry.pq_pre_key)?,
            identity,
        )
        .ok()?;
        result.push((device, bundle));
    }
    Some((identity, result))
}

/// Stores an outgoing message as being sent; returns its id and thread.
pub fn save_outgoing(db: &Connection, thread: i64, body: &str, timestamp: u64) -> rusqlite::Result<i64> {
    db.execute(
        "INSERT INTO message (thread, author, sent_at, received_at, body, status) VALUES (?1, '', ?2, ?2, ?3, 1)",
        params![thread, timestamp as i64, body],
    )?;
    let id = db.last_insert_rowid();
    db.execute(
        "UPDATE thread SET last_at = max(last_at, ?2) WHERE id = ?1",
        params![thread, timestamp as i64],
    )?;
    Ok(id)
}

/// Makes `message` a reply to `quoted`, in the same chat, quoting its text as it is now.
pub fn set_quote(db: &Connection, message: i64, quoted: i64) -> rusqlite::Result<bool> {
    Ok(db.execute(
        "UPDATE message SET (quote_author, quote_sent_at, quote_text) =
             (SELECT author, sent_at, body FROM message q WHERE q.id = ?2 AND q.thread = message.thread AND NOT q.deleted)
         WHERE id = ?1 AND EXISTS (SELECT 1 FROM message q WHERE q.id = ?2 AND q.thread = message.thread AND NOT q.deleted)",
        params![message, quoted],
    )? == 1)
}

/// The quote to send with `message`, naming this account by `own`.
pub fn quote_of(
    db: &Connection,
    message: i64,
    own: &str,
) -> rusqlite::Result<Option<crate::proto::service::data_message::Quote>> {
    let row: Option<(Option<String>, Option<i64>, Option<String>)> = db
        .query_row(
            "SELECT quote_author, quote_sent_at, quote_text FROM message WHERE id = ?1",
            [message],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(row.and_then(|(author, sent_at, text)| {
        let author = author?;
        Some(crate::proto::service::data_message::Quote {
            id: Some(sent_at? as u64),
            author_aci: Some(if author.is_empty() { own.to_owned() } else { author }),
            text,
            r#type: Some(crate::proto::service::data_message::quote::Type::Normal as i32),
            ..Default::default()
        })
    }))
}

pub fn set_status(db: &Connection, message: i64, status: u8) -> rusqlite::Result<()> {
    db.execute("UPDATE message SET status = ?2 WHERE id = ?1", params![message, status])
        .map(drop)
}

/// A message waiting to be sent: its chat, its text and its timestamp. A resend keeps the original
/// timestamp, so recipients see one message even if an earlier attempt arrived.
pub fn queued_message(db: &Connection, message: i64) -> rusqlite::Result<Option<(i64, String, u64)>> {
    db.query_row(
        "SELECT thread, body, sent_at FROM message WHERE id = ?1 AND status = 1",
        [message],
        |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64)),
    )
    .optional()
}

/// Puts a failed message back in the queue; true when it was failed.
pub fn requeue(db: &Connection, message: i64) -> rusqlite::Result<bool> {
    Ok(db.execute("UPDATE message SET status = 1 WHERE id = ?1 AND status = 2", [message])? == 1)
}

/// The access key for sealed sender, from the recipient's profile key.
pub fn access_key(db: &Connection, name: &str) -> rusqlite::Result<Option<[u8; 16]>> {
    let key: Option<Vec<u8>> = db
        .query_row("SELECT profile_key FROM recipient WHERE service_id = ?1", [name], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    Ok(key
        .and_then(|k| <[u8; 32]>::try_from(k).ok())
        .map(|k| zkgroup::profiles::ProfileKey::create(k).derive_access_key()))
}

/// A cached sender certificate that is good for at least another day.
pub fn cached_certificate(db: &Connection) -> Option<SenderCertificate> {
    let bytes: Vec<u8> = db
        .query_row("SELECT value FROM kv WHERE key = 'sender_certificate'", [], |r| {
            r.get(0)
        })
        .ok()?;
    let certificate = SenderCertificate::deserialize(&bytes).ok()?;
    let expires = certificate.expiration().ok()?.epoch_millis();
    (expires > now_ms() + 24 * 60 * 60 * 1000).then_some(certificate)
}

pub fn cache_certificate(db: &Connection, bytes: &[u8]) -> rusqlite::Result<()> {
    db.execute("INSERT OR REPLACE INTO kv VALUES ('sender_certificate', ?1)", [bytes])
        .map(drop)
}

pub fn service_id(name: &str) -> Result<ServiceId, CoreError> {
    ServiceId::parse_from_service_id_string(name).ok_or_else(|| CoreError::Database("bad service id".into()))
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    use libsignal_protocol::{
        GenericSignedPreKey as _, IdentityKeyPair, InMemSignalProtocolStore, KeyPair, KyberPreKeyStore as _,
        PreKeySignalMessage, ServerCertificate, SignedPreKeyStore as _, Timestamp, message_decrypt_prekey,
        sealed_sender_decrypt,
    };

    use super::*;
    use crate::provisioning::LinkKeys;
    use crate::{account, db};

    /// The message and the transcript for this account's other devices.
    fn contents(
        account: &Account,
        target: &Target,
        body: &str,
        attachments: Vec<crate::proto::service::AttachmentPointer>,
        timestamp: u64,
    ) -> (Vec<u8>, Vec<u8>) {
        let message = DataMessage {
            body: Some(body.to_owned()).filter(|b| !b.is_empty()),
            attachments,
            ..Default::default()
        };
        wrap(account, target, message, None, timestamp)
    }

    const OURS: &str = "00000000-0000-4000-8000-0000000000aa";
    const ALICE: &str = "00000000-0000-4000-8000-0000000000a1";

    struct Alice {
        identity: IdentityKeyPair,
        keys: LinkKeys,
        store: InMemSignalProtocolStore,
    }

    async fn alice() -> Alice {
        let identity = IdentityKeyPair::generate(&mut OsRng.unwrap_err());
        let keys = LinkKeys::generate(&identity);
        let mut store = InMemSignalProtocolStore::new(identity, keys.registration_id).unwrap();
        store
            .save_signed_pre_key(keys.signed.id().unwrap(), &keys.signed)
            .await
            .unwrap();
        store
            .save_kyber_pre_key(keys.last_resort.id().unwrap(), &keys.last_resort)
            .await
            .unwrap();
        Alice { identity, keys, store }
    }

    /// What `GET /v2/keys/<alice>/*` answers, without base64 padding as some servers send it.
    fn answer(alice: &Alice) -> Vec<u8> {
        let b64 = |b: &[u8]| STANDARD_NO_PAD.encode(b);
        serde_json::to_vec(&serde_json::json!({
            "identityKey": b64(&alice.identity.identity_key().serialize()),
            "devices": [{
                "deviceId": 1,
                "registrationId": alice.keys.registration_id,
                "signedPreKey": {
                    "keyId": u32::from(alice.keys.signed.id().unwrap()),
                    "publicKey": b64(&alice.keys.signed.public_key().unwrap().serialize()),
                    "signature": b64(&alice.keys.signed.signature().unwrap()),
                },
                "pqPreKey": {
                    "keyId": u32::from(alice.keys.last_resort.id().unwrap()),
                    "publicKey": b64(&alice.keys.last_resort.public_key().unwrap().serialize()),
                    "signature": b64(&alice.keys.last_resort.signature().unwrap()),
                },
            }],
        }))
        .unwrap()
    }

    fn us() -> (tempfile::TempDir, Connection, Account) {
        let dir = tempfile::tempdir().unwrap();
        let mut db = db::open_core(&dir.path().join("core.sqlite"), &[6; db::KEY_SPEC_LEN]).unwrap();
        let identity = IdentityKeyPair::generate(&mut OsRng.unwrap_err());
        let keys = LinkKeys::generate(&identity);
        let mut account = account::tests::account(keys.registration_id);
        account.aci = OURS.into();
        account.aci_identity = identity.serialize().into_vec();
        account::save(&mut db, &account, &keys, None).unwrap();
        (dir, db, account)
    }

    fn local() -> ProtocolAddress {
        ProtocolAddress::new(OURS.into(), DeviceId::new(2).unwrap())
    }

    #[tokio::test]
    async fn first_message_from_fetched_keys_reaches_the_recipient() {
        let (_dir, db, account) = us();
        let mut alice = alice().await;
        let (identity, fetched) = bundles(&answer(&alice), None).unwrap();
        let store = local_store(&db, &account).unwrap();
        start_sessions(&store, &local(), ALICE, &identity, &fetched).unwrap();

        let (message, _) = contents(
            &account,
            &Target::Contact(ALICE.into()),
            "hello",
            Vec::new(),
            1_700_000_000_000,
        );
        let targets = devices(&db, ALICE, None).unwrap();
        assert_eq!(targets, vec![(DeviceId::new(1).unwrap(), alice.keys.registration_id)]);
        let Encrypted::Plain(sent) = encrypt(&store, &local(), ALICE, &targets, &message, None).unwrap() else {
            panic!("identified")
        };
        let prekey_message = PreKeySignalMessage::try_from(sent[0].2.serialize()).unwrap();
        let plaintext = message_decrypt_prekey(
            &prekey_message,
            &local(),
            &ProtocolAddress::new(ALICE.into(), DeviceId::new(1).unwrap()),
            &mut alice.store.session_store,
            &mut alice.store.identity_store,
            &mut alice.store.pre_key_store,
            &alice.store.signed_pre_key_store,
            &mut alice.store.kyber_pre_key_store,
            &mut OsRng.unwrap_err(),
        )
        .await
        .unwrap();
        assert_eq!(plaintext, message);
        let content = Content::decode(crate::receive::tests::unpad(plaintext).as_slice()).unwrap();
        assert_eq!(content.data_message.unwrap().body.as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn sealed_message_reaches_the_recipient() {
        let (_dir, db, account) = us();
        let mut alice = alice().await;
        let (identity, fetched) = bundles(&answer(&alice), None).unwrap();
        let store = local_store(&db, &account).unwrap();
        start_sessions(&store, &local(), ALICE, &identity, &fetched).unwrap();

        let mut rng = OsRng.unwrap_err();
        let (root, server) = (KeyPair::generate(&mut rng), KeyPair::generate(&mut rng));
        let server_cert = ServerCertificate::new(1, server.public_key, &root.private_key, &mut rng).unwrap();
        let certificate = SenderCertificate::new(
            OURS.into(),
            None,
            *store.keys.public_key(),
            DeviceId::new(2).unwrap(),
            Timestamp::from_epoch_millis(u64::MAX / 2),
            server_cert,
            &server.private_key,
            &mut rng,
        )
        .unwrap();
        let targets = devices(&db, ALICE, None).unwrap();
        let Encrypted::Sealed(sent) =
            encrypt(&store, &local(), ALICE, &targets, b"sealed", Some(&certificate)).unwrap()
        else {
            panic!("sealed")
        };
        let opened = sealed_sender_decrypt(
            &sent[0].2,
            &root.public_key,
            Timestamp::from_epoch_millis(1_800_000_000_000),
            None,
            ALICE.into(),
            DeviceId::new(1).unwrap(),
            &mut alice.store.identity_store,
            &mut alice.store.session_store,
            &mut alice.store.pre_key_store,
            &alice.store.signed_pre_key_store,
            &mut alice.store.kyber_pre_key_store,
        )
        .await
        .unwrap();
        assert_eq!(
            (opened.sender_uuid.as_str(), opened.message.as_slice()),
            (OURS, &b"sealed"[..])
        );
    }

    #[tokio::test]
    async fn a_changed_safety_number_holds_sending_for_a_moment() {
        let (_dir, db, account) = us();
        let first = alice().await;
        let store = local_store(&db, &account).unwrap();
        let (identity, fetched) = bundles(&answer(&first), None).unwrap();
        start_sessions(&store, &local(), ALICE, &identity, &fetched).unwrap();

        // Alice reinstalled: new identity key.
        let second = alice().await;
        let (identity, fetched) = bundles(&answer(&second), None).unwrap();
        assert!(matches!(
            start_sessions(&store, &local(), ALICE, &identity, &fetched),
            Err(CoreError::IdentityChanged)
        ));
        assert!(
            matches!(
                start_sessions(&store, &local(), ALICE, &identity, &fetched),
                Err(CoreError::IdentityChanged)
            ),
            "still within the moment after the change"
        );
        db.execute("UPDATE identity SET changed_at = changed_at - 6000", [])
            .unwrap();
        start_sessions(&store, &local(), ALICE, &identity, &fetched).unwrap();
    }

    #[test]
    fn rejects_bad_prekey_answers() {
        assert!(bundles(b"{}", None).is_none());
        assert!(bundles(br#"{"identityKey":"AAAA","devices":[]}"#, None).is_none());
    }

    #[test]
    fn interrupted_sends_can_be_retried() {
        let (dir, db, _account) = us();
        db.execute("INSERT INTO thread (service_id) VALUES (?1)", [ALICE])
            .unwrap();
        let id = save_outgoing(&db, 1, "hi", 1_700_000_000_000).unwrap();
        assert_eq!(
            queued_message(&db, id).unwrap(),
            Some((1, "hi".into(), 1_700_000_000_000))
        );
        drop(db);
        // Opening the core again marks the interrupted send failed, and a retry queues it again.
        let path = dir.path().join("core.sqlite").to_str().unwrap().to_owned();
        let core = crate::Core::new(path, vec![6; db::KEY_SPEC_LEN], "macOS/15".into()).unwrap();
        let db = core.db.lock().unwrap();
        assert!(queued_message(&db, id).unwrap().is_none(), "failed, not queued");
        assert!(requeue(&db, id).unwrap());
        assert!(!requeue(&db, id).unwrap(), "already queued");
        assert!(queued_message(&db, id).unwrap().is_some());
    }

    #[test]
    fn an_uploaded_attachment_travels_as_a_pointer_the_recipient_can_open() {
        use crate::attachment;
        let (dir, db, account) = us();
        db.execute("INSERT INTO thread (service_id) VALUES (?1)", [ALICE])
            .unwrap();
        let message = save_outgoing(&db, 1, "look", 1_700_000_000_000).unwrap();
        let id =
            attachment::save_outgoing(&db, dir.path(), message, b"jpeg bytes", "image/jpeg", Some("a.jpg")).unwrap();
        assert_eq!(
            attachment::outgoing(&db, message).unwrap()[0].1.cdn_key,
            None,
            "not uploaded yet"
        );

        attachment::mark_uploaded(&db, id, 3, "server-key").unwrap();
        let pointers: Vec<_> = attachment::outgoing(&db, message)
            .unwrap()
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        let (bytes, _) = contents(
            &account,
            &Target::Contact(ALICE.into()),
            "look",
            pointers,
            1_700_000_000_000,
        );
        let received = Content::decode(crate::receive::tests::unpad(bytes).as_slice())
            .unwrap()
            .data_message
            .unwrap();
        let pointer = &received.attachments[0];
        assert_eq!((pointer.cdn_number(), pointer.cdn_key()), (3, "server-key"));
        // What the recipient downloads is the stored file; it checks out against the pointer.
        let file = attachment::read_file(dir.path(), id).unwrap();
        let opened = attachment::decrypt(pointer.key(), Some(pointer.digest()), &file, u64::from(pointer.size()));
        assert_eq!(opened.as_deref(), Some(&b"jpeg bytes"[..]));
    }

    #[test]
    fn group_messages_go_to_the_other_members_and_name_the_group() {
        let (_dir, db, account) = us();
        db.execute(
            "INSERT INTO thread (group_id, master_key) VALUES (x'01', ?1)",
            [vec![7u8; 32]],
        )
        .unwrap();
        assert_eq!(target(&db, 1, OURS).unwrap(), None, "members not known yet");
        let state = crate::groups::GroupState {
            title: Some("Crew".into()),
            members: vec![OURS.into(), ALICE.into()],
            profile_keys: vec![],
            revision: 3,
        };
        crate::groups::save_state(&db, 1, &state).unwrap();
        let group = target(&db, 1, OURS).unwrap().unwrap();
        assert_eq!(
            group,
            Target::Group {
                master_key: vec![7; 32],
                revision: 3,
                members: vec![ALICE.into()]
            }
        );

        let (message, transcript) = contents(&account, &group, "hi all", Vec::new(), 1_700_000_000_000);
        let message = Content::decode(crate::receive::tests::unpad(message).as_slice())
            .unwrap()
            .data_message
            .unwrap();
        assert_eq!(
            message.group_v2.as_ref().unwrap().master_key.as_deref(),
            Some(&[7u8; 32][..])
        );
        let sent = Content::decode(crate::receive::tests::unpad(transcript).as_slice())
            .unwrap()
            .sync_message
            .unwrap()
            .sent
            .unwrap();
        assert_eq!(
            sent.destination_service_id, None,
            "a group transcript names the group, not a person"
        );
        assert_eq!(sent.message.unwrap().group_v2.unwrap().revision, Some(3));
    }

    #[test]
    fn an_edit_names_the_original_for_the_recipient_and_the_transcript() {
        let (_dir, _db, account) = us();
        let new = DataMessage {
            body: Some("fixed".into()),
            ..Default::default()
        };
        let (message, transcript) = wrap(&account, &Target::Contact(ALICE.into()), new, Some(5), 9);
        let decode = |bytes| Content::decode(crate::receive::tests::unpad(bytes).as_slice()).unwrap();
        let message = decode(message);
        assert!(message.data_message.is_none());
        let edit = message.edit_message.unwrap();
        assert_eq!(
            (edit.target_sent_timestamp, edit.data_message.unwrap().timestamp),
            (Some(5), Some(9))
        );
        let sent = decode(transcript).sync_message.unwrap().sent.unwrap();
        assert_eq!(
            (sent.message, sent.edit_message.unwrap().target_sent_timestamp),
            (None, Some(5))
        );
    }

    #[test]
    fn a_reply_quotes_a_message_of_its_own_chat() {
        let (_dir, db, _account) = us();
        db.execute_batch(&format!(
            "INSERT INTO thread (service_id) VALUES ('{ALICE}'), ('{OURS}');
             INSERT INTO message (thread, author, sent_at, received_at, body) VALUES (1, '{ALICE}', 5, 5, 'lunch?'), (2, '{OURS}', 6, 6, 'other chat');"
        ))
        .unwrap();
        let reply = save_outgoing(&db, 1, "yes", 7).unwrap();
        assert!(!set_quote(&db, reply, 2).unwrap(), "from another chat");
        assert!(set_quote(&db, reply, 1).unwrap());
        let quote = quote_of(&db, reply, OURS).unwrap().unwrap();
        assert_eq!(
            (quote.id, quote.author_aci.as_deref(), quote.text.as_deref()),
            (Some(5), Some(ALICE), Some("lunch?"))
        );
        let shown = crate::receive::messages(&db, 1, None, 1)
            .unwrap()
            .remove(0)
            .quote
            .unwrap();
        assert_eq!((shown.from_me, shown.body.as_str()), (false, "lunch?"));
    }
}
