//! Windows Apple Devices / iTunes backup discovery and a safe staged
//! `Manifest.db` patcher for ChatStorage.sqlite.

use rusqlite::{params, Connection, OptionalExtension};
use sha1::{Digest, Sha1};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const WHATSAPP_DOMAIN: &str = "AppDomainGroup-group.net.whatsapp.WhatsApp.shared";
pub const CHAT_STORAGE_REL_PATH: &str = "ChatStorage.sqlite";

/// The SHA-1 fileID iTunes assigns to ChatStorage.sqlite in WhatsApp's domain.
pub const EXPECTED_CHAT_STORAGE_FILE_ID: &str = "7c7fba66680ef796b916b067077cc246adacf01d";

#[derive(Error, Debug)]
pub enum BackupError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Missing Manifest.db in {0}")]
    MissingManifest(PathBuf),
    #[error("Destination exists (pass --force to overwrite): {0}")]
    DestinationExists(PathBuf),
    #[error("Existing Files row for {0} not found in Manifest.db; refusing to synthesize an empty MBFile blob")]
    MissingManifestRow(String),
}

pub fn default_windows_backup_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        roots.push(
            PathBuf::from(appdata)
                .join("Apple Computer")
                .join("MobileSync")
                .join("Backup"),
        );
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        roots.push(
            PathBuf::from(profile)
                .join("Apple")
                .join("MobileSync")
                .join("Backup"),
        );
    }
    roots
}

