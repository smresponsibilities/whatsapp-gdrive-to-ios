//! Converts Android `msgstore.db` (chat, jid, message, message_media, quoted
//! messages, reactions, @lid mapping) into an iOS CoreData
//! `ChatStorage.sqlite` schema (ZWACHATSESSION, ZWAMESSAGE, ZWAMEDIAITEM),
//! adjusting Unix timestamps (1970) to Apple CoreData timestamps (2001).

use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const COREDATA_EPOCH_OFFSET: f64 = 978_307_200.0;

#[derive(Error, Debug)]
pub enum SchemaError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Android msgstore.db not found: {0}")]
    MissingSource(PathBuf),
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ConversionReport {
    pub chats_migrated: usize,
    pub messages_migrated: usize,
    pub media_rows_detected: usize,
    pub media_migrated: usize,
    pub replies_linked: usize,
    pub reactions_migrated: usize,
    pub lids_resolved: usize,
    pub dry_run: bool,
}

pub fn unix_ms_to_coredata(unix_ms: i64) -> f64 {
    (unix_ms as f64 / 1000.0) - COREDATA_EPOCH_OFFSET
}

/// Looks a column up via `PRAGMA table_info`, so WhatsApp schema variations
/// across Android versions do not crash the conversion.
fn has_column(conn: &Connection, table: &str, col: &str) -> Result<bool, SchemaError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for c in cols {
        if c? == col {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_table(conn: &Connection, table: &str) -> Result<bool, SchemaError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        params![table],
        |r| r.get(0),
    )?;
    Ok(exists)
}

/// Resolves `@lid` JIDs to phone-number JIDs when Android's `jid_map` table is
/// present. Older/minimal msgstores simply get an empty map.
pub fn load_lid_map(src: &Connection) -> Result<HashMap<String, String>, SchemaError> {
    let mut map = HashMap::new();
    if !has_table(src, "jid_map")? || !has_table(src, "jid")? {
        return Ok(map);
    }
    let mut stmt = src.prepare(
        "SELECT lid.raw_string, phone.raw_string
         FROM jid_map m
         JOIN jid lid ON m.lid_row_id = lid._id
         JOIN jid phone ON m.jid_row_id = phone._id",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (lid, phone) = row?;
        map.insert(lid, phone);
    }
    Ok(map)
}

/// Loads `(child_key_id -> quoted_parent_key_id)` when `message_quoted` is
/// present.
pub fn load_reply_links(src: &Connection) -> Result<HashMap<String, String>, SchemaError> {
    let mut links = HashMap::new();
    if !has_table(src, "message_quoted")? || !has_table(src, "message")? {
        return Ok(links);
    }
    let mut stmt = src.prepare(
        "SELECT m.key_id, q.key_id
         FROM message_quoted q
         JOIN message m ON q.message_row_id = m._id
         WHERE m.key_id IS NOT NULL AND q.key_id IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (child_id, parent_id) = row?;
        links.insert(child_id, parent_id);
    }
    Ok(links)
}

/// Loads `(target_message_key_id -> emoji)` when `message_add_on` +
/// `message_add_on_reaction` exist.
pub fn load_reactions(src: &Connection) -> Result<HashMap<String, String>, SchemaError> {
    let mut out = HashMap::new();
    if !has_table(src, "message_add_on")? || !has_table(src, "message_add_on_reaction")? {
        return Ok(out);
    }
    let mut stmt = src.prepare(
        "SELECT m.key_id, r.reaction
         FROM message_add_on a
         JOIN message_add_on_reaction r ON r.message_add_on_row_id = a._id
         JOIN message m ON a.parent_message_row_id = m._id
         WHERE m.key_id IS NOT NULL AND r.reaction IS NOT NULL AND r.reaction != ''",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (msg_key, emoji) = row?;
        out.insert(msg_key, emoji);
    }
    Ok(out)
}

