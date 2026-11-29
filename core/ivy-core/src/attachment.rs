//! Attachments: pointers from messages, downloaded from Signal's CDNs and kept encrypted on disk,
//! as the Swift app keeps them. They are decrypted only when shown.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension as _, params};
use sha2::{Digest as _, Sha256};
use signal_crypto::{CryptographicMac, aes_256_cbc_decrypt};
use subtle::ConstantTimeEq as _;

use crate::CoreError;
use crate::proto::service::AttachmentPointer;

/// The Swift app's default limit for attachments it receives: 100 MiB and a quarter.
pub const MAX_ENCRYPTED: usize = 125 * 1024 * 1024;

/// An attachment as a chat shows it.
#[derive(uniffi::Record, Debug, PartialEq, Clone)]
pub struct Attachment {
    pub id: i64,
    pub content_type: String,
    pub file_name: Option<String>,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub downloaded: bool,
}

/// Where a pointer says the file is. CDN keys come from other people, so only URL-safe ones are used.
fn cdn_path(pointer: &AttachmentPointer) -> Option<(u32, String)> {
    match pointer.cdn_number() {
        0 => pointer.cdn_id.map(|id| (0, format!("/attachments/{id}"))),
        cdn @ (2 | 3) => pointer
            .cdn_key
            .as_deref()
            .filter(|k| {
                !k.is_empty()
                    && k.len() <= 256
                    && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .map(|key| (cdn, format!("/attachments/{key}"))),
        _ => None,
    }
}

/// Stores the usable pointers of a message; others (no key, no digest, unknown CDN) are skipped.
pub fn save_pointers(db: &Connection, message: i64, pointers: &[AttachmentPointer]) -> rusqlite::Result<()> {
    for pointer in pointers {
        let (Some(key), Some(digest), Some((cdn, path))) =
            (pointer.key.as_deref(), pointer.digest.as_deref(), cdn_path(pointer))
        else {
            continue;
        };
        if key.len() != 64 || digest.len() != 32 || pointer.size() as usize > MAX_ENCRYPTED {
            continue;
        }
        db.execute(
            "INSERT INTO attachment (message, cdn, path, key, digest, size, content_type, file_name, width, height)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                message,
                cdn,
                path,
                key,
                digest,
                pointer.size(),
                pointer
                    .content_type
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".into()),
                pointer.file_name,
                pointer.width(),
                pointer.height(),
            ],
        )?;
    }
    Ok(())
}

pub fn of_message(db: &Connection, message: i64) -> rusqlite::Result<Vec<Attachment>> {
    let mut query = db.prepare(
        "SELECT id, content_type, file_name, size, width, height, downloaded FROM attachment WHERE message = ?1 ORDER BY id",
    )?;
    query
        .query_map([message], |r| {
            Ok(Attachment {
                id: r.get(0)?,
                content_type: r.get(1)?,
                file_name: r.get(2)?,
                size: r.get::<_, i64>(3)? as u64,
                width: r.get(4)?,
                height: r.get(5)?,
                downloaded: r.get(6)?,
            })
        })?
        .collect()
}

/// CDN, path, key, digest and size of an attachment.
pub type Source = (u32, String, Vec<u8>, Vec<u8>, u64);

pub fn source(db: &Connection, id: i64) -> rusqlite::Result<Option<Source>> {
    db.query_row(
        "SELECT cdn, path, key, digest, size FROM attachment WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, i64>(4)? as u64)),
    )
    .optional()
}

pub fn mark_downloaded(db: &Connection, id: i64) -> rusqlite::Result<()> {
    db.execute("UPDATE attachment SET downloaded = 1 WHERE id = ?1", [id])
        .map(drop)
}

/// The plaintext of an encrypted attachment (IV, AES-256-CBC, HMAC-SHA256), after checking the MAC
/// and, when given, the sender's digest of the whole file.
pub fn decrypt(key: &[u8], digest: Option<&[u8]>, encrypted: &[u8], size: u64) -> Option<Vec<u8>> {
    if key.len() != 64 || encrypted.len() < 16 + 16 + 32 {
        return None;
    }
    if let Some(digest) = digest
        && !bool::from(Sha256::digest(encrypted).as_slice().ct_eq(digest))
    {
        return None;
    }
    let (signed, mac) = encrypted.split_at(encrypted.len() - 32);
    let ours = CryptographicMac::new("HmacSha256", &key[32..])
        .ok()?
        .update_and_get(signed)
        .finalize();
    if !bool::from(ours.as_slice().ct_eq(mac)) {
        return None;
    }
    let mut plaintext = aes_256_cbc_decrypt(&signed[16..], &key[..32], &signed[..16]).ok()?;
    // The file is padded to a size bucket; the pointer says how much is real.
    if (plaintext.len() as u64) < size {
        return None;
    }
    plaintext.truncate(size as usize);
    Some(plaintext)
}

/// Writes the verified encrypted file; renamed into place, so a crash never leaves half a file.
pub fn store_file(dir: &Path, id: i64, encrypted: &[u8]) -> Result<(), CoreError> {
    let io = |e: std::io::Error| CoreError::Database(format!("attachment file: {e}"));
    std::fs::create_dir_all(dir).map_err(io)?;
    let temporary = dir.join(format!("{id}.partial"));
    std::fs::write(&temporary, encrypted).map_err(io)?;
    std::fs::rename(&temporary, dir.join(id.to_string())).map_err(io)
}

pub fn read_file(dir: &Path, id: i64) -> Result<Vec<u8>, CoreError> {
    std::fs::read(dir.join(id.to_string())).map_err(|e| CoreError::Database(format!("attachment file: {e}")))
}

/// The padded plaintext size of a file, as the Swift app pads (PaddingBucket): sizes grow by 5%
/// steps from 541 bytes, so the server sees only the bucket, not the exact size.
pub fn padded_size(size: u64) -> u64 {
    let bucket = if size == 0 {
        0.0
    } else {
        ((size as f64).ln() / 1.05f64.ln()).ceil()
    };
    1.05f64.powf(bucket.max(129.0)).floor() as u64
}

/// A new attachment, encrypted for upload: key, IV, AES-256-CBC of the padded file, HMAC-SHA256; and the
/// digest of the whole, which goes into the pointer.
pub fn encrypt(plaintext: &[u8]) -> ([u8; 64], Vec<u8>, Vec<u8>) {
    use rand::{RngCore as _, TryRngCore as _, rngs::OsRng};
    let mut rng = OsRng.unwrap_err();
    let mut key = [0u8; 64];
    rng.fill_bytes(&mut key);
    let mut iv = [0u8; 16];
    rng.fill_bytes(&mut iv);
    let mut padded = plaintext.to_vec();
    padded.resize(padded_size(plaintext.len() as u64) as usize, 0);
    let mut file = iv.to_vec();
    file.extend(signal_crypto::aes_256_cbc_encrypt(&padded, &key[..32], &iv).expect("valid key and IV"));
    let mac = CryptographicMac::new("HmacSha256", &key[32..])
        .expect("valid")
        .update_and_get(&file)
        .finalize();
    file.extend(mac);
    let digest = Sha256::digest(&file).to_vec();
    (key, file, digest)
}

/// Stores a file to send as an attachment of `message`, already encrypted and kept like a downloaded one.
/// Its CDN location is set once uploaded.
pub fn save_outgoing(
    db: &Connection,
    dir: &Path,
    message: i64,
    plaintext: &[u8],
    content_type: &str,
    file_name: Option<&str>,
) -> Result<i64, CoreError> {
    let (key, file, digest) = encrypt(plaintext);
    db.execute(
        "INSERT INTO attachment (message, cdn, path, key, digest, size, content_type, file_name, downloaded)
         VALUES (?1, 3, '', ?2, ?3, ?4, ?5, ?6, 1)",
        params![
            message,
            key.as_slice(),
            digest,
            plaintext.len() as i64,
            content_type,
            file_name
        ],
    )?;
    let id = db.last_insert_rowid();
    store_file(dir, id, &file)?;
    Ok(id)
}

/// The attachments of a message to send, as pointers; those not uploaded yet have no CDN key.
pub fn outgoing(db: &Connection, message: i64) -> rusqlite::Result<Vec<(i64, AttachmentPointer)>> {
    let mut query = db.prepare(
        "SELECT id, cdn, path, key, digest, size, content_type, file_name FROM attachment WHERE message = ?1 ORDER BY id",
    )?;
    query
        .query_map([message], |r| {
            let path: String = r.get(2)?;
            Ok((
                r.get(0)?,
                AttachmentPointer {
                    cdn_number: Some(r.get(1)?),
                    cdn_key: path.strip_prefix("/attachments/").map(str::to_owned),
                    key: Some(r.get(3)?),
                    digest: Some(r.get(4)?),
                    size: Some(r.get::<_, i64>(5)? as u32),
                    content_type: Some(r.get(6)?),
                    file_name: r.get(7)?,
                    ..Default::default()
                },
            ))
        })?
        .collect()
}

pub fn mark_uploaded(db: &Connection, id: i64, cdn: u32, key: &str) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE attachment SET cdn = ?2, path = ?3 WHERE id = ?1",
        params![id, cdn, format!("/attachments/{key}")],
    )
    .map(drop)
}

