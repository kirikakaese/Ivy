//! Groups: names and members, fetched from Signal's group server with zero-knowledge credentials and
//! decrypted here with the group's secret params, as the Swift app does.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use libsignal_core::{Aci, Pni};
use prost::Message as _;
use rand::{RngCore as _, TryRngCore as _, rngs::OsRng};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Deserialize;
use zkgroup::ServerPublicParams;
use zkgroup::auth::{AuthCredentialWithPni, AuthCredentialWithPniResponse};
use zkgroup::groups::{GroupMasterKey, GroupSecretParams, ProfileKeyCiphertext, UuidCiphertext};

use crate::account::Account;
use crate::proto::groups::{Group, GroupAttributeBlob, group_attribute_blob};

/// Signal's production server parameters, as in the Swift app (TSConstants.serverPublicParamsData).
const SERVER_PUBLIC_PARAMS: &str = "AMhf5ywVwITZMsff/eCyudZx9JDmkkkbV6PInzG4p8x3VqVJSFiMvnvlEKWuRob/1eaIetR31IYeAbm0NdOuHH8Qi+Rexi1wLlpzIo1gstHWBfZzy1+qHRV5A4TqPp15YzBPm0WSggW6PbSn+F4lf57VCnHF7p8SvzAA2ZZJPYJURt8X7bbg+H3i+PEjH9DXItNEqs2sNcug37xZQDLm7X36nOoGPs54XsEGzPdEV+itQNGUFEjY6X9Uv+Acuks7NpyGvCoKxGwgKgE5XyJ+nNKlyHHOLb6N1NuHyBrZrgtY/JYJHRooo5CEqYKBqdFnmbTVGEkCvJKxLnjwKWf+fEPoWeQFj5ObDjcKMZf2Jm2Ae69x+ikU5gBXsRmoF94GXTLfN0/vLt98KDPnxwAQL9j5V1jGOY8jQl6MLxEs56cwXN0dqCnImzVH3TZT1cJ8SW1BRX6qIVxEzjsSGx3yxF3suAilPMqGRp4ffyopjMD1JXiKR2RwLKzizUe5e8XyGOy9fplzhw3jVzTRyUZTRSZKkMLWcQ/gv0E4aONNqs4P+NameAZYOD12qRkxosQQP5uux6B2nRyZ7sAV54DgFyLiRcq1FvwKw2EPQdk4HDoePrO/RNUbyNddnM/mMgj4FW65xCoT1LmjrIjsv/Ggdlx46ueczhMgtBunx1/w8k8V+l8LVZ8gAT6wkU5J+DPQalQguMg12Jzug3q4TbdHiGCmD9EunCwOmsLuLJkz6EcSYXtrlDEnAM+hicw7iergYLLlMXpfTdGxJCWJmP4zqUFeTTmsmhsjGBt7NiEB/9pFFEB3pSbf4iiUukw63Eo8Aqnf4iwob6X1QviCWuc8t0LUlT9vALgh/f2DPVOOmR0RW6bgRvc7DSF20V/omg+YBw==";

pub fn server_params() -> ServerPublicParams {
    zkgroup::deserialize(&STANDARD.decode(SERVER_PUBLIC_PARAMS).expect("base64")).expect("valid params")
}

