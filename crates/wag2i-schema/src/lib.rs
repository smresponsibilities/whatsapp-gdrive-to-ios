//! Converts Android `msgstore.db` (chat, jid, message) into an iOS CoreData
//! `ChatStorage.sqlite` schema (ZWACHATSESSION, ZWAMESSAGE, ZWAMEDIAITEM),
//! adjusting Unix timestamps (1970) to Apple CoreData timestamps (2001).

use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;
use std::path::Path;
use thiserror::Error;

/// Seconds between Unix epoch (1970-01-01) and Apple CoreData epoch (2001-01-01).
pub const COREDATA_EPOCH_OFFSET: f64 = 978_307_200.0;

#[derive(Error, Debug)]
pub enum SchemaError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Android msgstore is missing required column '{column}' in table '{table}'")]
    MissingRequiredColumn { table: String, column: String },
}

#[derive(Debug, Serialize)]
pub struct ConversionReport {
    pub chats_migrated: usize,
    pub messages_migrated: usize,
    pub media_rows_detected: usize,
    pub dry_run: bool,
}

pub fn unix_ms_to_coredata(unix_ms: i64) -> f64 {
    (unix_ms as f64 / 1000.0) - COREDATA_EPOCH_OFFSET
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
            ZMEDIAITEM INTEGER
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

/// Looks a column up case-insensitively via `PRAGMA table_info`, so WhatsApp
/// schema variations across Android versions do not crash the conversion.
fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, SchemaError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names.iter().any(|name| name.eq_ignore_ascii_case(column)))
}

fn require_column(conn: &Connection, table: &str, column: &str) -> Result<(), SchemaError> {
    if has_column(conn, table, column)? {
        Ok(())
    } else {
        Err(SchemaError::MissingRequiredColumn {
            table: table.to_string(),
            column: column.to_string(),
        })
    }
}

