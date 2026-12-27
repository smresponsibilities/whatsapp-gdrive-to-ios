//! Windows Apple Devices / iTunes backup discovery and a safe staged
//! `Manifest.db` patcher for ChatStorage.sqlite.

use rusqlite::{Connection, OptionalExtension, params};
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
    #[error("Backup directory missing Manifest.db: {0}")]
    MissingManifest(PathBuf),
    #[error("Output backup directory already exists: {0}")]
    DestinationExists(PathBuf),
    #[error("refusing to modify the backup in place: pass --out-backup <dir> to stage a copy, or --force for in-place injection")]
    StagingRequired,
    #[error("--force cannot be combined with --out-backup: choose in-place or staged injection")]
    ConflictingOptions,
}

#[derive(Debug, Clone)]
pub struct InjectOutcome {
    pub file_id: String,
    pub staged_backup: PathBuf,
    pub dry_run: bool,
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
        roots.push(PathBuf::from(profile).join("Apple").join("MobileSync").join("Backup"));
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

fn file_id_bytes(file_id: &str) -> Vec<u8> {
    hex::decode(file_id).expect("compute_file_id always returns valid lowercase hex")
}

/// Updates Manifest.db for (domain, relativePath). If a Files row already
/// exists, its `file` (MBFile) blob is preserved byte-for-byte; only the flags
/// column is normalised. fileID is stored as the raw 20-byte blob, as iTunes does.
fn patch_manifest(
    manifest_path: &Path,
    file_id: &str,
    domain: &str,
    relative_path: &str,
) -> Result<(), BackupError> {
    let conn = Connection::open(manifest_path)?;
    let id_blob = file_id_bytes(file_id);

    let existing: Option<Vec<u8>> = conn
        .query_row(
            "SELECT file FROM Files WHERE fileID = ?1 AND domain = ?2 AND relativePath = ?3",
            params![&id_blob, domain, relative_path],
            |row| row.get(0),
        )
        .optional()?;

    if existing.is_some() {
        conn.execute(
            "UPDATE Files SET flags = 1 WHERE fileID = ?1 AND domain = ?2 AND relativePath = ?3",
            params![&id_blob, domain, relative_path],
        )?;
    } else {
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, ?2, ?3, 1, X'')",
            params![&id_blob, domain, relative_path],
        )?;
    }
    Ok(())
}

