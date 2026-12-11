//! On-disk persistence for chat module state (`chat.db`).
//!
//! ## File
//!
//! Lives at `chat.db` inside the instance persistence path the host assigns
//! (`RustModuleContext::instance_persistence_path`): a SQLCipher database in
//! WAL mode. It holds the module's own tables, versioned by [`MIGRATIONS`]
//! through `PRAGMA user_version`, and the `message_store_*` tables of the
//! `message_store` crate, which keep the messages.
//!
//! ## Writes
//!
//! Each mutation writes its rows before it returns, so shutdown has nothing
//! left to write. A message goes in one transaction with its chat's row when it
//! opens or names the chat, and a deleted chat's row, messages and tombstone
//! change together. Each commit is synced to the WAL, and closing the file
//! syncs nothing: the WAL stays beside it and the next open reads it back.
//!
//! ## Privacy
//!
//! The key is derived from the instance persistence path, so the file is
//! obfuscated, not protected. That includes the account key it keeps: whoever
//! can read the file can run as the account. So the file is the owner's only
//! (mode 0600 on Unix), set before anything is written to it [G1035]; SQLite
//! gives its `-wal` and `-shm` files the database's mode.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use message_store::{Message, MessageStore, StoredMessage};
use rusqlite::config::DbConfig;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

/// The module's own tables. A change to them is a new migration appended here.
/// A database's `user_version` is how many of them it has run.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/001_app_state.sql"),
    include_str!("migrations/002_protocol.sql"),
    include_str!("migrations/003_drop_settings.sql"),
    include_str!("migrations/004_account.sql"),
];

/// Why `chat.db` did not open.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OpenError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("schema version {0} is newer than this module's {latest}", latest = MIGRATIONS.len())]
    TooNew(u32),
    #[error("cannot make it the owner's only: {0}")]
    Mode(#[from] std::io::Error),
}

/// Whether a conversation is pairwise or a group; drives the members-panel
/// affordance in the UI. Stored as the contract's `"direct"`/`"group"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ConversationKind {
    #[default]
    Direct,
    Group,
}

impl ConversationKind {
    /// The contract wire string (`"direct"` / `"group"`).
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ConversationKind::Direct => "direct",
            ConversationKind::Group => "group",
        }
    }
}

impl ToSql for ConversationKind {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.as_str()))
    }
}

impl FromSql for ConversationKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "direct" => Ok(ConversationKind::Direct),
            "group" => Ok(ConversationKind::Group),
            other => Err(FromSqlError::Other(
                format!("unknown conversation kind {other:?}").into(),
            )),
        }
    }
}

/// Per-conversation state held alongside libchat's cryptographic state.
#[derive(Debug, Clone)]
pub(crate) struct ChatSession {
    /// libchat conversation ID.
    pub chat_id: String,
    /// User-set display label. `None` falls back to `module::short_label`.
    pub nickname: Option<String>,
    /// Pairwise vs group.
    pub kind: ConversationKind,
    /// Group's shared name, `None` for a direct conversation or unnamed group.
    pub name: Option<String>,
    /// Group's shared description, `None` when unset.
    pub description: Option<String>,
    /// The protocol the conversation runs, as libchat names it.
    pub protocol: Option<String>,
    /// A direct conversation's other side: the address it was opened with, or
    /// the account of its first inbound message. `None` for a group.
    pub peer: Option<String>,
    /// From a previous session, so the client holds no conversation for it and
    /// it is kept for its history only.
    pub history_only: bool,
}

/// Everything the module persists, as read back at init.
#[derive(Debug, Default)]
pub(crate) struct AppState {
    pub chats: HashMap<String, ChatSession>,
    /// Locally-deleted convo IDs. Inbound messages for these are
    /// dropped — libchat retains the crypto state regardless.
    pub deleted: HashSet<String>,
}

