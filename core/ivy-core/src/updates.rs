//! Updates to stored messages: receipts, reads on other devices, reactions, edits and deletes for
//! everyone. Each names its message by author and timestamp, and counts only when it comes from
//! someone allowed to make it.

use rusqlite::{Connection, OptionalExtension as _, params};

use crate::proto::service::{DataMessage, TypingMessage, data_message, receipt_message, sync_message, typing_message};

/// The message `author` ('' for this account) sent at `sent_at`, and its chat.
fn find(db: &Connection, author: &str, sent_at: u64) -> rusqlite::Result<Option<(i64, i64)>> {
    db.query_row(
        "SELECT id, thread FROM message WHERE author = ?1 AND sent_at = ?2",
        params![author, sent_at as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Whether `person` is in the chat: its contact, or a member of its group.
fn in_chat(db: &Connection, thread: i64, person: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM thread WHERE id = ?1 AND service_id = ?2)
             OR EXISTS (SELECT 1 FROM group_member WHERE thread = ?1 AND service_id = ?2)",
        params![thread, person],
        |r| r.get(0),
    )
}

/// Delivery and read receipts for own messages, from someone in the message's chat.
pub fn receipt(db: &Connection, from: &str, kind: receipt_message::Type, timestamps: &[u64]) -> rusqlite::Result<bool> {
    let level = match kind {
        receipt_message::Type::Delivery => 1,
        receipt_message::Type::Read | receipt_message::Type::Viewed => 2,
    };
    let mut changed = false;
    for &sent_at in timestamps {
        if let Some((message, thread)) = find(db, "", sent_at)?
            && in_chat(db, thread, from)?
        {
            changed |= db.execute(
                "UPDATE message SET receipt = ?2 WHERE id = ?1 AND receipt < ?2",
                params![message, level],
            )? == 1;
        }
    }
    Ok(changed)
}

/// Messages read on another of this account's devices: the chat's unread count drops to what came after.
pub fn read_elsewhere(db: &Connection, reads: &[sync_message::Read], own: &str) -> rusqlite::Result<bool> {
    let mut changed = false;
    for read in reads {
        let sender = crate::receive::aci_string(read.sender_aci_binary.as_deref(), read.sender_aci.as_deref());
        let Some(sender) = sender.filter(|s| s != own) else {
            continue;
        };
        if let Some((_, thread)) = find(db, &sender, read.timestamp())? {
            changed |= db.execute(
                "UPDATE thread SET unread = (SELECT count(*) FROM message WHERE thread = ?1 AND author != '' AND sent_at > ?2)
                 WHERE id = ?1 AND unread > (SELECT count(*) FROM message WHERE thread = ?1 AND author != '' AND sent_at > ?2)",
                params![thread, read.timestamp() as i64],
            )? == 1;
        }
    }
    Ok(changed)
}

/// A reaction from `reactor` ('' for this account) to a message in a chat they are in.
pub fn reaction(
    db: &Connection,
    reactor: &str,
    own: &str,
    reaction: &data_message::Reaction,
) -> rusqlite::Result<bool> {
    let target = crate::receive::aci_string(
        reaction.target_author_aci_binary.as_deref(),
        reaction.target_author_aci.as_deref(),
    );
    let Some(target) = target else { return Ok(false) };
    let target = if target == own { String::new() } else { target };
    let Some((message, thread)) = find(db, &target, reaction.timestamp())? else {
        return Ok(false);
    };
    if !reactor.is_empty() && !in_chat(db, thread, reactor)? {
        return Ok(false);
    }
    if reaction.remove() {
        return Ok(db.execute(
            "DELETE FROM reaction WHERE message = ?1 AND author = ?2",
            params![message, reactor],
        )? == 1);
    }
    // One emoji, from someone else: a short string, never a paragraph.
    let emoji = reaction.emoji().trim();
    if emoji.is_empty() || emoji.chars().count() > 8 {
        return Ok(false);
    }
    db.execute(
        "INSERT OR REPLACE INTO reaction VALUES (?1, ?2, ?3)",
        params![message, reactor, emoji],
    )?;
    Ok(true)
}

/// A delete for everyone, honored only from the message's own author. The attachments' keys go with
/// their rows, so the encrypted files left on disk can no longer be read.
pub fn delete(db: &Connection, author: &str, sent_at: u64) -> rusqlite::Result<bool> {
    let Some((message, _)) = find(db, author, sent_at)? else {
        return Ok(false);
    };
    db.execute("DELETE FROM attachment WHERE message = ?1", [message])?;
    db.execute("DELETE FROM reaction WHERE message = ?1", [message])?;
    Ok(db.execute(
        "UPDATE message SET body = '', deleted = 1 WHERE id = ?1 AND deleted = 0",
        [message],
    )? == 1)
}

/// An edit, honored only from the message's own author.
pub fn edit(db: &Connection, author: &str, sent_at: u64, new: &DataMessage) -> rusqlite::Result<bool> {
    let Some((message, _)) = find(db, author, sent_at)? else {
        return Ok(false);
    };
    Ok(db.execute(
        "UPDATE message SET body = ?2, edited = 1 WHERE id = ?1 AND deleted = 0",
        params![message, new.body.clone().unwrap_or_default()],
    )? == 1)
}

/// How long "typing" shows after the last word from its author, as in the Swift app.
pub const TYPING_SHOWN_MS: u64 = 15_000;

/// Someone in a chat started or stopped typing.
pub fn typing(db: &Connection, from: &str, typing: &TypingMessage) -> rusqlite::Result<bool> {
    let thread: Option<i64> = match &typing.group_id {
        Some(group) => db.query_row("SELECT id FROM thread WHERE group_id = ?1", [group], |r| r.get(0)),
        None => db.query_row("SELECT id FROM thread WHERE service_id = ?1", [from], |r| r.get(0)),
    }
    .optional()?;
    let Some(thread) = thread else { return Ok(false) };
    if !in_chat(db, thread, from)? {
        return Ok(false);
    }
    if typing.action() == typing_message::Action::Started {
        db.execute(
            "INSERT OR REPLACE INTO typing VALUES (?1, ?2, ?3)",
            params![thread, from, (crate::store::now_ms() + TYPING_SHOWN_MS) as i64],
        )?;
        return Ok(true);
    }
    Ok(db.execute(
        "DELETE FROM typing WHERE thread = ?1 AND author = ?2",
        params![thread, from],
    )? == 1)
}

/// Names of those typing in a chat now ('' when unknown); none when typing indicators are off.
pub fn typists(db: &Connection, thread: i64) -> rusqlite::Result<Vec<String>> {
    if !crate::account::typing_indicators(db)? {
        return Ok(Vec::new());
    }
    let mut query = db.prepare(
        "SELECT coalesce(r.name, r.e164, '') FROM typing t LEFT JOIN recipient r ON r.service_id = t.author
         WHERE t.thread = ?1 AND t.until > ?2 ORDER BY t.author",
    )?;
    query
        .query_map(params![thread, crate::store::now_ms() as i64], |r| r.get(0))?
        .collect()
}

/// A message to react to, edit or delete.
pub struct Target {
    pub thread: i64,
    /// '' for this account.
    pub author: String,
    pub sent_at: u64,
    pub deleted: bool,
    pub my_reaction: Option<String>,
}

/// Edits and deletes for everyone: own messages, up to a day old, as in the Swift app.
const CHANGE_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;

impl Target {
    pub fn changeable(&self) -> bool {
        self.author.is_empty() && !self.deleted && recent(self.sent_at)
    }
}

pub fn recent(sent_at: u64) -> bool {
    crate::store::now_ms().saturating_sub(sent_at) < CHANGE_WINDOW_MS
}

pub fn target(db: &Connection, message: i64) -> rusqlite::Result<Option<Target>> {
    db.query_row(
        "SELECT thread, author, sent_at, deleted, (SELECT emoji FROM reaction WHERE message = ?1 AND author = '')
         FROM message WHERE id = ?1",
        [message],
        |r| {
            Ok(Target {
                thread: r.get(0)?,
                author: r.get(1)?,
                sent_at: r.get::<_, i64>(2)? as u64,
                deleted: r.get(3)?,
                my_reaction: r.get(4)?,
            })
        },
    )
    .optional()
}

/// Reactions on a message: each emoji with how many reacted and whether this account did.
#[derive(uniffi::Record, Debug, PartialEq, Clone)]
pub struct ReactionCount {
    pub emoji: String,
    pub count: u32,
    pub mine: bool,
}

pub fn reactions(db: &Connection, message: i64) -> rusqlite::Result<Vec<ReactionCount>> {
    let mut query = db.prepare(
        "SELECT emoji, count(*), max(author = '') FROM reaction WHERE message = ?1 GROUP BY emoji ORDER BY count(*) DESC, emoji",
    )?;
    query
        .query_map([message], |r| {
            Ok(ReactionCount {
                emoji: r.get(0)?,
                count: r.get(1)?,
                mine: r.get(2)?,
            })
        })?
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    const OURS: &str = "00000000-0000-4000-8000-0000000000aa";
    const ALICE: &str = "00000000-0000-4000-8000-0000000000a1";
    const BOB: &str = "00000000-0000-4000-8000-0000000000b0";

    /// A chat with Bob holding one own message (sent at 10) and one of Bob's (sent at 20).
    fn chat_with_bob() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let db = db::open_core(&dir.path().join("core.sqlite"), &[4; db::KEY_SPEC_LEN]).unwrap();
        db.execute_batch(&format!(
            "INSERT INTO thread (service_id, unread) VALUES ('{BOB}', 1);
             INSERT INTO message (thread, author, sent_at, received_at, body) VALUES (1, '', 10, 10, 'mine'), (1, '{BOB}', 20, 20, 'his');"
        ))
        .unwrap();
        (dir, db)
    }

    fn row(db: &Connection, id: i64) -> (String, u8, bool, bool) {
        db.query_row(
            "SELECT body, receipt, edited, deleted FROM message WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    fn react(emoji: &str, remove: bool, author: &str, sent_at: u64) -> data_message::Reaction {
        data_message::Reaction {
            emoji: Some(emoji.into()),
            remove: Some(remove),
            target_author_aci: Some(author.into()),
            timestamp: Some(sent_at),
            ..Default::default()
        }
    }

    #[test]
    fn receipts_count_only_from_the_chat_and_never_go_back() {
        let (_dir, db) = chat_with_bob();
        assert!(!receipt(&db, ALICE, receipt_message::Type::Read, &[10]).unwrap());
        assert!(receipt(&db, BOB, receipt_message::Type::Read, &[10]).unwrap());
        assert!(!receipt(&db, BOB, receipt_message::Type::Delivery, &[10]).unwrap());
        assert_eq!(row(&db, 1).1, 2);
    }

    #[test]
    fn reactions_add_replace_and_remove() {
        let (_dir, db) = chat_with_bob();
        assert!(!reaction(&db, ALICE, OURS, &react("👍", false, OURS, 10)).unwrap());
        assert!(reaction(&db, BOB, OURS, &react("👍", false, OURS, 10)).unwrap());
        assert!(reaction(&db, "", OURS, &react("👍", false, OURS, 10)).unwrap());
        assert!(reaction(&db, BOB, OURS, &react("❤️", false, OURS, 10)).unwrap());
        let counts = |db| reactions(db, 1).unwrap();
        assert_eq!(counts(&db).len(), 2);
        assert!(reaction(&db, BOB, OURS, &react("❤️", true, OURS, 10)).unwrap());
        assert_eq!(
            counts(&db),
            vec![ReactionCount {
                emoji: "👍".into(),
                count: 1,
                mine: true
            }]
        );
        assert!(!reaction(&db, BOB, OURS, &react(&"x".repeat(9), false, OURS, 10)).unwrap());
    }

    #[test]
    fn only_the_author_deletes_or_edits() {
        let (_dir, db) = chat_with_bob();
        let new = DataMessage {
            body: Some("his, fixed".into()),
            ..Default::default()
        };
        assert!(!edit(&db, ALICE, 20, &new).unwrap());
        assert!(edit(&db, BOB, 20, &new).unwrap());
        assert_eq!(row(&db, 2), ("his, fixed".into(), 0, true, false));
        assert!(!delete(&db, ALICE, 20).unwrap());
        assert!(delete(&db, BOB, 20).unwrap());
        assert_eq!(row(&db, 2), (String::new(), 0, true, true));
        assert!(!edit(&db, BOB, 20, &new).unwrap());
    }

    #[test]
    fn reading_on_another_device_clears_unread() {
        let (_dir, db) = chat_with_bob();
        let read = sync_message::Read {
            sender_aci: Some(BOB.into()),
            timestamp: Some(20),
            ..Default::default()
        };
        assert!(read_elsewhere(&db, &[read], OURS).unwrap());
        let unread: u32 = db.query_row("SELECT unread FROM thread", [], |r| r.get(0)).unwrap();
        assert_eq!(unread, 0);
    }

    #[test]
    fn only_recent_own_messages_change_for_everyone() {
        let (_dir, db) = chat_with_bob();
        let now = crate::store::now_ms() as i64;
        db.execute("UPDATE message SET sent_at = ?1 WHERE id = 1", [now - 1000])
            .unwrap();
        assert!(target(&db, 1).unwrap().unwrap().changeable());
        assert!(!target(&db, 2).unwrap().unwrap().changeable(), "someone else's");
        db.execute("UPDATE message SET sent_at = ?1 WHERE id = 1", [now - 25 * 3600 * 1000])
            .unwrap();
        assert!(!target(&db, 1).unwrap().unwrap().changeable(), "too old");
    }

    #[test]
    fn typing_shows_for_people_in_the_chat_until_they_stop() {
        let (_dir, db) = chat_with_bob();
        let says = |action: typing_message::Action| TypingMessage {
            timestamp: Some(1),
            action: Some(action as i32),
            group_id: None,
        };
        assert!(
            !typing(&db, ALICE, &says(typing_message::Action::Started)).unwrap(),
            "no chat with Alice"
        );
        assert!(typing(&db, BOB, &says(typing_message::Action::Started)).unwrap());
        assert_eq!(typists(&db, 1).unwrap(), vec![String::new()]);
        crate::account::set_typing_indicators(&db, false).unwrap();
        assert!(typists(&db, 1).unwrap().is_empty(), "turned off on the phone");
        crate::account::set_typing_indicators(&db, true).unwrap();
        assert!(typing(&db, BOB, &says(typing_message::Action::Stopped)).unwrap());
        assert!(typists(&db, 1).unwrap().is_empty());
    }
}