fn read_primary_key_state(
    conn: &Connection,
    entity_name: &str,
    table: &str,
) -> Result<(i64, i64), SchemaError> {
    if has_table(conn, "Z_PRIMARYKEY")? {
        if let Ok((ent, max_pk)) = conn.query_row(
            "SELECT COALESCE(Z_ENT, 0), COALESCE(Z_MAX, 0) FROM Z_PRIMARYKEY WHERE Z_NAME = ?1",
            params![entity_name],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ) {
            return Ok((ent, max_pk));
        }
    }
    let fallback_max: i64 = conn
        .query_row(
            &format!("SELECT COALESCE(MAX(Z_PK), 0) FROM {table}"),
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok((0, fallback_max))
}

fn update_primary_key_max(
    conn: &Connection,
    entity_name: &str,
    new_max: i64,
) -> Result<(), SchemaError> {
    if has_table(conn, "Z_PRIMARYKEY")? {
        conn.execute(
            "UPDATE Z_PRIMARYKEY SET Z_MAX = ?1 WHERE Z_NAME = ?2 AND COALESCE(Z_MAX, 0) < ?1",
            params![new_max, entity_name],
        )?;
    }
    Ok(())
}

/// Syncs `Z_PRIMARYKEY.Z_MAX`, `Z_ENT`/`Z_OPT`, and chat summary counters
/// (`ZMESSAGECOUNTER`, `ZLASTMESSAGEDATE`, `ZLASTMESSAGE`) after conversion
/// into an existing iOS CoreData template.
pub fn finalize_coredata_metadata(dst: &Connection) -> Result<(), SchemaError> {
    let has_last_msg = has_column(dst, "ZWACHATSESSION", "ZLASTMESSAGE")?;
    let has_msg_counter = has_column(dst, "ZWACHATSESSION", "ZMESSAGECOUNTER")?;
    let has_last_date = has_column(dst, "ZWACHATSESSION", "ZLASTMESSAGEDATE")?;

    if has_msg_counter {
        dst.execute(
            "UPDATE ZWACHATSESSION SET ZMESSAGECOUNTER = (
                SELECT COUNT(*) FROM ZWAMESSAGE m WHERE m.ZCHATSESSION = ZWACHATSESSION.Z_PK
            )",
            [],
        )?;
    }
    if has_last_date {
        dst.execute(
            "UPDATE ZWACHATSESSION SET ZLASTMESSAGEDATE = COALESCE((
                SELECT MAX(m.ZMESSAGEDATE) FROM ZWAMESSAGE m WHERE m.ZCHATSESSION = ZWACHATSESSION.Z_PK
            ), ZLASTMESSAGEDATE)",
            [],
        )?;
    }
    if has_last_msg {
        dst.execute(
            "UPDATE ZWACHATSESSION SET ZLASTMESSAGE = (
                SELECT MAX(m.Z_PK) FROM ZWAMESSAGE m WHERE m.ZCHATSESSION = ZWACHATSESSION.Z_PK
            )",
            [],
        )?;
    }

    for (entity, table) in [
        ("WAChatSession", "ZWACHATSESSION"),
        ("WAMessage", "ZWAMESSAGE"),
        ("WAMediaItem", "ZWAMEDIAITEM"),
    ] {
        let (ent, _) = read_primary_key_state(dst, entity, table)?;
        if ent > 0 && has_column(dst, table, "Z_ENT")? {
            dst.execute(
                &format!("UPDATE {table} SET Z_ENT = ?1 WHERE Z_ENT IS NULL OR Z_ENT = 0"),
                params![ent],
            )?;
        }
        if has_column(dst, table, "Z_OPT")? {
            dst.execute(
                &format!("UPDATE {table} SET Z_OPT = 1 WHERE Z_OPT IS NULL OR Z_OPT = 0"),
                [],
            )?;
        }
        let max_pk: i64 = dst
            .query_row(
                &format!("SELECT COALESCE(MAX(Z_PK), 0) FROM {table}"),
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        update_primary_key_max(dst, entity, max_pk)?;
    }

    Ok(())
}

