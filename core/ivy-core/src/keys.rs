//! Keeping the prekeys on the server topped up and fresh, as the Swift app does: one-time keys refilled
//! when few are left, the signed and the last-resort Kyber key replaced every two days. New keys are
//! stored before they are uploaded, so a failed upload leaves only unused keys behind.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use libsignal_protocol::{
    GenericSignedPreKey as _, IdentityKeyPair, KeyPair, KyberPreKeyRecord, PreKeyRecord, SignedPreKeyRecord, Timestamp,
    kem,
};
use rand::{TryRngCore as _, rngs::OsRng};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::{Value, json};

use crate::CoreError;
use crate::account::Account;
use crate::store;

/// Below this many one-time keys of a kind, a new batch is uploaded.
const REFILL_BELOW: u32 = 10;
const BATCH: u32 = 100;
/// How long a signed or last-resort key is used before it is replaced.
const ROTATE_AFTER_MS: u64 = 2 * 24 * 60 * 60 * 1000;
/// Replaced keys are kept this long, for messages that were sent with them.
const KEEP_REPLACED_MS: u64 = 30 * 24 * 60 * 60 * 1000;

const SIGNED: u8 = 0;
const KYBER_LAST_RESORT: u8 = 1;
const ONE_TIME: u8 = 2;
const KYBER_ONE_TIME: u8 = 3;

/// The account's identities: ACI always, PNI when it has a phone number. The name is what the server's
/// `identity` parameter takes.
pub fn identities(account: &Account) -> Result<Vec<(u8, &'static str, IdentityKeyPair)>, CoreError> {
    let invalid = |_| CoreError::Database("account keys".into());
    let mut identities = vec![(
        store::ACI,
        "aci",
        IdentityKeyPair::try_from(account.aci_identity.as_slice()).map_err(invalid)?,
    )];
    if let Some(pni) = &account.pni_identity {
        identities.push((
            store::PNI,
            "pni",
            IdentityKeyPair::try_from(pni.as_slice()).map_err(invalid)?,
        ));
    }
    Ok(identities)
}

/// The next key id of a kind, from 1 up to 0xFFFFFF and around again, like the Swift app's.
fn next_id(db: &Connection, identity: u8, kind: u8) -> rusqlite::Result<u32> {
    let key = format!("next_prekey_{identity}_{kind}");
    let stored: Option<Vec<u8>> = db
        .query_row("SELECT value FROM kv WHERE key = ?1", [&key], |r| r.get(0))
        .optional()?;
    let id = stored
        .and_then(|v| <[u8; 4]>::try_from(v).ok())
        .map(u32::from_be_bytes)
        .unwrap_or_else(|| rand::Rng::random_range(&mut OsRng.unwrap_err(), 1..0xFF_FFFF));
    let next = if id >= 0xFF_FFFF { 1 } else { id + 1 };
    db.execute(
        "INSERT OR REPLACE INTO kv VALUES (?1, ?2)",
        params![key, next.to_be_bytes().as_slice()],
    )?;
    Ok(id)
}

/// When the newest key of a kind was made; 0 when there is none.
fn newest(db: &Connection, identity: u8, kind: u8) -> rusqlite::Result<u64> {
    let mut query = db.prepare("SELECT record FROM prekey WHERE identity = ?1 AND kind = ?2")?;
    let records = query.query_map(params![identity, kind], |r| r.get::<_, Vec<u8>>(0))?;
    let mut newest = 0;
    for record in records {
        let record = record?;
        let made = match kind {
            SIGNED => SignedPreKeyRecord::deserialize(&record).and_then(|r| r.timestamp()),
            _ => KyberPreKeyRecord::deserialize(&record).and_then(|r| r.timestamp()),
        };
        newest = newest.max(made.map(|t| t.epoch_millis()).unwrap_or(0));
    }
    Ok(newest)
}