fn copy_dir(src: &Path, dst: &Path) -> Result<(), BackupError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Injects a converted ChatStorage.sqlite into an iPhone backup.
///
/// Safety rules:
/// - Never mutates `backup_dir` in place by default: pass `out_backup` to stage
///   a full copy of the backup tree and patch the copy, or `force = true` to
///   inject in place explicitly.
/// - `dry_run = true` copies nothing, creates no files and leaves Manifest.db untouched.
pub fn inject_chat_storage(
    backup_dir: &Path,
    new_chat_storage: &Path,
    out_backup: Option<&Path>,
    force: bool,
    dry_run: bool,
) -> Result<InjectOutcome, BackupError> {
    if !backup_dir.join("Manifest.db").exists() {
        return Err(BackupError::MissingManifest(backup_dir.to_path_buf()));
    }
    if force && out_backup.is_some() {
        return Err(BackupError::ConflictingOptions);
    }

    let staged_backup: PathBuf = if force {
        backup_dir.to_path_buf()
    } else {
        let out = out_backup.ok_or(BackupError::StagingRequired)?;
        if out.exists() && !dry_run {
            return Err(BackupError::DestinationExists(out.to_path_buf()));
        }
        if !dry_run {
            copy_dir(backup_dir, out)?;
        }
        out.to_path_buf()
    };

    let file_id = compute_file_id(WHATSAPP_DOMAIN, CHAT_STORAGE_REL_PATH);
    let target_dir = staged_backup.join(&file_id[..2]);
    let target_file = target_dir.join(&file_id);

    if !dry_run {
        fs::create_dir_all(&target_dir)?;
        fs::copy(new_chat_storage, &target_file)?;
        patch_manifest(
            &staged_backup.join("Manifest.db"),
            &file_id,
            WHATSAPP_DOMAIN,
            CHAT_STORAGE_REL_PATH,
        )?;
    }

    Ok(InjectOutcome {
        file_id,
        staged_backup,
        dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wag2i-iosbackup-{label}-{}-{}",
            std::process::id(),
            n
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const MBFILE_BLOB: &[u8] = b"MBFILE-PAYLOAD-MUST-SURVIVE";
    const UNRELATED_BLOB: &[u8] = b"other-file-blob";

    fn write_chat_storage(dir: &Path) -> PathBuf {
        let path = dir.join("ChatStorage.sqlite");
        fs::write(&path, b"SQLite format 3\x00 mock chat storage").unwrap();
        path
    }

    /// Mock backup with a seeded Files row (non-empty MBFile blob) plus an
    /// unrelated row that must never be touched.
    fn mock_backup(dir: &Path) -> PathBuf {
        let backup = dir.join("backup");
        fs::create_dir_all(&backup).unwrap();
        let conn = Connection::open(backup.join("Manifest.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE Files (fileID BLOB, domain TEXT, relativePath TEXT, flags INTEGER, file BLOB)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, ?2, ?3, 1, ?4)",
            params![
                hex::decode(EXPECTED_CHAT_STORAGE_FILE_ID).unwrap(),
                WHATSAPP_DOMAIN,
                CHAT_STORAGE_REL_PATH,
                MBFILE_BLOB.to_vec()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, 'SomeOtherDomain', 'Other/File', 1, ?2)",
            params![
                hex::decode("ffffffffffffffffffffffffffffffffffffffff").unwrap(),
                UNRELATED_BLOB.to_vec()
            ],
        )
        .unwrap();
        backup
    }

    fn read_mbfile_blob(manifest: &Path) -> Vec<u8> {
        let conn = Connection::open(manifest).unwrap();
        conn.query_row(
            "SELECT file FROM Files WHERE fileID = ?1",
            params![hex::decode(EXPECTED_CHAT_STORAGE_FILE_ID).unwrap()],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn file_id_matches_known_chat_storage_id() {
        assert_eq!(EXPECTED_CHAT_STORAGE_FILE_ID, "7c7fba66680ef796b916b067077cc246adacf01d");
        assert_eq!(
            compute_file_id(WHATSAPP_DOMAIN, CHAT_STORAGE_REL_PATH),
            EXPECTED_CHAT_STORAGE_FILE_ID
        );
    }

    #[test]
    fn staged_injection_copies_tree_and_preserves_mbfile_blob() {
        let dir = unique_temp_dir("staged");
        let backup = mock_backup(&dir);
        let manifest_before = fs::read(backup.join("Manifest.db")).unwrap();
        let db = write_chat_storage(&dir);
        let out = dir.join("out");

        let outcome = inject_chat_storage(&backup, &db, Some(&out), false, false).unwrap();
        assert_eq!(outcome.file_id, EXPECTED_CHAT_STORAGE_FILE_ID);
        assert_eq!(outcome.staged_backup, out);
        assert!(!outcome.dry_run);

        // New DB landed at <out>/<2-char prefix>/<fileID>, byte-for-byte.
        let injected = out.join("7c").join(EXPECTED_CHAT_STORAGE_FILE_ID);
        assert_eq!(fs::read(&injected).unwrap(), fs::read(&db).unwrap());
        // The whole backup tree was staged.
        assert!(out.join("Manifest.db").exists());
        // The source backup was not touched.
        assert_eq!(fs::read(backup.join("Manifest.db")).unwrap(), manifest_before);
        assert!(!backup.join("7c").exists());
        // The seeded MBFile blob survived byte-for-byte, and the unrelated row too.
        assert_eq!(read_mbfile_blob(&out.join("Manifest.db")), MBFILE_BLOB);
        let conn = Connection::open(out.join("Manifest.db")).unwrap();
        let unrelated: Vec<u8> = conn
            .query_row(
                "SELECT file FROM Files WHERE domain = 'SomeOtherDomain'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unrelated, UNRELATED_BLOB);
    }

    #[test]
    fn force_injection_modifies_in_place_and_preserves_mbfile_blob() {
        let dir = unique_temp_dir("force");
        let backup = mock_backup(&dir);
        let db = write_chat_storage(&dir);

        let outcome = inject_chat_storage(&backup, &db, None, true, false).unwrap();
        assert!(!outcome.dry_run);

        let injected = backup.join("7c").join(EXPECTED_CHAT_STORAGE_FILE_ID);
        assert_eq!(fs::read(&injected).unwrap(), fs::read(&db).unwrap());
        assert_eq!(read_mbfile_blob(&backup.join("Manifest.db")), MBFILE_BLOB);
    }

    #[test]
    fn dry_run_creates_no_files_and_leaves_manifest_untouched() {
        let dir = unique_temp_dir("dryrun");
        let backup = mock_backup(&dir);
        let manifest_before = fs::read(backup.join("Manifest.db")).unwrap();
        let db = write_chat_storage(&dir);
        let out = dir.join("out");

        let outcome = inject_chat_storage(&backup, &db, Some(&out), false, true).unwrap();
        assert!(outcome.dry_run);
        assert!(!out.exists(), "dry run must not stage a copy");
        assert!(!backup.join("7c").exists());
        assert!(!dir.join("out").exists());
        assert_eq!(fs::read(backup.join("Manifest.db")).unwrap(), manifest_before);
    }

    #[test]
    fn missing_manifest_db_is_reported() {
        let dir = unique_temp_dir("nomanifest");
        let backup = dir.join("backup");
        fs::create_dir_all(&backup).unwrap();
        let db = write_chat_storage(&dir);
        let err = inject_chat_storage(&backup, &db, None, true, false).unwrap_err();
        assert!(matches!(err, BackupError::MissingManifest(_)));
    }

    #[test]
    fn refuses_in_place_injection_without_force() {
        let dir = unique_temp_dir("refuse");
        let backup = mock_backup(&dir);
        let db = write_chat_storage(&dir);

        let err = inject_chat_storage(&backup, &db, None, false, false).unwrap_err();
        assert!(matches!(err, BackupError::StagingRequired));

        let err = inject_chat_storage(&backup, &db, Some(&dir.join("out")), true, false)
            .unwrap_err();
        assert!(matches!(err, BackupError::ConflictingOptions));
    }
}