/// Converts `android_db_path` into a copy of `template_ios_db` (if provided) so
/// CoreData metadata tables (`Z_METADATA`, `Z_MODELCACHE`, `Z_PRIMARYKEY`) are
/// preserved intact. Without a template this behaves exactly like
/// `convert_msgstore_to_ios`.
pub fn convert_msgstore_with_template(
    android_db_path: &Path,
    template_ios_db: Option<&Path>,
    ios_db_path: &Path,
    dry_run: bool,
) -> Result<ConversionReport, SchemaError> {
    if !dry_run {
        if let Some(tpl) = template_ios_db {
            std::fs::copy(tpl, ios_db_path).map_err(|e| {
                SchemaError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        }
    }
    let report = convert_msgstore_to_ios(android_db_path, ios_db_path, dry_run)?;
    if !dry_run {
        let dst = Connection::open(ios_db_path)?;
        finalize_coredata_metadata(&dst)?;
    }
    Ok(report)
}

pub fn init_ios_schema(conn: &Connection) -> Result<(), SchemaError> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS ZWACHATSESSION (
            Z_PK INTEGER PRIMARY KEY AUTOINCREMENT,
            ZCONTACTJID TEXT UNIQUE,
            ZPARTNERNAME TEXT,
            ZARCHIVED INTEGER DEFAULT 0,
            ZMESSAGECOUNTER INTEGER DEFAULT 0,
            ZLASTMESSAGEDATE REAL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS ZWAMESSAGE (
            Z_PK INTEGER PRIMARY KEY AUTOINCREMENT,
            ZCHATSESSION INTEGER,
            ZFROMJID TEXT,
            ZISFROMME INTEGER,
            ZTEXT TEXT,
            ZMESSAGEDATE REAL,
            ZSTANZAID TEXT,
            ZMESSAGETYPE INTEGER DEFAULT 0,
            ZSORT INTEGER DEFAULT 0,
            ZMEDIAITEM INTEGER,
            ZPARENTMESSAGE INTEGER,
            ZREACTIONTEXT TEXT
        );
        CREATE TABLE IF NOT EXISTS ZWAMEDIAITEM (
            Z_PK INTEGER PRIMARY KEY AUTOINCREMENT,
            ZMEDIALOCALPATH TEXT,
            ZTITLE TEXT,
            ZFILESIZE INTEGER DEFAULT 0
        );
        ",
    )?;
    Ok(())
}

pub fn convert_msgstore_to_ios(
    android_db_path: &Path,
    ios_db_path: &Path,
    dry_run: bool,
) -> Result<ConversionReport, SchemaError> {
    if !android_db_path.is_file() {
        return Err(SchemaError::MissingSource(android_db_path.to_path_buf()));
    }
    let src = Connection::open(android_db_path)?;

    // Optional Android columns fall back to sane defaults instead of erroring.
    let subject_expr = if has_column(&src, "chat", "subject")? {
        "COALESCE(c.subject, j.raw_string)"
    } else {
        "j.raw_string"
    };
    let archived_expr = if has_column(&src, "chat", "archived")? {
        "COALESCE(c.archived, 0)"
    } else {
        "0"
    };
    let msg_type_expr = if has_column(&src, "message", "message_type")? {
        "COALESCE(message_type, 0)"
    } else {
        "0"
    };
    let key_id_expr = if has_column(&src, "message", "key_id")? {
        "COALESCE(key_id, '')"
    } else {
        "''"
    };
    let text_expr = if has_column(&src, "message", "text_data")? {
        "text_data"
    } else {
        "NULL"
    };

    let chat_sql = format!(
        "SELECT c._id, j.raw_string, {subject_expr}, {archived_expr}
         FROM chat c JOIN jid j ON c.jid_row_id = j._id"
    );
    let mut chat_stmt = src.prepare(&chat_sql)?;
    let chats: Vec<(i64, String, String, i64)> = chat_stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let msg_sql = format!(
        "SELECT chat_row_id, from_me, {key_id_expr}, timestamp, {text_expr}, {msg_type_expr}
         FROM message ORDER BY timestamp ASC"
    );
    let mut msg_stmt = src.prepare(&msg_sql)?;
    let messages: Vec<(i64, i64, String, i64, Option<String>, i64)> = msg_stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let media_rows_detected = messages.iter().filter(|m| m.5 != 0).count();

    // Media rows: message_media -> ZWAMEDIAITEM. Skipped entirely when the
    // Android schema predates the table or lacks the join columns.
    let mut media_rows: Vec<(Option<String>, String, i64)> = Vec::new();
    if has_column(&src, "message_media", "message_row_id")?
        && has_column(&src, "message_media", "file_path")?
        && has_column(&src, "message", "_id")?
        && has_column(&src, "message", "key_id")?
    {
        let size_expr = if has_column(&src, "message_media", "file_size")? {
            "COALESCE(file_size, 0)"
        } else {
            "0"
        };
        let mut media_stmt = src.prepare(&format!(
            "SELECT m.key_id, mm.file_path, {size_expr}
             FROM message_media mm
             JOIN message m ON mm.message_row_id = m._id
             WHERE mm.file_path IS NOT NULL"
        ))?;
        media_rows = media_stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
    }

    // Android auxiliary tables: @lid mapping, reply links, reactions. All
    // guarded so older/minimal msgstores simply skip them.
    let lid_map = load_lid_map(&src)?;
    let reply_links = load_reply_links(&src)?;
    let reactions = load_reactions(&src)?;

    let mut media_migrated = 0usize;
    let mut replies_linked = 0usize;
    let mut reactions_migrated = 0usize;
    let mut lids_resolved = 0usize;

    if !dry_run {
        let mut dst = Connection::open(ios_db_path)?;
        init_ios_schema(&dst)?;
        let tx = dst.transaction()?;

        // Real iPhone ChatStorage templates vary: guard every optional column
        // so --template never crashes on a database lacking, e.g., ZREACTIONTEXT.
        let has_parent_col = has_column(&tx, "ZWAMESSAGE", "ZPARENTMESSAGE")?;
        let has_reaction_col = has_column(&tx, "ZWAMESSAGE", "ZREACTIONTEXT")?;
        let has_media_message = has_column(&tx, "ZWAMEDIAITEM", "ZMESSAGE")?;
        let has_session_type = has_column(&tx, "ZWACHATSESSION", "ZSESSIONTYPE")?;

        let mut chat_map = HashMap::new();
        for (old_id, jid, name, archived) in &chats {
            // @lid JIDs map to phone-number JIDs when the mapping is present.
            let resolved_jid = if let Some(phone) = lid_map.get(jid) {
                lids_resolved += 1;
                phone.clone()
            } else {
                jid.clone()
            };
            if has_session_type {
                let session_type = if resolved_jid.ends_with("@g.us") {
                    1
                } else {
                    0
                };
                tx.execute(
                    "INSERT OR IGNORE INTO ZWACHATSESSION
                     (ZCONTACTJID, ZPARTNERNAME, ZARCHIVED, ZSESSIONTYPE)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![resolved_jid, name, archived, session_type],
                )?;
            } else {
                tx.execute(
                    "INSERT OR IGNORE INTO ZWACHATSESSION (ZCONTACTJID, ZPARTNERNAME, ZARCHIVED)
                     VALUES (?1, ?2, ?3)",
                    params![resolved_jid, name, archived],
                )?;
            }
            let pk: i64 = tx.query_row(
                "SELECT Z_PK FROM ZWACHATSESSION WHERE ZCONTACTJID = ?1",
                params![resolved_jid],
                |r| r.get(0),
            )?;
            chat_map.insert(*old_id, pk);
        }

        // Track message PKs by stanza id so ZWAMEDIAITEM.ZMESSAGE back-pointers
        // can be set when the template has that column.
        let mut message_pks = HashMap::<String, i64>::new();
        let mut sorts = HashMap::<i64, i64>::new();
        for (chat_row_id, from_me, key_id, ts_ms, text_data, msg_type) in &messages {
            let Some(&session_pk) = chat_map.get(chat_row_id) else {
                continue;
            };
            let sort = sorts.entry(session_pk).or_insert(0);
            *sort += 1;
            tx.execute(
                "INSERT INTO ZWAMESSAGE
                 (ZCHATSESSION, ZISFROMME, ZTEXT, ZMESSAGEDATE, ZSTANZAID, ZMESSAGETYPE, ZSORT)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    session_pk,
                    from_me,
                    text_data,
                    unix_ms_to_coredata(*ts_ms),
                    key_id,
                    msg_type,
                    *sort
                ],
            )?;
            if let Some(kid) = key_id {
                if !kid.is_empty() {
                    message_pks.insert(kid.clone(), tx.last_insert_rowid());
                }
            }
        }

        // Media items: ZWAMEDIAITEM row per message_media, linked via
        // ZWAMESSAGE.ZMEDIAITEM. ZMEDIALOCALPATH uses the iOS-side relative
        // path "Message/Media/<basename>" that inject stages files at.
        let mut used_names = HashMap::<String, i64>::new();
        for (key_id, file_path, file_size) in &media_rows {
            let base = file_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(file_path)
                .to_string();
            let n = used_names.entry(base.clone()).or_insert(0);
            *n += 1;
            let rel = if *n == 1 {
                format!("Message/Media/{base}")
            } else {
                format!("Message/Media/{base}_{n}")
            };
            // Populate the ZWAMEDIAITEM.ZMESSAGE back-pointer when the
            // template has that column so the CoreData relationship is intact.
            let zmessage_pk: Option<i64> = if has_media_message {
                key_id
                    .as_deref()
                    .filter(|kid| !kid.is_empty())
                    .and_then(|kid| message_pks.get(kid).copied())
            } else {
                None
            };
            if let Some(mpk) = zmessage_pk {
                tx.execute(
                    "INSERT INTO ZWAMEDIAITEM (ZMEDIALOCALPATH, ZTITLE, ZFILESIZE, ZMESSAGE)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![rel, base, file_size, mpk],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO ZWAMEDIAITEM (ZMEDIALOCALPATH, ZTITLE, ZFILESIZE)
                     VALUES (?1, ?2, ?3)",
                    params![rel, base, file_size],
                )?;
            }
            let media_pk = tx.last_insert_rowid();
            media_migrated += 1;
            if let Some(kid) = key_id {
                if !kid.is_empty() {
                    tx.execute(
                        "UPDATE ZWAMESSAGE SET ZMEDIAITEM = ?1
                         WHERE ZSTANZAID = ?2 AND ZMEDIAITEM IS NULL",
                        params![media_pk, kid],
                    )?;
                }
            }
        }

        // Replies: point the child message's ZPARENTMESSAGE at its quoted
        // parent, matched by stanza id. Only when the template has the column.
        if has_parent_col {
            for (child_key, parent_key) in &reply_links {
                let updated = tx.execute(
                    "UPDATE ZWAMESSAGE
                     SET ZPARENTMESSAGE = (SELECT Z_PK FROM ZWAMESSAGE WHERE ZSTANZAID = ?1)
                     WHERE ZSTANZAID = ?2",
                    params![parent_key, child_key],
                )?;
                if updated > 0 {
                    replies_linked += 1;
                }
            }
        }

        // Reactions: stamp the emoji on the target message. Real iOS
        // templates often lack ZREACTIONTEXT; skip instead of crashing.
        if has_reaction_col {
            for (target_key, emoji) in &reactions {
                let updated = tx.execute(
                    "UPDATE ZWAMESSAGE SET ZREACTIONTEXT = ?1 WHERE ZSTANZAID = ?2",
                    params![emoji, target_key],
                )?;
                if updated > 0 {
                    reactions_migrated += 1;
                }
            }
        }
        tx.commit()?;
    }

    Ok(ConversionReport {
        chats_migrated: chats.len(),
        messages_migrated: messages.len(),
        media_rows_detected,
        media_migrated,
        replies_linked,
        reactions_migrated,
        lids_resolved,
        dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = format!("wag2i_schema_{name}_{}_{}.sqlite", std::process::id(), n);
        std::env::temp_dir().join(file)
    }

    #[test]
    fn epoch_conversion() {
        assert!((unix_ms_to_coredata(978_307_200_000) - 0.0).abs() < 1e-6);
        assert!((unix_ms_to_coredata(0) + 978_307_200.0).abs() < 1e-6);
    }

    #[test]
    fn dry_run_reports_counts_without_creating_output() {
        let src_path = temp_path("dry_src");
        let dst_path = temp_path("dry_dst");
        let src = Connection::open(&src_path).unwrap();
        src.execute_batch(
            "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
             CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER, subject TEXT, archived INTEGER);
             CREATE TABLE message (chat_row_id INTEGER, from_me INTEGER, key_id TEXT,
                                   timestamp INTEGER, text_data TEXT, message_type INTEGER);
             INSERT INTO jid VALUES (1, '15550001111@s.whatsapp.net');
             INSERT INTO chat VALUES (10, 1, 'Alice', 0);
             INSERT INTO message VALUES (10, 0, 'K1', 1700000000000, 'hi', 0);",
        )
        .unwrap();
        drop(src);

        let report = convert_msgstore_to_ios(&src_path, &dst_path, true).unwrap();
        assert_eq!(report.chats_migrated, 1);
        assert_eq!(report.messages_migrated, 1);
        assert_eq!(report.media_migrated, 0);
        assert_eq!(report.replies_linked, 0);
        assert_eq!(report.reactions_migrated, 0);
        assert_eq!(report.lids_resolved, 0);
        assert!(report.dry_run);
        assert!(
            !dst_path.exists(),
            "dry run must not create the output file"
        );
        let _ = std::fs::remove_file(src_path);
    }

    #[test]
    fn converts_and_checks_sort_order() {
        let src_path = temp_path("src");
        let dst_path = temp_path("dst");
        let src = Connection::open(&src_path).unwrap();
        src.execute_batch(
            "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
             CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER, subject TEXT, archived INTEGER);
             CREATE TABLE message (_id INTEGER PRIMARY KEY, chat_row_id INTEGER, from_me INTEGER,
                                   key_id TEXT, timestamp INTEGER, text_data TEXT, message_type INTEGER);
             CREATE TABLE message_media (_id INTEGER PRIMARY KEY, message_row_id INTEGER,
                                         file_path TEXT, file_size INTEGER);
             INSERT INTO jid VALUES (1, '15550001111@s.whatsapp.net'), (2, 'group123@g.us');
             INSERT INTO chat VALUES (10, 1, 'Alice', 0), (20, 2, NULL, 1);
             INSERT INTO message VALUES (1, 10, 0, 'K1', 1700000000000, 'hi', 0),
                                        (2, 10, 1, 'K2', 1700000005000, NULL, 1),
                                        (3, 20, 1, 'K3', 1700000010000, 'yo', 0);
             INSERT INTO message_media
                 VALUES (1, 2, 'WhatsApp/Media/WhatsApp Images/IMG-1001.jpg', 12345);",
        )
        .unwrap();
        drop(src);

        let report = convert_msgstore_to_ios(&src_path, &dst_path, false).unwrap();
        assert_eq!(report.chats_migrated, 2);
        assert_eq!(report.messages_migrated, 3);
        assert_eq!(report.media_rows_detected, 1);
        assert_eq!(report.media_migrated, 1);
        assert_eq!(report.replies_linked, 0);
        assert_eq!(report.reactions_migrated, 0);
        assert_eq!(report.lids_resolved, 0);
        assert!(!report.dry_run);
        assert!(dst_path.exists());

        let ios = Connection::open(&dst_path).unwrap();
        let chat_count: i64 = ios
            .query_row("SELECT COUNT(*) FROM ZWACHATSESSION", [], |r| r.get(0))
            .unwrap();
        assert_eq!(chat_count, 2);
        let msg_count: i64 = ios
            .query_row("SELECT COUNT(*) FROM ZWAMESSAGE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg_count, 3);

        let media_count: i64 = ios
            .query_row("SELECT COUNT(*) FROM ZWAMEDIAITEM", [], |r| r.get(0))
            .unwrap();
        assert_eq!(media_count, 1);
        let local: String = ios
            .query_row("SELECT ZMEDIALOCALPATH FROM ZWAMEDIAITEM", [], |r| r.get(0))
            .unwrap();
        assert_eq!(local, "Message/Media/IMG-1001.jpg");
        let size: i64 = ios
            .query_row("SELECT ZFILESIZE FROM ZWAMEDIAITEM", [], |r| r.get(0))
            .unwrap();
        assert_eq!(size, 12345);
        let linked: Option<i64> = ios
            .query_row(
                "SELECT ZMEDIAITEM FROM ZWAMESSAGE WHERE ZSTANZAID = 'K2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(linked.is_some(), "media message must link to ZWAMEDIAITEM");

        // ZSORT must start at 1 and increase strictly per chat session.
        let sorts = ios
            .prepare("SELECT ZCHATSESSION, ZSORT FROM ZWAMESSAGE ORDER BY ZCHATSESSION, ZSORT")
            .unwrap()
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut last = HashMap::<i64, i64>::new();
        for (session, sort) in sorts {
            let expected = last.entry(session).and_modify(|s| *s += 1).or_insert(1);
            assert_eq!(sort, *expected);
        }

        drop(ios);
        let _ = std::fs::remove_file(src_path);
        let _ = std::fs::remove_file(dst_path);
    }

    #[test]
    fn links_replies_reactions_and_lids() {
        let src_path = temp_path("parity_src");
        let dst_path = temp_path("parity_dst");
        let src = Connection::open(&src_path).unwrap();
        src.execute_batch(
            "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
             CREATE TABLE jid_map (_id INTEGER PRIMARY KEY, lid_row_id INTEGER, jid_row_id INTEGER);
             CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER, subject TEXT, archived INTEGER);
             CREATE TABLE message (_id INTEGER PRIMARY KEY, chat_row_id INTEGER, from_me INTEGER,
                                   key_id TEXT, timestamp INTEGER, text_data TEXT, message_type INTEGER);
             CREATE TABLE message_quoted (_id INTEGER PRIMARY KEY, message_row_id INTEGER, key_id TEXT);
             CREATE TABLE message_add_on (_id INTEGER PRIMARY KEY, parent_message_row_id INTEGER);
             CREATE TABLE message_add_on_reaction (_id INTEGER PRIMARY KEY, message_add_on_row_id INTEGER,
                                                   reaction TEXT);
             INSERT INTO jid VALUES (1, '15550001111@s.whatsapp.net'),
                                    (2, '15550001111.0:123@lid'),
                                    (3, '15550001111.0:123@lid');
             INSERT INTO jid_map VALUES (1, 2, 1);
             INSERT INTO chat VALUES (10, 3, 'Chat', 0);
             INSERT INTO message VALUES (1, 10, 0, 'K1', 1700000000000, 'parent', 0),
                                        (2, 10, 1, 'K2', 1700000005000, 'reply', 0),
                                        (3, 10, 0, 'K3', 1700000010000, 'reacted', 0);
             INSERT INTO message_quoted VALUES (1, 2, 'K1');
             INSERT INTO message_add_on VALUES (1, 3);
             INSERT INTO message_add_on_reaction VALUES (1, 1, '👍');",
        )
        .unwrap();
        drop(src);

        let report = convert_msgstore_to_ios(&src_path, &dst_path, false).unwrap();
        assert_eq!(report.lids_resolved, 1);
        assert_eq!(report.replies_linked, 1);
        assert_eq!(report.reactions_migrated, 1);

        let ios = Connection::open(&dst_path).unwrap();
        let chat_jid: String = ios
            .query_row("SELECT ZCONTACTJID FROM ZWACHATSESSION", [], |r| r.get(0))
            .unwrap();
        assert_eq!(chat_jid, "15550001111@s.whatsapp.net");

        let parent_pk: i64 = ios
            .query_row(
                "SELECT Z_PK FROM ZWAMESSAGE WHERE ZSTANZAID = 'K1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let child_parent: Option<i64> = ios
            .query_row(
                "SELECT ZPARENTMESSAGE FROM ZWAMESSAGE WHERE ZSTANZAID = 'K2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(child_parent, Some(parent_pk));

        let emoji: String = ios
            .query_row(
                "SELECT ZREACTIONTEXT FROM ZWAMESSAGE WHERE ZSTANZAID = 'K3'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(emoji, "👍");

        drop(ios);
        let _ = std::fs::remove_file(src_path);
        let _ = std::fs::remove_file(dst_path);
    }

    #[test]
    fn tolerates_minimal_android_schema() {
        // Older msgstores without subject/archived/key_id/text_data/message_type.
        let src_path = temp_path("min_src");
        let dst_path = temp_path("min_dst");
        let src = Connection::open(&src_path).unwrap();
        src.execute_batch(
            "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
             CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER);
             CREATE TABLE message (chat_row_id INTEGER, from_me INTEGER, timestamp INTEGER);
             INSERT INTO jid VALUES (1, 'legacy@s.whatsapp.net');
             INSERT INTO chat VALUES (1, 1);
             INSERT INTO message VALUES (1, 1, 1000);",
        )
        .unwrap();
        drop(src);

        let report = convert_msgstore_to_ios(&src_path, &dst_path, false).unwrap();
        assert_eq!(report.chats_migrated, 1);
        assert_eq!(report.messages_migrated, 1);
        assert_eq!(report.media_rows_detected, 0);
        assert_eq!(report.media_migrated, 0);
        assert!(dst_path.exists());

        let _ = std::fs::remove_file(src_path);
        let _ = std::fs::remove_file(dst_path);
    }

    #[test]
    fn missing_source_is_reported_cleanly() {
        let nonexistent = temp_path("missing");
        let err = convert_msgstore_to_ios(&nonexistent, &nonexistent, true).unwrap_err();
        assert!(matches!(err, SchemaError::MissingSource(_)));
    }

    #[test]
    fn template_without_reaction_column_succeeds() {
        // A realistic iOS template: no ZPARENTMESSAGE / ZREACTIONTEXT on
        // ZWAMESSAGE, but ZSESSIONTYPE on ZWACHATSESSION and ZMESSAGE on
        // ZWAMEDIAITEM. Conversion must not emit any SQL errors and must set
        // the columns it can.
        let src_path = temp_path("real_src");
        let tpl_path = temp_path("real_tpl");
        let out_path = temp_path("real_out");

        let src = Connection::open(&src_path).unwrap();
        src.execute_batch(
            "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
             CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER, subject TEXT, archived INTEGER);
             CREATE TABLE message (_id INTEGER PRIMARY KEY, chat_row_id INTEGER, from_me INTEGER,
                                   key_id TEXT, timestamp INTEGER, text_data TEXT, message_type INTEGER);
             CREATE TABLE message_media (_id INTEGER PRIMARY KEY, message_row_id INTEGER,
                                         file_path TEXT, file_size INTEGER);
             INSERT INTO jid VALUES (1, '15550001111@s.whatsapp.net'), (2, 'group123@g.us');
             INSERT INTO chat VALUES (10, 1, 'Alice', 0), (20, 2, 'Group', 0);
             INSERT INTO message VALUES (1, 10, 0, 'K1', 1700000000000, NULL, 1);
             INSERT INTO message_media VALUES (1, 1, 'WhatsApp/Media/IMG-2.jpg', 999);",
        )
        .unwrap();
        drop(src);

        let tpl = Connection::open(&tpl_path).unwrap();
        tpl.execute_batch(
            "CREATE TABLE Z_PRIMARYKEY (Z_ENT INTEGER PRIMARY KEY, Z_NAME VARCHAR, Z_SUPER INTEGER, Z_MAX INTEGER);
             INSERT INTO Z_PRIMARYKEY VALUES (1, 'WAChatSession', 0, 0), (2, 'WAMessage', 0, 0), (3, 'WAMediaItem', 0, 0);
             CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY AUTOINCREMENT, Z_ENT INTEGER, Z_OPT INTEGER, ZCONTACTJID TEXT UNIQUE, ZPARTNERNAME TEXT, ZARCHIVED INTEGER DEFAULT 0, ZMESSAGECOUNTER INTEGER DEFAULT 0, ZLASTMESSAGEDATE REAL DEFAULT 0, ZLASTMESSAGE INTEGER, ZSESSIONTYPE INTEGER DEFAULT 0);
             CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY AUTOINCREMENT, Z_ENT INTEGER, Z_OPT INTEGER, ZCHATSESSION INTEGER, ZFROMJID TEXT, ZISFROMME INTEGER, ZTEXT TEXT, ZMESSAGEDATE REAL, ZSTANZAID TEXT, ZMESSAGETYPE INTEGER DEFAULT 0, ZSORT INTEGER DEFAULT 0, ZMEDIAITEM INTEGER);
             CREATE TABLE ZWAMEDIAITEM (Z_PK INTEGER PRIMARY KEY AUTOINCREMENT, Z_ENT INTEGER, Z_OPT INTEGER, ZMEDIALOCALPATH TEXT, ZTITLE TEXT, ZFILESIZE INTEGER DEFAULT 0, ZMESSAGE INTEGER);",
        )
        .unwrap();
        drop(tpl);

        let report =
            convert_msgstore_with_template(&src_path, Some(&tpl_path), &out_path, false).unwrap();
        assert_eq!(report.chats_migrated, 2);
        assert_eq!(report.media_migrated, 1);
        assert_eq!(report.replies_linked, 0);
        assert_eq!(report.reactions_migrated, 0);

        let out = Connection::open(&out_path).unwrap();
        let personal_type: i64 = out
            .query_row(
                "SELECT ZSESSIONTYPE FROM ZWACHATSESSION WHERE ZCONTACTJID = '15550001111@s.whatsapp.net'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(personal_type, 0);
        let group_type: i64 = out
            .query_row(
                "SELECT ZSESSIONTYPE FROM ZWACHATSESSION WHERE ZCONTACTJID = 'group123@g.us'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(group_type, 1);

        let msg_pk: i64 = out
            .query_row(
                "SELECT Z_PK FROM ZWAMESSAGE WHERE ZSTANZAID = 'K1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let media_msg: Option<i64> = out
            .query_row("SELECT ZMESSAGE FROM ZWAMEDIAITEM", [], |r| r.get(0))
            .unwrap();
        assert_eq!(media_msg, Some(msg_pk));

        drop(out);
        let _ = std::fs::remove_file(src_path);
        let _ = std::fs::remove_file(tpl_path);
        let _ = std::fs::remove_file(out_path);
    }

    #[test]
    fn template_merge_preserves_and_bumps_coredata_primary_keys() {
        let src_path = temp_path("cd_src");
        let tpl_path = temp_path("cd_tpl");
        let out_path = temp_path("cd_out");

        let src = Connection::open(&src_path).unwrap();
        src.execute_batch(
            "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
             CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER, subject TEXT, archived INTEGER);
             CREATE TABLE message (_id INTEGER PRIMARY KEY, chat_row_id INTEGER, from_me INTEGER, key_id TEXT, timestamp INTEGER, text_data TEXT, message_type INTEGER);
             INSERT INTO jid VALUES (1, '15550001111@s.whatsapp.net');
             INSERT INTO chat VALUES (10, 1, 'Alice', 0);
             INSERT INTO message VALUES (1, 10, 0, 'K1', 1700000000000, 'hello', 0);",
        )
        .unwrap();
        drop(src);

        let tpl = Connection::open(&tpl_path).unwrap();
        tpl.execute_batch(
            "CREATE TABLE Z_PRIMARYKEY (Z_ENT INTEGER PRIMARY KEY, Z_NAME VARCHAR, Z_SUPER INTEGER, Z_MAX INTEGER);
             INSERT INTO Z_PRIMARYKEY VALUES (1, 'WAChatSession', 0, 5), (2, 'WAMessage', 0, 20), (3, 'WAMediaItem', 0, 0);
             CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY AUTOINCREMENT, Z_ENT INTEGER, Z_OPT INTEGER, ZCONTACTJID TEXT UNIQUE, ZPARTNERNAME TEXT, ZARCHIVED INTEGER DEFAULT 0, ZMESSAGECOUNTER INTEGER DEFAULT 0, ZLASTMESSAGEDATE REAL DEFAULT 0, ZLASTMESSAGE INTEGER);
             CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY AUTOINCREMENT, Z_ENT INTEGER, Z_OPT INTEGER, ZCHATSESSION INTEGER, ZFROMJID TEXT, ZISFROMME INTEGER, ZTEXT TEXT, ZMESSAGEDATE REAL, ZSTANZAID TEXT, ZMESSAGETYPE INTEGER DEFAULT 0, ZSORT INTEGER DEFAULT 0, ZMEDIAITEM INTEGER, ZPARENTMESSAGE INTEGER, ZREACTIONTEXT TEXT);
             CREATE TABLE ZWAMEDIAITEM (Z_PK INTEGER PRIMARY KEY AUTOINCREMENT, Z_ENT INTEGER, Z_OPT INTEGER, ZMEDIALOCALPATH TEXT, ZTITLE TEXT, ZFILESIZE INTEGER DEFAULT 0);",
        )
        .unwrap();
        drop(tpl);

        let report =
            convert_msgstore_with_template(&src_path, Some(&tpl_path), &out_path, false).unwrap();
        assert_eq!(report.chats_migrated, 1);
        assert_eq!(report.messages_migrated, 1);

        let out = Connection::open(&out_path).unwrap();
        let ent: i64 = out
            .query_row("SELECT Z_ENT FROM ZWAMESSAGE LIMIT 1", [], |r| r.get(0))
            .unwrap();
        let cnt: i64 = out
            .query_row(
                "SELECT ZMESSAGECOUNTER FROM ZWACHATSESSION LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let last_msg: i64 = out
            .query_row("SELECT ZLASTMESSAGE FROM ZWACHATSESSION LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(ent, 2);
        assert_eq!(cnt, 1);
        assert!(last_msg >= 1);

        drop(out);
        let _ = std::fs::remove_file(src_path);
        let _ = std::fs::remove_file(tpl_path);
        let _ = std::fs::remove_file(out_path);
    }
}