/// Open `chat.db`, keyed with `key`, with every table at its latest version.
/// The file is the owner's only before SQLite writes to it.
pub(crate) fn open(path: &Path, key: &str) -> Result<Connection, OpenError> {
    owner_only(path)?;
    let mut conn = Connection::open(path)?;
    conn.pragma_update(None, "key", key)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // [G1035; Fable's row check 4] Closing it does not checkpoint. Each commit is synced to
    // the WAL already (`synchronous` is FULL, set here rather than left to the build's
    // default [Fable's ruling, D1]), so that checkpoint only moves pages into the file, and
    // its syncs are what held `_destroy` for seconds on a loaded disk. The next open reads the
    // WAL back; while the module runs SQLite still checkpoints as the WAL grows.
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    migrate(&mut conn)?;
    MessageStore::migrate(&mut conn)?;
    Ok(conn)
}

/// Creates `path` with mode 0600 when it is missing, and sets that mode when it
/// is not [G1035]. Done before SQLite opens the file, so nothing it writes is
/// ever readable by another user, and the `-wal` and `-shm` files it creates
/// take the same mode.
#[cfg(unix)]
fn owner_only(path: &Path) -> std::io::Result<()> {
    use std::fs::{OpenOptions, Permissions};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// [IMPL] Windows keeps the file under the instance directory's own ACL.
#[cfg(not(unix))]
fn owner_only(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Runs the [`MIGRATIONS`] `conn` has not run yet, in one transaction. A
/// database a newer module wrote is refused, as this one does not know its
/// tables. An up-to-date one is only read [G1035; Fable's ruling, I1]: writing
/// `user_version` again would be a synced commit that makes nothing durable.
fn migrate(conn: &mut Connection) -> Result<(), OpenError> {
    let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version as usize == MIGRATIONS.len() {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let pending = MIGRATIONS
        .get(version as usize..)
        .ok_or(OpenError::TooNew(version))?;
    for sql in pending {
        tx.execute_batch(sql)?;
    }
    tx.pragma_update(None, "user_version", MIGRATIONS.len() as u32)?;
    tx.commit()?;
    Ok(())
}

/// The persisted conversations. Their messages stay in `chat.db`, read a page
/// at a time.
pub(crate) fn load_state(conn: &Connection) -> rusqlite::Result<AppState> {
    let mut chats = HashMap::new();
    let mut stmt = conn
        .prepare("SELECT chat_id, kind, nickname, name, description, peer, protocol FROM chats")?;
    let rows = stmt.query_map([], |row| {
        Ok(ChatSession {
            chat_id: row.get(0)?,
            kind: row.get(1)?,
            nickname: row.get(2)?,
            name: row.get(3)?,
            description: row.get(4)?,
            peer: row.get(5)?,
            protocol: row.get(6)?,
            history_only: false,
        })
    })?;
    for session in rows {
        let session = session?;
        chats.insert(session.chat_id.clone(), session);
    }

    let deleted = conn
        .prepare("SELECT chat_id FROM deleted_chats")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    Ok(AppState { chats, deleted })
}

/// Write a chat's row, inserting it or replacing what it held.
pub(crate) fn save_chat(conn: &Connection, session: &ChatSession) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO chats (chat_id, kind, nickname, name, description, peer, protocol)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (chat_id) DO UPDATE SET
             kind = excluded.kind,
             nickname = excluded.nickname,
             name = excluded.name,
             description = excluded.description,
             peer = excluded.peer,
             protocol = excluded.protocol",
        params![
            session.chat_id,
            session.kind,
            session.nickname,
            session.name,
            session.description,
            session.peer,
            session.protocol,
        ],
    )?;
    Ok(())
}

/// Record a message, and write its chat's row when `session` is given, in one
/// transaction. Returns the message's seq, which the store never gives twice.
pub(crate) fn record_message(
    conn: &mut Connection,
    session: Option<&ChatSession>,
    message: &Message,
) -> rusqlite::Result<u64> {
    let tx = conn.transaction()?;
    if let Some(session) = session {
        save_chat(&tx, session)?;
    }
    let seq = MessageStore::new(&tx).record(message)?;
    tx.commit()?;
    Ok(seq as u64)
}

/// [G1035; Fable C1] Up to `limit` conversations, in the order of their row in
/// `chats`: past `after` when given. Each with the row's id, the cursor a page
/// ends on. `chats` is a rowid table that is never vacuumed, and its upsert
/// updates a row in place, so a conversation keeps its place while it exists.
pub(crate) fn conversation_page(
    conn: &Connection,
    after: Option<u64>,
    limit: usize,
) -> rusqlite::Result<Vec<(u64, String)>> {
    let after = after.map_or(0, |a| i64::try_from(a).unwrap_or(i64::MAX));
    conn.prepare("SELECT rowid, chat_id FROM chats WHERE rowid > ?1 ORDER BY rowid LIMIT ?2")?
        .query_map(params![after, limit as i64], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get(1)?))
        })?
        .collect()
}

