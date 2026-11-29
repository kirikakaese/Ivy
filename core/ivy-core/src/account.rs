//! The linked account and its keys, in the core database.

use libsignal_protocol::GenericSignedPreKey as _;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

use crate::CoreError;
use crate::provisioning::LinkKeys;

/// Stored as one JSON value under `kv['account']`. Secrets rely on the database's encryption, as in the Swift app.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Account {
    pub aci: String,
    pub device_id: u32,
    pub password: String,
    pub aci_identity: Vec<u8>,
    pub aci_registration_id: u32,
    pub number: Option<String>,
    pub pni: Option<String>,
    pub pni_identity: Option<Vec<u8>>,
    pub pni_registration_id: Option<u32>,
    pub auth_credential_salt: Option<Vec<u8>>,
    pub profile_key: Vec<u8>,
    pub account_entropy_pool: String,
    pub media_root_backup_key: Vec<u8>,
    pub read_receipts: bool,
    /// The key for the phone's message history, until it has been imported or declined.
    #[serde(default)]
    pub ephemeral_backup_key: Option<Vec<u8>>,
}

pub fn load(db: &Connection) -> Result<Option<Account>, CoreError> {
    let json: Option<Vec<u8>> = db
        .query_row("SELECT value FROM kv WHERE key = 'account'", [], |r| r.get(0))
        .optional()?;
    json.map(|j| serde_json::from_slice(&j).map_err(|e| CoreError::Database(e.to_string())))
        .transpose()
}

/// Stores the account with the prekeys the server now holds for it, or nothing.
pub fn save(db: &mut Connection, account: &Account, aci: &LinkKeys, pni: Option<&LinkKeys>) -> Result<(), CoreError> {
    let tx = db.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO kv VALUES ('account', ?1)",
        [serde_json::to_vec(account).expect("plain data")],
    )?;
    for (identity, keys) in [(0, Some(aci)), (1, pni)] {
        let Some(keys) = keys else { continue };
        let records = [
            (
                0,
                u32::from(keys.signed.id().expect("built here")),
                keys.signed.serialize(),
            ),
            (
                1,
                u32::from(keys.last_resort.id().expect("built here")),
                keys.last_resort.serialize(),
            ),
        ];
        for (kind, id, record) in records {
            let record = record.map_err(|e| CoreError::Database(e.to_string()))?;
            tx.execute(
                "INSERT INTO prekey VALUES (?1, ?2, ?3, ?4)",
                params![identity, kind, id, record],
            )?;
        }
    }
    Ok(tx.commit()?)
}

/// The account as stored, with read receipts set as the phone says.
pub fn set_read_receipts(db: &Connection, on: bool) -> Result<bool, CoreError> {
    let Some(mut account) = load(db)? else { return Ok(false) };
    if account.read_receipts == on {
        return Ok(false);
    }
    account.read_receipts = on;
    update(db, &account)?;
    Ok(true)
}

/// Rewrites the stored account (not its prekeys).
pub fn update(db: &Connection, account: &Account) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE kv SET value = ?1 WHERE key = 'account'",
        [serde_json::to_vec(account).expect("plain data")],
    )
    .map(drop)
}

/// What a notification shows; this device's choice, as in the Swift app.
#[derive(uniffi::Enum, Debug, PartialEq, Clone, Copy)]
pub enum NotificationPreview {
    NameAndMessage,
    NameOnly,
    Nothing,
}

pub fn notification_preview(db: &Connection) -> rusqlite::Result<NotificationPreview> {
    let value: Option<u8> = db
        .query_row("SELECT value FROM kv WHERE key = 'notification_preview'", [], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(match value {
        Some(1) => NotificationPreview::NameOnly,
        Some(2) => NotificationPreview::Nothing,
        _ => NotificationPreview::NameAndMessage,
    })
}

/// Typing indicators as the phone sets them: on unless it said off.
pub fn typing_indicators(db: &Connection) -> rusqlite::Result<bool> {
    let value: Option<bool> = db
        .query_row("SELECT value FROM kv WHERE key = 'typing_indicators'", [], |r| r.get(0))
        .optional()?;
    Ok(value.unwrap_or(true))
}

pub fn set_typing_indicators(db: &Connection, on: bool) -> rusqlite::Result<bool> {
    if typing_indicators(db)? == on {
        return Ok(false);
    }
    db.execute("INSERT OR REPLACE INTO kv VALUES ('typing_indicators', ?1)", [on])?;
    Ok(true)
}

pub fn set_notification_preview(db: &Connection, preview: NotificationPreview) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO kv VALUES ('notification_preview', ?1)",
        [preview as u8],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::Account;

    pub(crate) fn account(registration_id: u32) -> Account {
        Account {
            aci: "00000000-0000-4000-8000-000000000001".into(),
            device_id: 2,
            password: "pw".into(),
            aci_identity: vec![],
            aci_registration_id: registration_id,
            number: None,
            pni: None,
            pni_identity: None,
            pni_registration_id: None,
            auth_credential_salt: None,
            profile_key: vec![0; 32],
            account_entropy_pool: String::new(),
            media_root_backup_key: vec![0; 32],
            read_receipts: false,
            ephemeral_backup_key: None,
        }
    }

    #[test]
    fn settings_are_kept() {
        use rand::TryRngCore as _;

        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let mut db = crate::db::open_core(&dir.path().join("core.sqlite"), &[4; crate::db::KEY_SPEC_LEN]).unwrap();
        let identity = libsignal_protocol::IdentityKeyPair::generate(&mut rand::rngs::OsRng.unwrap_err());
        let keys = LinkKeys::generate(&identity);
        save(&mut db, &account(keys.registration_id), &keys, None).unwrap();

        assert!(set_read_receipts(&db, true).unwrap());
        assert!(!set_read_receipts(&db, true).unwrap());
        assert!(load(&db).unwrap().unwrap().read_receipts);
        assert_eq!(notification_preview(&db).unwrap(), NotificationPreview::NameAndMessage);
        set_notification_preview(&db, NotificationPreview::Nothing).unwrap();
        assert_eq!(notification_preview(&db).unwrap(), NotificationPreview::Nothing);
    }
}