#[cfg(test)]
pub(crate) mod tests {
    use signal_crypto::aes_256_cbc_encrypt;

    use super::*;

    /// What a sender uploads: IV, ciphertext and MAC, with the digest of the whole.
    pub(crate) fn encrypt(key: &[u8; 64], plaintext: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let iv = [5u8; 16];
        let mut padded = plaintext.to_vec();
        padded.resize(plaintext.len() + 100, 0);
        let mut file = iv.to_vec();
        file.extend(aes_256_cbc_encrypt(&padded, &key[..32], &iv).unwrap());
        let mac = CryptographicMac::new("HmacSha256", &key[32..])
            .unwrap()
            .update_and_get(&file)
            .finalize();
        file.extend(mac);
        let digest = Sha256::digest(&file).to_vec();
        (file, digest)
    }

    #[test]
    fn decrypts_only_verified_files() {
        let key = [3u8; 64];
        let (file, digest) = encrypt(&key, b"a photo");
        assert_eq!(decrypt(&key, Some(&digest), &file, 7).as_deref(), Some(&b"a photo"[..]));
        assert_eq!(
            decrypt(&key, None, &file, 7).as_deref(),
            Some(&b"a photo"[..]),
            "stored files are checked by MAC"
        );
        let mut tampered = file.clone();
        tampered[20] ^= 1;
        assert!(decrypt(&key, None, &tampered, 7).is_none(), "MAC");
        assert!(decrypt(&key, Some(&[0; 32]), &file, 7).is_none(), "digest");
        assert!(
            decrypt(&key, Some(&digest), &file, 10_000).is_none(),
            "claims more than the file holds"
        );
        assert!(decrypt(&[4u8; 64], None, &file, 7).is_none(), "wrong key");
    }