/// Up to `limit` messages of `chat_id`, oldest first: the newest when `before`
/// is absent, else those whose seq is below it.
pub(crate) fn messages(
    conn: &Connection,
    chat_id: &str,
    before: Option<u64>,
    limit: usize,
) -> rusqlite::Result<Vec<StoredMessage>> {
    let before = before.map(|b| i64::try_from(b).unwrap_or(i64::MAX));
    MessageStore::new(conn).messages(chat_id, before, limit)
}

/// Whether `chat_id` holds a message below `seq`.
pub(crate) fn has_before(conn: &Connection, chat_id: &str, seq: u64) -> rusqlite::Result<bool> {
    Ok(!messages(conn, chat_id, Some(seq), 1)?.is_empty())
}

/// The message `seq` of `chat_id`; `None` when that conversation does not hold it.
pub(crate) fn message_at(
    conn: &Connection,
    chat_id: &str,
    seq: u64,
) -> rusqlite::Result<Option<StoredMessage>> {
    let Some(above) = seq.checked_add(1) else {
        return Ok(None);
    };
    Ok(messages(conn, chat_id, Some(above), 1)?
        .pop()
        .filter(|m| m.seq as u64 == seq))
}

/// How many messages `chat_id` holds.
pub(crate) fn count(conn: &Connection, chat_id: &str) -> rusqlite::Result<usize> {
    MessageStore::new(conn).count(chat_id)
}

/// Delete a chat and its messages, and keep its tombstone, in one transaction.
pub(crate) fn delete_chat(conn: &mut Connection, chat_id: &str) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    MessageStore::new(&tx).delete_chat(chat_id)?;
    tx.execute("DELETE FROM chats WHERE chat_id = ?1", [chat_id])?;
    tx.execute(
        "INSERT OR IGNORE INTO deleted_chats (chat_id) VALUES (?1)",
        [chat_id],
    )?;
    tx.commit()
}

/// The seed of this module's account key, `None` before the first start keeps one.
pub(crate) fn account_seed(conn: &Connection) -> rusqlite::Result<Option<[u8; 32]>> {
    conn.query_row("SELECT seed FROM account", [], |row| row.get(0))
        .optional()
}

/// Keep the seed of this module's account key. Fails when one is kept already,
/// since the account it names would be lost.
pub(crate) fn save_account_seed(conn: &Connection, seed: &[u8; 32]) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO account (id, seed) VALUES (0, ?1)", [seed])?;
    Ok(())
}

/// Mark the message `message_id` of `convo_id` delivered, and return its seq.
/// `None` when no message has that id, or it was marked already.
pub(crate) fn mark_delivered(
    conn: &Connection,
    convo_id: &str,
    message_id: &str,
) -> rusqlite::Result<Option<u64>> {
    if !MessageStore::new(conn).mark_delivered(convo_id, message_id)? {
        return Ok(None);
    }
    conn.query_row(
        "SELECT seq FROM message_store_messages WHERE convo_id = ?1 AND message_id = ?2
         ORDER BY seq DESC LIMIT 1",
        params![convo_id, message_id],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|seq| seq.map(|s| s as u64))
}

#[cfg(test)]
mod tests {
    use message_store::Direction;

    use super::*;

    const KEY: &str = "rust-chat-test";

    fn chat(chat_id: &str, kind: ConversationKind) -> ChatSession {
        ChatSession {
            chat_id: chat_id.into(),
            nickname: None,
            kind,
            name: None,
            description: None,
            protocol: None,
            peer: None,
            history_only: false,
        }
    }