/// Credentials are issued per day; one fetch covers a week, like the Swift app's.
pub fn credential_range(now_secs: u64) -> (u64, u64) {
    let today = now_secs / 86_400 * 86_400;
    (today, today + 7 * 86_400)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CredentialAnswer {
    pni: Option<String>,
    credentials: Vec<DayCredential>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DayCredential {
    redemption_time: u64,
    credential: String,
}

/// Today's credential from a `/v1/certificate/auth/group` answer, checked against the server params.
pub fn credential(
    body: &[u8],
    account: &Account,
    today: u64,
    params: &ServerPublicParams,
) -> Option<AuthCredentialWithPni> {
    let answer: CredentialAnswer = serde_json::from_slice(body).ok()?;
    let day = answer.credentials.iter().find(|c| c.redemption_time == today)?;
    let response = AuthCredentialWithPniResponse::new(&STANDARD.decode(&day.credential).ok()?).ok()?;
    let aci = Aci::parse_from_service_id_string(&account.aci)?;
    let time = zkgroup::Timestamp::from_epoch_seconds(today);
    match &account.auth_credential_salt {
        Some(salt) => response.receive_without_pni(params, aci, salt, time).ok(),
        None => {
            let pni = answer.pni.as_deref().or(account.pni.as_deref())?;
            let pni =
                Pni::parse_from_service_id_string(pni).or_else(|| uuid::Uuid::parse_str(pni).ok().map(Pni::from))?;
            response.receive(params, aci, pni, time).ok()
        }
    }
}

pub fn secret_params(master_key: &[u8]) -> Option<GroupSecretParams> {
    Some(GroupSecretParams::derive_from_master_key(GroupMasterKey::new(
        master_key.try_into().ok()?,
    )))
}

/// The `Authorization` header for a request about one group: its public params and a fresh
/// presentation of the credential, which the server can check without learning who asks.
pub fn authorization(
    params: &ServerPublicParams,
    secret: &GroupSecretParams,
    credential: &AuthCredentialWithPni,
) -> String {
    let mut randomness = [0u8; 32];
    OsRng.unwrap_err().fill_bytes(&mut randomness);
    let presentation = credential.present(params, secret, randomness);
    let user = hex::encode(zkgroup::serialize(&secret.get_public_params()));
    let password = hex::encode(zkgroup::serialize(&presentation));
    format!("Basic {}", STANDARD.encode(format!("{user}:{password}")))
}

/// What a chat shows of a group.
#[derive(Debug, PartialEq)]
pub struct GroupState {
    pub title: Option<String>,
    pub members: Vec<String>,
    /// Members' profile keys from the group: they make sealed sender possible for every member.
    pub profile_keys: Vec<(String, [u8; 32])>,
    pub revision: u32,
}

/// Decrypts a group's title, members and their profile keys; members whose id doesn't decrypt are left out.
pub fn decrypt(secret: &GroupSecretParams, group: &Group) -> GroupState {
    let title = secret
        .decrypt_blob_with_padding(&group.title)
        .ok()
        .and_then(|blob| GroupAttributeBlob::decode(blob.as_slice()).ok())
        .and_then(|blob| match blob.content {
            Some(group_attribute_blob::Content::Title(title)) => crate::profile::clean_text(&title),
            _ => None,
        });
    let mut members = Vec::new();
    let mut profile_keys = Vec::new();
    for member in &group.members {
        let Some(id) = zkgroup::deserialize::<UuidCiphertext>(&member.user_id)
            .ok()
            .and_then(|ciphertext| secret.decrypt_service_id(ciphertext).ok())
        else {
            continue;
        };
        let profile_key = match id {
            libsignal_core::ServiceId::Aci(aci) => zkgroup::deserialize::<ProfileKeyCiphertext>(&member.profile_key)
                .ok()
                .and_then(|ciphertext| secret.decrypt_profile_key(ciphertext, aci).ok()),
            _ => None,
        };
        if let Some(key) = profile_key {
            profile_keys.push((id.service_id_string(), key.get_bytes()));
        }
        members.push(id.service_id_string());
    }
    GroupState {
        title,
        members,
        profile_keys,
        revision: group.revision,
    }
}

/// One transaction: a large group is one disk flush, and a crash never leaves it without members.
pub fn save_state(db: &Connection, thread: i64, state: &GroupState) -> rusqlite::Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "UPDATE thread SET title = ?2, fetched_revision = ?3, revision = max(revision, ?3) WHERE id = ?1",
        params![thread, state.title, state.revision],
    )?;
    db.execute("DELETE FROM group_member WHERE thread = ?1", [thread])?;
    for member in &state.members {
        db.execute(
            "INSERT OR IGNORE INTO group_member VALUES (?1, ?2)",
            params![thread, member],
        )?;
    }
    for (member, key) in &state.profile_keys {
        crate::receive::remember(db, member, None, Some(key))?;
    }
    tx.commit()
}