/// Forgets replaced keys of a kind older than `KEEP_REPLACED_MS`, never the newest.
fn forget_replaced(db: &Connection, identity: u8, kind: u8, now: u64) -> rusqlite::Result<()> {
    let newest = newest(db, identity, kind)?;
    let mut query = db.prepare("SELECT id, record FROM prekey WHERE identity = ?1 AND kind = ?2")?;
    let rows = query
        .query_map(params![identity, kind], |r| {
            Ok((r.get::<_, u32>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, record) in rows {
        let made = match kind {
            SIGNED => SignedPreKeyRecord::deserialize(&record).and_then(|r| r.timestamp()),
            _ => KyberPreKeyRecord::deserialize(&record).and_then(|r| r.timestamp()),
        }
        .map(|t| t.epoch_millis())
        .unwrap_or(0);
        if made < newest && now.saturating_sub(made) > KEEP_REPLACED_MS {
            db.execute(
                "DELETE FROM prekey WHERE identity = ?1 AND kind = ?2 AND id = ?3",
                params![identity, kind, id],
            )?;
        }
    }
    Ok(())
}

fn signed_json(id: u32, public: &[u8], signature: &[u8]) -> Value {
    json!({
        "keyId": id,
        "publicKey": STANDARD_NO_PAD.encode(public),
        "signature": STANDARD_NO_PAD.encode(signature),
    })
}

/// Makes and stores the keys one identity needs, given how many one-time keys the server has left;
/// returns the body of `PUT /v2/keys`, or None when nothing is needed.
pub fn prepare(
    db: &Connection,
    identity: u8,
    keys: &IdentityKeyPair,
    (count, pq_count): (u32, u32),
    now: u64,
) -> Result<Option<Value>, CoreError> {
    let failed = |e: libsignal_protocol::SignalProtocolError| CoreError::Database(format!("prekey: {e}"));
    let mut rng = OsRng.unwrap_err();
    let tx = db.unchecked_transaction()?;
    let save = |kind: u8, id: u32, record: Vec<u8>| {
        tx.execute(
            "INSERT OR REPLACE INTO prekey VALUES (?1, ?2, ?3, ?4)",
            params![identity, kind, id, record],
        )
    };
    let time = Timestamp::from_epoch_millis(now);
    let mut body = serde_json::Map::new();

    if count < REFILL_BELOW {
        let mut list = Vec::new();
        for _ in 0..BATCH {
            let id = next_id(&tx, identity, ONE_TIME)?;
            let pair = KeyPair::generate(&mut rng);
            save(
                ONE_TIME,
                id,
                PreKeyRecord::new(id.into(), &pair).serialize().map_err(failed)?,
            )?;
            list.push(json!({ "keyId": id, "publicKey": STANDARD_NO_PAD.encode(pair.public_key.serialize()) }));
        }
        body.insert("preKeys".into(), list.into());
    }
    if pq_count < REFILL_BELOW {
        let mut list = Vec::new();
        for _ in 0..BATCH {
            let id = next_id(&tx, identity, KYBER_ONE_TIME)?;
            let record =
                KyberPreKeyRecord::generate(kem::KeyType::Kyber1024, id.into(), keys.private_key()).map_err(failed)?;
            list.push(signed_json(
                id,
                &record.public_key().map_err(failed)?.serialize(),
                &record.signature().map_err(failed)?,
            ));
            save(KYBER_ONE_TIME, id, record.serialize().map_err(failed)?)?;
        }
        body.insert("pqPreKeys".into(), list.into());
    }
    if now.saturating_sub(newest(&tx, identity, SIGNED)?) >= ROTATE_AFTER_MS {
        let id = next_id(&tx, identity, SIGNED)?;
        let pair = KeyPair::generate(&mut rng);
        let signature = keys
            .private_key()
            .calculate_signature(&pair.public_key.serialize(), &mut rng)
            .map_err(|e| CoreError::Database(format!("prekey: {e}")))?;
        let record = SignedPreKeyRecord::new(id.into(), time, &pair, &signature);
        save(SIGNED, id, record.serialize().map_err(failed)?)?;
        body.insert(
            "signedPreKey".into(),
            signed_json(id, &pair.public_key.serialize(), &signature),
        );
    }
    if now.saturating_sub(newest(&tx, identity, KYBER_LAST_RESORT)?) >= ROTATE_AFTER_MS {
        let id = next_id(&tx, identity, KYBER_LAST_RESORT)?;
        // Made here rather than with generate(), which stamps the clock: the rotation check reads `time`.
        let pair = kem::KeyPair::generate(kem::KeyType::Kyber1024, &mut rng);
        let signature = keys
            .private_key()
            .calculate_signature(&pair.public_key.serialize(), &mut rng)
            .map_err(|e| CoreError::Database(format!("prekey: {e}")))?;
        let record = KyberPreKeyRecord::new(id.into(), time, &pair, &signature);
        body.insert(
            "pqLastResortPreKey".into(),
            signed_json(
                id,
                &record.public_key().map_err(failed)?.serialize(),
                &record.signature().map_err(failed)?,
            ),
        );
        save(KYBER_LAST_RESORT, id, record.serialize().map_err(failed)?)?;
    }
    forget_replaced(&tx, identity, SIGNED, now)?;
    forget_replaced(&tx, identity, KYBER_LAST_RESORT, now)?;
    tx.commit()?;
    Ok((!body.is_empty()).then(|| body.into()))
}

/// The one-time key counts in a `GET /v2/keys` answer.
pub fn counts(body: &[u8]) -> Option<(u32, u32)> {
    let value: Value = serde_json::from_slice(body).ok()?;
    Some((value["count"].as_u64()? as u32, value["pqCount"].as_u64()? as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::now_ms;
    use crate::{account, db, provisioning::LinkKeys};

    #[test]
    fn keys_are_refilled_and_rotated_only_when_due() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = db::open_core(&dir.path().join("core.sqlite"), &[4; db::KEY_SPEC_LEN]).unwrap();
        let identity = IdentityKeyPair::generate(&mut OsRng.unwrap_err());
        let link = LinkKeys::generate(&identity);
        let mut account = account::tests::account(link.registration_id);
        account.aci_identity = identity.serialize().into_vec();
        account::save(&mut db, &account, &link, None).unwrap();
        let now = now_ms();

        // Just linked, with keys on the server: nothing to do.
        assert_eq!(prepare(&db, store::ACI, &identity, (50, 50), now).unwrap(), None);

        // Few one-time keys left: a batch of each, stored here too.
        let body = prepare(&db, store::ACI, &identity, (3, 0), now).unwrap().unwrap();
        assert_eq!(body["preKeys"].as_array().unwrap().len(), BATCH as usize);
        assert_eq!(body["pqPreKeys"].as_array().unwrap().len(), BATCH as usize);
        assert!(body.get("signedPreKey").is_none());
        let stored: u32 = db
            .query_row("SELECT count(*) FROM prekey WHERE kind IN (2, 3)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, 2 * BATCH);
        let ids: std::collections::HashSet<u64> = body["preKeys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["keyId"].as_u64().unwrap())
            .collect();
        assert_eq!(ids.len(), BATCH as usize, "every key has its own id");

        // Two days on: the signed and the last-resort key are replaced; the old ones are kept a while.
        let later = now + ROTATE_AFTER_MS;
        let body = prepare(&db, store::ACI, &identity, (50, 50), later).unwrap().unwrap();
        assert!(body.get("signedPreKey").is_some() && body.get("pqLastResortPreKey").is_some());
        let signed: u32 = db
            .query_row("SELECT count(*) FROM prekey WHERE kind = 0", [], |r| r.get(0))
            .unwrap();
        assert_eq!(signed, 2);
        assert_eq!(prepare(&db, store::ACI, &identity, (50, 50), later).unwrap(), None);

        // A month after that, the replaced keys are gone.
        let month = later + KEEP_REPLACED_MS + 1;
        prepare(&db, store::ACI, &identity, (50, 50), month).unwrap();
        let signed: u32 = db
            .query_row("SELECT count(*) FROM prekey WHERE kind = 0", [], |r| r.get(0))
            .unwrap();
        assert_eq!(signed, 1);
    }

    #[test]
    fn counts_are_read_from_the_answer() {
        assert_eq!(counts(br#"{"count":7,"pqCount":0}"#), Some((7, 0)));
        assert_eq!(counts(b"{}"), None);
    }
}