pub fn convert_msgstore_to_ios(
    android_db_path: &Path,
    ios_db_path: &Path,
    dry_run: bool,
) -> Result<ConversionReport, SchemaError> {
    // Open read-only: a dry run must never create or modify the source either.
    let src = Connection::open_with_flags(android_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;

    require_column(&src, "chat", "_id")?;
    require_column(&src, "chat", "jid_row_id")?;
    require_column(&src, "jid", "_id")?;
    require_column(&src, "jid", "raw_string")?;
    require_column(&src, "message", "chat_row_id")?;
    require_column(&src, "message", "from_me")?;
    require_column(&src, "message", "timestamp")?;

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

    let mut chat_stmt = src.prepare(&format!(
        "SELECT c._id, j.raw_string, {subject_expr}, {archived_expr}
         FROM chat c
         JOIN jid j ON c.jid_row_id = j._id"
    ))?;

    let chats: Vec<(i64, String, String, i64)> = chat_stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
        .collect::<Result<Vec<_>, _>>()?;

    let key_id_expr = if has_column(&src, "message", "key_id")? {
        "key_id"
    } else {
        "NULL"
    };
    let text_expr = if has_column(&src, "message", "text_data")? {
        "text_data"
    } else {
        "NULL"
    };
    let type_expr = if has_column(&src, "message", "message_type")? {
        "COALESCE(message_type, 0)"
    } else {
        "0"
    };

    let mut msg_stmt = src.prepare(&format!(
        "SELECT chat_row_id, from_me, {key_id_expr}, timestamp, {text_expr}, {type_expr}
         FROM message
         ORDER BY timestamp ASC"
    ))?;

    let messages: Vec<(i64, i64, Option<String>, i64, Option<String>, i64)> = msg_stmt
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

    if !dry_run {
        let mut dst = Connection::open(ios_db_path)?;
        init_ios_schema(&dst)?;
        let tx = dst.transaction()?;

        let mut chat_id_map = std::collections::HashMap::new();
        for (old_id, jid, name, archived) in &chats {
            tx.execute(
                "INSERT OR IGNORE INTO ZWACHATSESSION (ZCONTACTJID, ZPARTNERNAME, ZARCHIVED)
                 VALUES (?1, ?2, ?3)",
                params![jid, name, archived],
            )?;
            let new_pk: i64 = tx.query_row(
                "SELECT Z_PK FROM ZWACHATSESSION WHERE ZCONTACTJID = ?1",
                params![jid],
                |r| r.get(0),
            )?;
            chat_id_map.insert(*old_id, new_pk);
        }

        let mut sort_counters = std::collections::HashMap::<i64, i64>::new();
        for (chat_row_id, from_me, key_id, ts_ms, text_data, msg_type) in &messages {
            let Some(&session_pk) = chat_id_map.get(chat_row_id) else {
                continue;
            };
            let sort = sort_counters.entry(session_pk).or_insert(0);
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
        }
        tx.commit()?;
    }

    Ok(ConversionReport {
        chats_migrated: chats.len(),
        messages_migrated: messages.len(),
        media_rows_detected,
        dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wag2i-schema-{label}-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn coredata_epoch_conversion() {
        // 1970-epoch ms equal to the CoreData epoch itself maps to 0.
        assert_eq!(unix_ms_to_coredata(978_307_200_000), 0.0);
        assert_eq!(unix_ms_to_coredata(0), -978_307_200.0);
    }

    #[test]
    fn converts_synthetic_msgstore() {
        let dir = unique_temp_dir("convert");
        let src = dir.join("msgstore.db");
        let dst = dir.join("ChatStorage.sqlite");
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
                 CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER, subject TEXT, archived INTEGER);
                 CREATE TABLE message (chat_row_id INTEGER, from_me INTEGER, key_id TEXT,
                                       timestamp INTEGER, text_data TEXT, message_type INTEGER);
                 INSERT INTO jid VALUES (1, '8613800138000@s.whatsapp.net'), (2, 'group123@g.us');
                 INSERT INTO chat VALUES (1, 1, 'Alice', 0), (2, 2, NULL, 1);
                 INSERT INTO message VALUES (1, 1, 'k1', 1000, 'hello', 0),
                                            (1, 0, 'k2', 2000, 'hey', 0),
                                            (1, 1, 'k3', 3000, NULL, 1),
                                            (2, 0, 'k4', 4000, 'yo', 0),
                                            (2, 1, 'k5', 5000, 'bye', 0);",
            )
            .unwrap();
        }

        let report = convert_msgstore_to_ios(&src, &dst, false).unwrap();
        assert_eq!(report.chats_migrated, 2);
        assert_eq!(report.messages_migrated, 5);
        assert_eq!(report.media_rows_detected, 1);
        assert!(!report.dry_run);
        assert!(dst.exists());

        let ios = Connection::open(&dst).unwrap();
        let chat_count: i64 = ios
            .query_row("SELECT COUNT(*) FROM ZWACHATSESSION", [], |r| r.get(0))
            .unwrap();
        assert_eq!(chat_count, 2);
        let msg_count: i64 = ios
            .query_row("SELECT COUNT(*) FROM ZWAMESSAGE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg_count, 5);

        // ZSORT must start at 1 and increase strictly per chat session.
        let sorts = ios
            .prepare("SELECT ZCHATSESSION, ZSORT FROM ZWAMESSAGE ORDER BY ZCHATSESSION, ZSORT")
            .unwrap()
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut last = std::collections::HashMap::<i64, i64>::new();
        for (session, sort) in sorts {
            let expected = last.entry(session).and_modify(|s| *s += 1).or_insert(1);
            assert_eq!(sort, *expected);
        }
    }

    #[test]
    fn dry_run_reports_counts_without_creating_output() {
        let dir = unique_temp_dir("dryrun");
        let src = dir.join("msgstore.db");
        let dst = dir.join("ChatStorage.sqlite");
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
                 CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER, subject TEXT, archived INTEGER);
                 CREATE TABLE message (chat_row_id INTEGER, from_me INTEGER, key_id TEXT,
                                       timestamp INTEGER, text_data TEXT, message_type INTEGER);
                 INSERT INTO jid VALUES (1, 'someone@s.whatsapp.net');
                 INSERT INTO chat VALUES (1, 1, 'Bob', 0);
                 INSERT INTO message VALUES (1, 1, 'k1', 1000, 'hi', 0);",
            )
            .unwrap();
        }

        let report = convert_msgstore_to_ios(&src, &dst, true).unwrap();
        assert_eq!(report.chats_migrated, 1);
        assert_eq!(report.messages_migrated, 1);
        assert!(report.dry_run);
        assert!(!dst.exists(), "dry run must not create the output file");
    }

    #[test]
    fn tolerates_minimal_android_schema() {
        // Older msgstore versions without subject/archived/key_id/text_data/message_type.
        let dir = unique_temp_dir("minimal");
        let src = dir.join("msgstore.db");
        let dst = dir.join("ChatStorage.sqlite");
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
                 CREATE TABLE chat (_id INTEGER PRIMARY KEY, jid_row_id INTEGER);
                 CREATE TABLE message (chat_row_id INTEGER, from_me INTEGER, timestamp INTEGER);
                 INSERT INTO jid VALUES (1, 'legacy@s.whatsapp.net');
                 INSERT INTO chat VALUES (1, 1);
                 INSERT INTO message VALUES (1, 1, 1000);",
            )
            .unwrap();
        }

        let report = convert_msgstore_to_ios(&src, &dst, false).unwrap();
        assert_eq!(report.chats_migrated, 1);
        assert_eq!(report.messages_migrated, 1);
        assert_eq!(report.media_rows_detected, 0);
        assert!(dst.exists());
    }

    #[test]
    fn missing_required_column_is_reported_cleanly() {
        let dir = unique_temp_dir("missingcol");
        let src = dir.join("msgstore.db");
        let dst = dir.join("ChatStorage.sqlite");
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE jid (_id INTEGER PRIMARY KEY, raw_string TEXT);
                 CREATE TABLE chat (_id INTEGER PRIMARY KEY);
                 CREATE TABLE message (from_me INTEGER, timestamp INTEGER);",
            )
            .unwrap();
        }

        let err = convert_msgstore_to_ios(&src, &dst, false).unwrap_err();
        assert!(matches!(err, SchemaError::MissingRequiredColumn { .. }));
        assert!(!dst.exists());
    }
}