/// Groups whose state is older than the newest revision a message mentioned.
pub fn stale(db: &Connection) -> rusqlite::Result<Vec<(i64, Vec<u8>)>> {
    let mut query =
        db.prepare("SELECT id, master_key FROM thread WHERE master_key IS NOT NULL AND fetched_revision < revision")?;
    query.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

/// Gives up on a group the server won't show (this account left or was removed) until a newer revision.
pub fn mark_fetched(db: &Connection, thread: i64) -> rusqlite::Result<()> {
    db.execute("UPDATE thread SET fetched_revision = revision WHERE id = ?1", [thread])
        .map(drop)
}

/// The cached credential for `day`, serialized.
pub fn cached_credential(db: &Connection, day: u64) -> Option<AuthCredentialWithPni> {
    let value: Vec<u8> = db
        .query_row("SELECT value FROM kv WHERE key = 'group_credential'", [], |r| r.get(0))
        .optional()
        .ok()??;
    let (stored_day, bytes) = value.split_first_chunk::<8>()?;
    (u64::from_be_bytes(*stored_day) == day)
        .then(|| AuthCredentialWithPni::new(bytes).ok())
        .flatten()
}

pub fn cache_credential(db: &Connection, day: u64, credential: &AuthCredentialWithPni) -> rusqlite::Result<()> {
    let value = [day.to_be_bytes().as_slice(), &zkgroup::serialize(credential)].concat();
    db.execute("INSERT OR REPLACE INTO kv VALUES ('group_credential', ?1)", [value])
        .map(drop)
}

#[cfg(test)]
mod tests {
    use zkgroup::ServerSecretParams;
    use zkgroup::auth::AuthCredentialWithPniZkcResponse;

    use super::*;
    use crate::proto::groups::Member;

    #[test]
    fn production_params_parse() {
        let _ = server_params();
    }

    #[test]
    fn credential_presentation_and_decryption() {
        let server = ServerSecretParams::generate([1; 32]);
        let params = server.get_public_params();
        let mut account = crate::account::tests::account(1);
        account.aci = "00000000-0000-4000-8000-0000000000aa".into();
        let aci = Aci::parse_from_service_id_string(&account.aci).unwrap();
        let pni = Pni::from(uuid::Uuid::from_bytes([2; 16]));
        let (today, _) = credential_range(1_800_000_123);
        let issued = AuthCredentialWithPniZkcResponse::issue_credential(
            aci,
            pni,
            zkgroup::Timestamp::from_epoch_seconds(today),
            &server,
            [3; 32],
        );
        let answer = serde_json::json!({
            "pni": uuid::Uuid::from(pni).to_string(),
            "credentials": [{"redemptionTime": today, "credential": STANDARD.encode(zkgroup::serialize(&AuthCredentialWithPniResponse::Zkc(issued)))}],
        });
        let body = serde_json::to_vec(&answer).unwrap();
        let credential = credential(&body, &account, today, &params).expect("valid for today");
        assert!(
            super::credential(&body, &account, today + 86_400, &params).is_none(),
            "no credential for another day"
        );
        assert!(
            super::credential(
                &body,
                &account,
                today,
                &ServerSecretParams::generate([9; 32]).get_public_params()
            )
            .is_none(),
            "other server"
        );

        let secret = secret_params(&[7; 32]).unwrap();
        let header = authorization(&params, &secret, &credential);
        assert!(header.starts_with("Basic "));

        // A group as the server stores it: encrypted title and member ids.
        let mut padded_title = GroupAttributeBlob {
            content: Some(group_attribute_blob::Content::Title("Climbing\u{202E} crew".into())),
        }
        .encode_to_vec();
        padded_title = secret.encrypt_blob_with_padding([4; 32], &padded_title, 0);
        let member = |id: Aci| Member {
            user_id: zkgroup::serialize(&secret.encrypt_service_id(id.into())),
            profile_key: zkgroup::serialize(
                &secret.encrypt_profile_key(zkgroup::profiles::ProfileKey::create([6; 32]), id),
            ),
            ..Default::default()
        };
        let group = Group {
            title: padded_title,
            members: vec![
                member(aci),
                Member {
                    user_id: vec![1, 2, 3],
                    ..Default::default()
                },
            ],
            revision: 5,
            ..Default::default()
        };
        let state = decrypt(&secret, &group);
        let expected = GroupState {
            title: Some("Climbing crew".into()),
            members: vec![account.aci.clone()],
            profile_keys: vec![(account.aci.clone(), [6; 32])],
            revision: 5,
        };
        assert_eq!(state, expected);
    }
}