    fn message(chat_id: &str, content: &str) -> Message {
        Message {
            chat_id: chat_id.into(),
            convo_id: chat_id.into(),
            direction: Direction::Received,
            sender_account: Some("raya-account".into()),
            sender_installation: Some("raya-device".into()),
            message_id: None,
            timestamp_ms: 42,
            content: content.as_bytes().to_vec(),
        }
    }

    fn user_version(conn: &Connection) -> u32 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_new_database_runs_every_migration_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        let conn = open(&path, KEY).unwrap();
        let tables: u32 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table'
                 AND name IN ('chats', 'deleted_chats')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2);
        drop(conn);

        let conn = open(&path, KEY).unwrap();
        assert_eq!(user_version(&conn), MIGRATIONS.len() as u32);
    }

    #[test]
    fn a_database_a_newer_module_wrote_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        let newer = MIGRATIONS.len() as u32 + 1;
        open(&path, KEY)
            .unwrap()
            .pragma_update(None, "user_version", newer)
            .unwrap();

        assert!(matches!(open(&path, KEY), Err(OpenError::TooNew(v)) if v == newer));
    }

    #[test]
    fn chat_db_is_encrypted_under_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        drop(open(&path, KEY).unwrap());

        let header = std::fs::read(&path).unwrap();
        assert!(!header.starts_with(b"SQLite format 3"));
        assert!(open(&path, "rust-chat-other").is_err());
        assert!(open(&path, KEY).is_ok());
    }

    #[test]
    fn the_account_seed_is_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        let seed = [7; 32];
        {
            let conn = open(&path, KEY).unwrap();
            assert_eq!(account_seed(&conn).unwrap(), None);
            save_account_seed(&conn, &seed).unwrap();
        }

        let conn = open(&path, KEY).unwrap();
        assert_eq!(account_seed(&conn).unwrap(), Some(seed));
        assert!(save_account_seed(&conn, &[8; 32]).is_err());
        assert_eq!(account_seed(&conn).unwrap(), Some(seed));
    }

    #[test]
    fn state_reads_back_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        {
            let mut conn = open(&path, KEY).unwrap();
            let group = ChatSession {
                nickname: Some("club".into()),
                name: Some("Book Club".into()),
                description: Some("Weekly reads".into()),
                protocol: Some("GroupV3".into()),
                ..chat("group", ConversationKind::Group)
            };
            save_chat(&conn, &group).unwrap();
            let direct = ChatSession {
                peer: Some("raya-account".into()),
                ..chat("direct", ConversationKind::Direct)
            };
            record_message(&mut conn, Some(&direct), &message("direct", "hi saro")).unwrap();
        }

        let state = load_state(&open(&path, KEY).unwrap()).unwrap();

        let group = &state.chats["group"];
        assert_eq!(group.kind, ConversationKind::Group);
        assert_eq!(group.nickname.as_deref(), Some("club"));
        assert_eq!(group.name.as_deref(), Some("Book Club"));
        assert_eq!(group.description.as_deref(), Some("Weekly reads"));
        assert_eq!(group.protocol.as_deref(), Some("GroupV3"));
        let direct = &state.chats["direct"];
        assert_eq!(direct.kind, ConversationKind::Direct);
        assert_eq!(direct.peer.as_deref(), Some("raya-account"));
        let conn = open(&path, KEY).unwrap();
        let read_back: Vec<_> = messages(&conn, "direct", None, 10)
            .unwrap()
            .into_iter()
            .map(|m| (m.message.direction, m.message.content, m.message.sender_account))
            .collect();
        assert_eq!(
            read_back,
            [(Direction::Received, b"hi saro".to_vec(), Some("raya-account".into()))]
        );
    }

    #[test]
    fn closing_chat_db_syncs_nothing_and_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        {
            let mut conn = open(&path, KEY).unwrap();
            // FULL: each commit is synced to the WAL, so the close has nothing to make durable.
            let synchronous: u32 =
                conn.pragma_query_value(None, "synchronous", |row| row.get(0)).unwrap();
            assert_eq!(synchronous, 2);
            record_message(&mut conn, Some(&chat("a", ConversationKind::Direct)), &message("a", "hi")).unwrap();
        }
        // A checkpoint at the close would have removed the WAL.
        assert!(std::fs::metadata(dir.path().join("chat.db-wal")).unwrap().len() > 0);

        let conn = open(&path, KEY).unwrap();
        assert_eq!(count(&conn, "a").unwrap(), 1);
    }

    /// [G1035; Fable's ruling, I1] Opening an up-to-date database writes nothing,
    /// so the start commits and syncs nothing. The control writes the same
    /// `user_version` again, which is what the open did before: the WAL grows.
    #[test]
    fn opening_an_up_to_date_chat_db_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        let wal = || std::fs::metadata(dir.path().join("chat.db-wal")).unwrap().len();
        drop(open(&path, KEY).unwrap());
        let migrated = wal();

        drop(open(&path, KEY).unwrap());
        assert_eq!(wal(), migrated);

        let conn = open(&path, KEY).unwrap();
        conn.pragma_update(None, "user_version", MIGRATIONS.len() as u32).unwrap();
        drop(conn);
        assert!(wal() > migrated, "the control did not grow the WAL");
    }

    #[test]
    fn a_message_is_found_by_its_seq_in_its_own_chat_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open(&dir.path().join("chat.db"), KEY).unwrap();
        let a = record_message(&mut conn, Some(&chat("a", ConversationKind::Direct)), &message("a", "one")).unwrap();
        let b = record_message(&mut conn, Some(&chat("b", ConversationKind::Direct)), &message("b", "two")).unwrap();

        assert_eq!(message_at(&conn, "a", a).unwrap().map(|m| m.seq as u64), Some(a));
        assert!(message_at(&conn, "a", b).unwrap().is_none());
        assert!(message_at(&conn, "b", a).unwrap().is_none());
        assert!(message_at(&conn, "a", u64::MAX).unwrap().is_none());
        assert!(has_before(&conn, "b", b + 1).unwrap());
        assert!(!has_before(&conn, "b", b).unwrap());
        assert_eq!(count(&conn, "a").unwrap(), 1);
    }

    #[test]
    fn conversations_keep_their_place_when_their_row_changes() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("chat.db"), KEY).unwrap();
        for id in ["a", "b", "c"] {
            save_chat(&conn, &chat(id, ConversationKind::Direct)).unwrap();
        }
        let before = conversation_page(&conn, None, 10).unwrap();

        save_chat(
            &conn,
            &ChatSession {
                nickname: Some("renamed".into()),
                ..chat("a", ConversationKind::Direct)
            },
        )
        .unwrap();

        assert_eq!(conversation_page(&conn, None, 10).unwrap(), before);
        let ids: Vec<_> = before.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        let past_first = conversation_page(&conn, Some(before[0].0), 1).unwrap();
        assert_eq!(past_first, [before[1].clone()]);
    }

    #[cfg(unix)]
    #[test]
    fn chat_db_is_the_owners_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let mode = |name: &str| {
            std::fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        let path = dir.path().join("chat.db");
        let mut conn = open(&path, KEY).unwrap();
        record_message(&mut conn, Some(&chat("a", ConversationKind::Direct)), &message("a", "hi")).unwrap();
        assert_eq!(mode("chat.db"), 0o600);
        assert_eq!(mode("chat.db-wal"), 0o600);
        drop(conn);

        let older = dir.path().join("older.db");
        std::fs::write(&older, b"").unwrap();
        std::fs::set_permissions(&older, std::fs::Permissions::from_mode(0o644)).unwrap();
        drop(open(&older, KEY).unwrap());
        assert_eq!(mode("older.db"), 0o600);
    }

    #[test]
    fn a_deleted_chat_leaves_only_its_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open(&dir.path().join("chat.db"), KEY).unwrap();
        let direct = chat("direct", ConversationKind::Direct);
        record_message(&mut conn, Some(&direct), &message("direct", "hi saro")).unwrap();

        delete_chat(&mut conn, "direct").unwrap();

        let state = load_state(&conn).unwrap();
        assert!(state.chats.is_empty());
        assert!(state.deleted.contains("direct"));
        assert!(MessageStore::new(&conn)
            .messages("direct", None, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn conversation_kind_uses_contract_strings() {
        assert_eq!(ConversationKind::Direct.as_str(), "direct");
        assert_eq!(ConversationKind::Group.as_str(), "group");
    }
}