/// `compute_file_id(domain, relative_path)` = lowercase hex SHA-1 of
/// "{domain}-{relative_path}".
pub fn compute_file_id(domain: &str, relative_path: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("{domain}-{relative_path}").as_bytes());
    hex::encode(hasher.finalize())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), BackupError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Stages a full copy of `source_backup_dir` into `staged_backup_dir` (the
/// source is never modified), writes the new ChatStorage.sqlite at its SHA-1
/// fileID, and patches the staged Manifest.db.
///
/// `dry_run` only reports the fileID and touches nothing. `force` allows
/// replacing an existing `staged_backup_dir`.
pub fn stage_and_inject_chat_storage(
    source_backup_dir: &Path,
    staged_backup_dir: &Path,
    new_chat_storage: &Path,
    dry_run: bool,
    force: bool,
) -> Result<String, BackupError> {
    let src_manifest = source_backup_dir.join("Manifest.db");
    if !src_manifest.exists() {
        return Err(BackupError::MissingManifest(
            source_backup_dir.to_path_buf(),
        ));
    }

    let file_id = compute_file_id(WHATSAPP_DOMAIN, CHAT_STORAGE_REL_PATH);
    if dry_run {
        return Ok(file_id);
    }

    if staged_backup_dir.exists() {
        if !force {
            return Err(BackupError::DestinationExists(
                staged_backup_dir.to_path_buf(),
            ));
        }
        fs::remove_dir_all(staged_backup_dir)?;
    }

    copy_dir_recursive(source_backup_dir, staged_backup_dir)?;

    let target_dir = staged_backup_dir.join(&file_id[..2]);
    fs::create_dir_all(&target_dir)?;
    let target_file = target_dir.join(&file_id);
    fs::copy(new_chat_storage, &target_file)?;

    // Manifest.db stores fileID as the raw 20-byte SHA-1 blob, as iTunes does.
    let id_blob = hex::decode(&file_id).expect("compute_file_id returns valid hex");
    let staged_manifest = staged_backup_dir.join("Manifest.db");
    let conn = Connection::open(&staged_manifest)?;
    let existing_blob: Option<Vec<u8>> = conn
        .query_row(
            "SELECT file FROM Files WHERE fileID = ?1",
            params![&id_blob],
            |r| r.get(0),
        )
        .optional()?;

    let Some(blob) = existing_blob else {
        return Err(BackupError::MissingManifestRow(file_id));
    };

    // Preserve the existing MBFile blob byte-for-byte; only normalise the row.
    conn.execute(
        "UPDATE Files SET domain = ?2, relativePath = ?3, flags = 1, file = ?4 WHERE fileID = ?1",
        params![&id_blob, WHATSAPP_DOMAIN, CHAT_STORAGE_REL_PATH, blob],
    )?;

    Ok(file_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns a unique temp path WITHOUT creating it: dry-run assertions rely
    /// on the destination not existing yet.
    fn temp_path(name: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = format!("wag2i_iosbackup_{name}_{}_{}", std::process::id(), n);
        std::env::temp_dir().join(dir)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = temp_path(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const FILE_ID: &str = "7c7fba66680ef796b916b067077cc246adacf01d";

    fn mock_backup(dir: &Path) -> PathBuf {
        let backup = dir.join("backup");
        fs::create_dir_all(&backup).unwrap();
        let conn = Connection::open(backup.join("Manifest.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE Files (fileID BLOB PRIMARY KEY, domain TEXT, relativePath TEXT,
                                 flags INTEGER, file BLOB)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, ?2, ?3, 1, X'DEADBEEF')",
            params![
                hex::decode(FILE_ID).unwrap(),
                WHATSAPP_DOMAIN,
                CHAT_STORAGE_REL_PATH
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, 'SomeOtherDomain', 'Other/File', 1, X'CAFEBABE')",
            params![hex::decode("ffffffffffffffffffffffffffffffffffffffff").unwrap()],
        )
        .unwrap();
        drop(conn);
        backup
    }

    #[test]
    fn file_id_and_staged_blob_preservation() {
        let fid = compute_file_id(WHATSAPP_DOMAIN, CHAT_STORAGE_REL_PATH);
        assert_eq!(fid, FILE_ID);

        let src = temp_dir("src");
        let dst = temp_path("dst");
        let backup = mock_backup(&src);
        let manifest_before = fs::read(backup.join("Manifest.db")).unwrap();

        let new_db = src.join("ChatStorage.sqlite");
        fs::write(&new_db, b"new-sqlite-payload").unwrap();

        // Dry run reports the fileID and stages nothing.
        assert_eq!(
            stage_and_inject_chat_storage(&backup, &dst, &new_db, true, false).unwrap(),
            fid
        );
        assert!(!dst.exists());

        stage_and_inject_chat_storage(&backup, &dst, &new_db, false, false).unwrap();
        assert_eq!(
            fs::read(dst.join(&fid[..2]).join(&fid)).unwrap(),
            b"new-sqlite-payload"
        );
        assert!(dst.join("Manifest.db").exists());
        // The source backup was not modified.
        assert_eq!(
            fs::read(backup.join("Manifest.db")).unwrap(),
            manifest_before
        );
        assert!(!backup.join("7c").exists());

        // The seeded MBFile blob survived byte-for-byte, and the unrelated row too.
        let dst_conn = Connection::open(dst.join("Manifest.db")).unwrap();
        let blob: Vec<u8> = dst_conn
            .query_row(
                "SELECT file FROM Files WHERE fileID = ?1",
                params![hex::decode(fid).unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blob, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let other: Vec<u8> = dst_conn
            .query_row(
                "SELECT file FROM Files WHERE domain = 'SomeOtherDomain'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(other, vec![0xCA, 0xFE, 0xBA, 0xBE]);

        drop(dst_conn);
        let _ = fs::remove_dir_all(src);
        let _ = fs::remove_dir_all(dst);
    }

    #[test]
    fn refuses_injection_without_existing_manifest_row() {
        let dir = temp_dir("norow");
        let backup = dir.join("backup");
        fs::create_dir_all(&backup).unwrap();
        let conn = Connection::open(backup.join("Manifest.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE Files (fileID BLOB, domain TEXT, relativePath TEXT,
                                 flags INTEGER, file BLOB)",
        )
        .unwrap();
        drop(conn);

        let new_db = dir.join("db.sqlite");
        fs::write(&new_db, b"x").unwrap();
        let out = dir.join("out");
        let err = stage_and_inject_chat_storage(&backup, &out, &new_db, false, false).unwrap_err();
        assert!(matches!(err, BackupError::MissingManifestRow(_)));
    }

    #[test]
    fn destination_exists_requires_force_and_force_replaces() {
        let dir = temp_dir("force");
        let backup = mock_backup(&dir);
        let new_db = dir.join("db.sqlite");
        fs::write(&new_db, b"payload").unwrap();

        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("stale.txt"), b"stale").unwrap();

        let err = stage_and_inject_chat_storage(&backup, &out, &new_db, false, false).unwrap_err();
        assert!(matches!(err, BackupError::DestinationExists(_)));

        stage_and_inject_chat_storage(&backup, &out, &new_db, false, true).unwrap();
        assert!(
            !out.join("stale.txt").exists(),
            "stale content must be gone"
        );
        assert!(out.join("Manifest.db").exists());
        assert_eq!(fs::read(out.join("7c").join(FILE_ID)).unwrap(), b"payload");
    }

    #[test]
    fn missing_manifest_db_is_reported() {
        let dir = temp_dir("nomanifest");
        let backup = dir.join("backup");
        fs::create_dir_all(&backup).unwrap();
        let out = dir.join("out");
        let err = stage_and_inject_chat_storage(&backup, &out, &backup, false, true).unwrap_err();
        assert!(matches!(err, BackupError::MissingManifest(_)));
    }
}