    #[test]
    fn pads_like_the_swift_app() {
        // From the Swift app's PaddingBucketTest.
        for (size, padded) in [
            (0, 541),
            (541, 541),
            (542, 568),
            (3_400, 3_456),
            (1_000_000, 1_041_743),
            (100_000_000, 102_224_512),
        ] {
            assert_eq!(padded_size(size), padded, "{size}");
        }
    }

    #[test]
    fn our_attachments_decrypt_like_received_ones() {
        let (key, file, digest) = super::encrypt(b"photo bytes");
        assert_eq!(file.len() as u64, 16 + (padded_size(11) / 16 + 1) * 16 + 32);
        assert_eq!(
            decrypt(&key, Some(&digest), &file, 11).as_deref(),
            Some(&b"photo bytes"[..])
        );
    }

    #[test]
    fn only_url_safe_cdn_keys() {
        let pointer = |cdn_key: &str| AttachmentPointer {
            cdn_number: Some(3),
            cdn_key: Some(cdn_key.into()),
            ..Default::default()
        };
        assert_eq!(
            cdn_path(&pointer("abc-DEF_123")),
            Some((3, "/attachments/abc-DEF_123".into()))
        );
        assert_eq!(cdn_path(&pointer("../../v1/accounts")), None);
        assert_eq!(cdn_path(&pointer("a?b")), None);
        let legacy = AttachmentPointer {
            cdn_id: Some(42),
            ..Default::default()
        };
        assert_eq!(cdn_path(&legacy), Some((0, "/attachments/42".into())));
    }
}
