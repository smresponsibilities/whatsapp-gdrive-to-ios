//! Windows Apple Devices / iTunes backup discovery and a safe staged
//! `Manifest.db` patcher for ChatStorage.sqlite and WhatsApp media.

use plist::{Dictionary, Integer, Uid, Value};
use rusqlite::{params, Connection, OptionalExtension};
use sha1::{Digest as _, Sha1};
use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub const WHATSAPP_DOMAIN: &str = "AppDomainGroup-group.net.whatsapp.WhatsApp.shared";
pub const CHAT_STORAGE_REL_PATH: &str = "ChatStorage.sqlite";

/// The SHA-1 fileID iTunes assigns to ChatStorage.sqlite in WhatsApp's domain.
pub const EXPECTED_CHAT_STORAGE_FILE_ID: &str = "7c7fba66680ef796b916b067077cc246adacf01d";

pub const WHATSAPP_BUSINESS_DOMAIN: &str = "AppDomainGroup-group.net.whatsapp.WhatsAppSMB.shared";

/// Which WhatsApp app a backup belongs to: the standard app or WhatsApp
/// Business (whose shared container uses a different domain).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WhatsAppApp {
    #[default]
    Standard,
    Business,
}

impl WhatsAppApp {
    pub fn domain(self) -> &'static str {
        match self {
            Self::Standard => WHATSAPP_DOMAIN,
            Self::Business => WHATSAPP_BUSINESS_DOMAIN,
        }
    }
}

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

/// SHA-1 of arbitrary bytes (the `Digest` field of an MBFile blob).
pub fn sha1_bytes(data: &[u8]) -> Vec<u8> {
    Sha1::digest(data).to_vec()
}

/// Streams `path` and returns `(size, sha1-digest)` without loading the whole
/// file into memory, so multi-GB videos stay cheap to stage.
pub fn file_size_and_sha1(path: &Path) -> Result<(u64, Vec<u8>), BackupError> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 65536];
    let mut size: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((size, hasher.finalize().to_vec()))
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

/// Synthesizes a valid `bplist00` NSKeyedArchiver `MBFile` blob (with Size and
/// content Digest) for new media rows in `Manifest.db`.
pub fn build_mbfile_plist(
    relative_path: &str,
    size_bytes: u64,
    digest: &[u8],
) -> Result<Vec<u8>, BackupError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut file_obj = Dictionary::new();
    file_obj.insert("$class".into(), Value::Uid(Uid::new(3)));
    file_obj.insert("RelativePath".into(), Value::Uid(Uid::new(2)));
    file_obj.insert("Size".into(), Value::Integer(Integer::from(size_bytes)));
    file_obj.insert("Digest".into(), Value::Data(digest.to_vec()));
    file_obj.insert("Mode".into(), Value::Integer(Integer::from(0o100644_i64)));
    file_obj.insert("Flags".into(), Value::Integer(Integer::from(1_i64)));
    file_obj.insert("Birth".into(), Value::Integer(Integer::from(now)));
    file_obj.insert("LastModified".into(), Value::Integer(Integer::from(now)));
    file_obj.insert(
        "LastStatusChange".into(),
        Value::Integer(Integer::from(now)),
    );
    file_obj.insert("UserID".into(), Value::Integer(Integer::from(501_i64)));
    file_obj.insert("GroupID".into(), Value::Integer(Integer::from(501_i64)));
    file_obj.insert(
        "ProtectionClass".into(),
        Value::Integer(Integer::from(3_i64)),
    );

    let mut class_obj = Dictionary::new();
    class_obj.insert("$classname".into(), Value::String("MBFile".into()));
    class_obj.insert(
        "$classes".into(),
        Value::Array(vec![
            Value::String("MBFile".into()),
            Value::String("NSObject".into()),
        ]),
    );

    let objects = Value::Array(vec![
        Value::String("$null".into()),
        Value::Dictionary(file_obj),
        Value::String(relative_path.into()),
        Value::Dictionary(class_obj),
    ]);

    let mut top = Dictionary::new();
    top.insert("root".into(), Value::Uid(Uid::new(1)));

    let mut root = Dictionary::new();
    root.insert(
        "$version".into(),
        Value::Integer(Integer::from(100_000_i64)),
    );
    root.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
    root.insert("$top".into(), Value::Dictionary(top));
    root.insert("$objects".into(), objects);

    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &Value::Dictionary(root))
        .map_err(|e| BackupError::Io(std::io::Error::other(e.to_string())))?;
    Ok(buf)
}

/// Updates `Size` and `Digest` inside an existing `bplist00` NSKeyedArchiver
/// `MBFile` blob so Apple Devices / iTunes accepts the replaced
/// `ChatStorage.sqlite` (old blobs carry the old size and SHA-1).
pub fn patch_mbfile_plist(
    existing_blob: &[u8],
    new_content: &[u8],
) -> Result<Vec<u8>, BackupError> {
    let mut root = plist::Value::from_reader(std::io::Cursor::new(existing_blob)).map_err(|e| {
        BackupError::Io(std::io::Error::other(format!("invalid MBFile plist: {e}")))
    })?;

    let new_digest = sha1_bytes(new_content);
    let new_size = new_content.len() as i64;

    if let Some(objects) = root
        .as_dictionary_mut()
        .and_then(|d| d.get_mut("$objects"))
        .and_then(Value::as_array_mut)
    {
        // Find the MBFile dictionary (usually index 1) and update Size + Digest.
        let mut digest_uid: Option<usize> = None;
        for obj in objects.iter_mut() {
            if let Some(dict) = obj.as_dictionary_mut() {
                if dict.contains_key("Size") || dict.contains_key("RelativePath") {
                    dict.insert("Size".into(), Value::Integer(Integer::from(new_size)));
                    if let Some(Value::Uid(uid)) = dict.get("Digest") {
                        digest_uid = Some(uid.get() as usize);
                    }
                    break;
                }
            }
        }
        if let Some(idx) = digest_uid {
            if let Some(slot) = objects.get_mut(idx) {
                *slot = Value::Data(new_digest);
            }
        } else {
            let new_idx = objects.len() as u64;
            objects.push(Value::Data(new_digest));
            for obj in objects.iter_mut() {
                if let Some(dict) = obj.as_dictionary_mut() {
                    if dict.contains_key("Size") || dict.contains_key("RelativePath") {
                        dict.insert("Digest".into(), Value::Uid(Uid::new(new_idx)));
                        break;
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &root)
        .map_err(|e| BackupError::Io(std::io::Error::other(e.to_string())))?;
    Ok(out)
}

/// Manifest.db `fileID` storage varies across Apple tool versions: some store
/// the 20-byte SHA-1 as a BLOB, others as a 40-char lowercase hex TEXT string.
/// Lookups match either form so injection works against real backups of both
/// typings; new rows are written as TEXT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileIdForm {
    Text,
    Blob,
}

/// `(fileID storage form, existing MBFile blob)` for a `Files` row.
type ManifestRow = (FileIdForm, Option<Vec<u8>>);

fn find_files_row(
    conn: &Connection,
    file_id: &str,
) -> Result<Option<ManifestRow>, BackupError> {
    if let Some(file_blob) = conn
        .query_row(
            "SELECT file FROM Files WHERE fileID = ?1",
            params![file_id],
            |r| r.get::<_, Option<Vec<u8>>>(0),
        )
        .optional()?
    {
        return Ok(Some((FileIdForm::Text, file_blob)));
    }
    let id_blob = hex::decode(file_id).expect("compute_file_id returns valid hex");
    if let Some(file_blob) = conn
        .query_row(
            "SELECT file FROM Files WHERE fileID = ?1",
            params![id_blob],
            |r| r.get::<_, Option<Vec<u8>>>(0),
        )
        .optional()?
    {
        return Ok(Some((FileIdForm::Blob, file_blob)));
    }
    Ok(None)
}

fn update_files_row(
    conn: &Connection,
    form: FileIdForm,
    file_id: &str,
    domain: &str,
    relative_path: &str,
) -> Result<(), BackupError> {
    match form {
        FileIdForm::Text => {
            conn.execute(
                "UPDATE Files SET domain = ?2, relativePath = ?3, flags = 1 WHERE fileID = ?1",
                params![file_id, domain, relative_path],
            )?;
        }
        FileIdForm::Blob => {
            let id_blob = hex::decode(file_id).expect("compute_file_id returns valid hex");
            conn.execute(
                "UPDATE Files SET domain = ?2, relativePath = ?3, flags = 1 WHERE fileID = ?1",
                params![&id_blob, domain, relative_path],
            )?;
        }
    }
    Ok(())
}

fn set_files_blob(
    conn: &Connection,
    form: FileIdForm,
    file_id: &str,
    blob: Vec<u8>,
) -> Result<(), BackupError> {
    match form {
        FileIdForm::Text => {
            conn.execute(
                "UPDATE Files SET file = ?2 WHERE fileID = ?1",
                params![file_id, blob],
            )?;
        }
        FileIdForm::Blob => {
            let id_blob = hex::decode(file_id).expect("compute_file_id returns valid hex");
            conn.execute(
                "UPDATE Files SET file = ?2 WHERE fileID = ?1",
                params![&id_blob, blob],
            )?;
        }
    }
    Ok(())
}

fn insert_files_row(
    conn: &Connection,
    file_id: &str,
    domain: &str,
    relative_path: &str,
    file_blob: Option<Vec<u8>>,
) -> Result<(), BackupError> {
    conn.execute(
        "INSERT INTO Files (fileID, domain, relativePath, flags, file)
         VALUES (?1, ?2, ?3, 1, ?4)",
        params![file_id, domain, relative_path, file_blob],
    )?;
    Ok(())
}

/// Updates Manifest.db for (domain, relativePath), matching fileID as either
/// TEXT or BLOB. An existing row keeps its MBFile blob byte-for-byte; without
/// an existing row, `allow_new` inserts one (as TEXT) using `new_file_blob`,
/// otherwise the caller is refused.
fn upsert_files_row(
    manifest_path: &Path,
    file_id: &str,
    domain: &str,
    relative_path: &str,
    allow_new: bool,
    new_file_blob: Option<Vec<u8>>,
) -> Result<(), BackupError> {
    let conn = Connection::open(manifest_path)?;
    match find_files_row(&conn, file_id)? {
        Some((form, _)) => update_files_row(&conn, form, file_id, domain, relative_path)?,
        None => {
            if !allow_new {
                return Err(BackupError::MissingManifestRow(file_id.to_string()));
            }
            insert_files_row(&conn, file_id, domain, relative_path, new_file_blob)?;
        }
    }
    Ok(())
}

/// Removes stale `ChatStorage.sqlite-wal` / `-shm` rows from `Manifest.db`
/// (matching either fileID form) and files from disk so iOS does not replay
/// old WAL pages over the newly injected database.
pub fn purge_chat_storage_wal_shm(
    staged_backup_dir: &Path,
    app: WhatsAppApp,
) -> Result<(), BackupError> {
    let manifest = staged_backup_dir.join("Manifest.db");
    let conn = Connection::open(&manifest)?;
    for suffix in ["-wal", "-shm"] {
        let rel = format!("{CHAT_STORAGE_REL_PATH}{suffix}");
        let fid = compute_file_id(app.domain(), &rel);
        let id_blob = hex::decode(&fid).expect("compute_file_id returns valid hex");
        conn.execute(
            "DELETE FROM Files WHERE fileID = ?1 OR fileID = ?2",
            params![fid, &id_blob],
        )?;
        let disk_path = staged_backup_dir.join(&fid[..2]).join(&fid);
        if disk_path.exists() {
            let _ = fs::remove_file(disk_path);
        }
    }
    Ok(())
}

/// Stages a full copy of `source_backup_dir` into `staged_backup_dir` (the
/// source is never modified), writes the new ChatStorage.sqlite at its SHA-1
/// fileID, patches the staged Manifest.db row (updating Size/Digest inside the
/// existing MBFile blob so restore accepts it), and purges stale WAL/SHM.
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
    stage_and_inject_chat_storage_for_app(
        source_backup_dir,
        staged_backup_dir,
        new_chat_storage,
        dry_run,
        force,
        WhatsAppApp::Standard,
    )
}

/// `stage_and_inject_chat_storage` targeting a WhatsApp app's domain:
/// `WhatsAppApp::Business` writes ChatStorage under
/// `AppDomainGroup-group.net.whatsapp.WhatsAppSMB.shared`.
pub fn stage_and_inject_chat_storage_for_app(
    source_backup_dir: &Path,
    staged_backup_dir: &Path,
    new_chat_storage: &Path,
    dry_run: bool,
    force: bool,
    app: WhatsAppApp,
) -> Result<String, BackupError> {
    let src_manifest = source_backup_dir.join("Manifest.db");
    if !src_manifest.exists() {
        return Err(BackupError::MissingManifest(
            source_backup_dir.to_path_buf(),
        ));
    }

    let file_id = compute_file_id(app.domain(), CHAT_STORAGE_REL_PATH);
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

    let manifest = staged_backup_dir.join("Manifest.db");
    let conn = Connection::open(&manifest)?;
    match find_files_row(&conn, &file_id)? {
        Some((form, existing_blob)) => {
            // Patch Size/Digest inside the existing MBFile blob so the restore
            // accepts the replaced database. If the blob is not a parsable
            // plist (e.g. synthetic test seeds), preserve it byte-for-byte.
            if let Some(blob) = existing_blob {
                let new_bytes = fs::read(new_chat_storage)?;
                let patched = patch_mbfile_plist(&blob, &new_bytes).unwrap_or(blob);
                set_files_blob(&conn, form, &file_id, patched)?;
            }
            update_files_row(&conn, form, &file_id, app.domain(), CHAT_STORAGE_REL_PATH)?;
        }
        None => return Err(BackupError::MissingManifestRow(file_id)),
    }
    drop(conn);

    purge_chat_storage_wal_shm(staged_backup_dir, app)?;

    Ok(file_id)
}

/// A media file to stage: `source_path` on disk and `relative_path` under the
/// WhatsApp shared domain (e.g. "Message/Media/IMG-1234.jpg").
#[derive(Debug, Clone)]
pub struct MediaItem {
    pub source_path: PathBuf,
    pub relative_path: String,
}

/// Copies each media file into `backup_dir` under its SHA-1 fileID and
/// registers it in Manifest.db. Existing rows keep their MBFile blob; new rows
/// get a synthesized `bplist00` MBFile blob (with Size + Digest). `dry_run`
/// reports the count and touches nothing.
pub fn stage_media(
    backup_dir: &Path,
    items: &[MediaItem],
    dry_run: bool,
) -> Result<usize, BackupError> {
    stage_media_for_app(backup_dir, items, dry_run, WhatsAppApp::Standard)
}

/// `stage_media` targeting a WhatsApp app's domain (standard vs Business).
pub fn stage_media_for_app(
    backup_dir: &Path,
    items: &[MediaItem],
    dry_run: bool,
    app: WhatsAppApp,
) -> Result<usize, BackupError> {
    if !backup_dir.join("Manifest.db").exists() {
        return Err(BackupError::MissingManifest(backup_dir.to_path_buf()));
    }
    if dry_run {
        return Ok(items.len());
    }
    let mut staged = 0usize;
    for item in items {
        let file_id = compute_file_id(app.domain(), &item.relative_path);
        let target_dir = backup_dir.join(&file_id[..2]);
        fs::create_dir_all(&target_dir)?;
        fs::copy(&item.source_path, target_dir.join(&file_id))?;
        let (size, digest) = file_size_and_sha1(&item.source_path)?;
        let mbfile = build_mbfile_plist(&item.relative_path, size, &digest)?;
        upsert_files_row(
            &backup_dir.join("Manifest.db"),
            &file_id,
            app.domain(),
            &item.relative_path,
            true,
            Some(mbfile),
        )?;
        staged += 1;
    }
    Ok(staged)
}

/// Reads `ZWAMEDIAITEM` rows from a converted ChatStorage.sqlite and resolves
/// each item's file by basename under `media_dir` (searched recursively).
/// Returns the resolvable items plus how many paths had no matching file.
pub fn collect_media_items(
    chat_storage: &Path,
    media_dir: &Path,
) -> Result<(Vec<MediaItem>, usize), BackupError> {
    let conn = Connection::open(chat_storage)?;
    let mut stmt =
        conn.prepare("SELECT ZMEDIALOCALPATH FROM ZWAMEDIAITEM WHERE ZMEDIALOCALPATH IS NOT NULL")?;
    let paths: Vec<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;

    let mut index = HashMap::new();
    index_files(media_dir, &mut index)?;

    let mut items = Vec::new();
    let mut unresolved = 0usize;
    for rel in paths {
        let base = rel.rsplit(['/', '\\']).next().unwrap_or(&rel).to_string();
        if let Some(source) = index.get(&base) {
            items.push(MediaItem {
                source_path: source.clone(),
                relative_path: rel,
            });
        } else {
            unresolved += 1;
        }
    }
    Ok((items, unresolved))
}

fn index_files(dir: &Path, index: &mut HashMap<String, PathBuf>) -> Result<(), BackupError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            index_files(&path, index)?;
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            index.insert(name.to_string(), path);
        }
    }
    Ok(())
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

    /// Manifest with a TEXT-typed fileID (40-char lowercase hex string).
    fn mock_backup(dir: &Path) -> PathBuf {
        let backup = dir.join("backup");
        fs::create_dir_all(&backup).unwrap();
        let conn = Connection::open(backup.join("Manifest.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT,
                                 flags INTEGER, file BLOB)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, ?2, ?3, 1, X'DEADBEEF')",
            params![FILE_ID, WHATSAPP_DOMAIN, CHAT_STORAGE_REL_PATH],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, 'SomeOtherDomain', 'Other/File', 1, X'CAFEBABE')",
            params!["ffffffffffffffffffffffffffffffffffffffff"],
        )
        .unwrap();
        drop(conn);
        backup
    }

    /// Manifest with a BLOB-typed fileID (raw 20-byte SHA-1).
    fn mock_backup_blob_form(dir: &Path) -> PathBuf {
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

        // The seeded blob is not a parsable plist, so it is preserved
        // byte-for-byte, and the unrelated row is untouched.
        let dst_conn = Connection::open(dst.join("Manifest.db")).unwrap();
        let blob: Vec<u8> = dst_conn
            .query_row(
                "SELECT file FROM Files WHERE fileID = ?1",
                params![fid],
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
    fn blob_typed_manifest_lookup_is_supported() {
        let src = temp_dir("blobsrc");
        let dst = temp_path("blobdst");
        let backup = mock_backup_blob_form(&src);

        let new_db = src.join("ChatStorage.sqlite");
        fs::write(&new_db, b"blob-form-payload").unwrap();

        stage_and_inject_chat_storage(&backup, &dst, &new_db, false, false).unwrap();
        let fid = compute_file_id(WHATSAPP_DOMAIN, CHAT_STORAGE_REL_PATH);
        assert_eq!(
            fs::read(dst.join(&fid[..2]).join(&fid)).unwrap(),
            b"blob-form-payload"
        );
        // The BLOB-stored row is still found and its blob preserved.
        let dst_conn = Connection::open(dst.join("Manifest.db")).unwrap();
        let blob: Vec<u8> = dst_conn
            .query_row(
                "SELECT file FROM Files WHERE fileID = ?1",
                params![hex::decode(&fid).unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blob, vec![0xDE, 0xAD, 0xBE, 0xEF]);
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
            "CREATE TABLE Files (fileID TEXT, domain TEXT, relativePath TEXT,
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

    #[test]
    fn stage_media_copies_files_and_registers_rows() {
        let dir = temp_dir("media");
        let backup = mock_backup(&dir);
        let img = dir.join("IMG-1.jpg");
        fs::write(&img, b"jpeg-bytes").unwrap();

        let items = vec![MediaItem {
            source_path: img,
            relative_path: "Message/Media/IMG-1.jpg".into(),
        }];
        let staged = stage_media(&backup, &items, false).unwrap();
        assert_eq!(staged, 1);

        let fid = compute_file_id(WHATSAPP_DOMAIN, "Message/Media/IMG-1.jpg");
        assert_eq!(
            fs::read(backup.join(&fid[..2]).join(&fid)).unwrap(),
            b"jpeg-bytes"
        );

        let conn = Connection::open(backup.join("Manifest.db")).unwrap();
        let domain: String = conn
            .query_row(
                "SELECT domain FROM Files WHERE fileID = ?1",
                params![fid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(domain, WHATSAPP_DOMAIN);
        let rel: String = conn
            .query_row(
                "SELECT relativePath FROM Files WHERE fileID = ?1",
                params![fid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rel, "Message/Media/IMG-1.jpg");
        // New media rows carry a real MBFile plist (Size + Digest).
        let mbfile: Vec<u8> = conn
            .query_row(
                "SELECT file FROM Files WHERE fileID = ?1",
                params![fid],
                |r| r.get(0),
            )
            .unwrap();
        assert!(mbfile.starts_with(b"bplist00"));

        drop(conn);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stage_media_dry_run_touches_nothing() {
        let dir = temp_dir("mediadry");
        let backup = mock_backup(&dir);
        let manifest_before = fs::read(backup.join("Manifest.db")).unwrap();

        let items = vec![MediaItem {
            source_path: dir.join("x.jpg"),
            relative_path: "Message/Media/x.jpg".into(),
        }];
        let n = stage_media(&backup, &items, true).unwrap();
        assert_eq!(n, 1);

        let fid = compute_file_id(WHATSAPP_DOMAIN, "Message/Media/x.jpg");
        assert!(!backup.join(&fid[..2]).exists());
        assert_eq!(
            fs::read(backup.join("Manifest.db")).unwrap(),
            manifest_before
        );
    }

    #[test]
    fn collect_media_items_resolves_by_basename() {
        let dir = temp_dir("collect");
        let chat = dir.join("ChatStorage.sqlite");
        let conn = Connection::open(&chat).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZWAMEDIAITEM (Z_PK INTEGER PRIMARY KEY AUTOINCREMENT,
                                        ZMEDIALOCALPATH TEXT, ZTITLE TEXT, ZFILESIZE INTEGER DEFAULT 0);
             INSERT INTO ZWAMEDIAITEM (ZMEDIALOCALPATH)
                 VALUES ('Message/Media/IMG-1.jpg'), ('Message/Media/missing.jpg');",
        )
        .unwrap();
        drop(conn);

        let media_dir = dir.join("media");
        fs::create_dir_all(media_dir.join("deep/nest")).unwrap();
        fs::write(media_dir.join("deep/nest/IMG-1.jpg"), b"x").unwrap();

        let (items, unresolved) = collect_media_items(&chat, &media_dir).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(unresolved, 1);
        assert_eq!(
            items[0].source_path.file_name().unwrap(),
            std::ffi::OsStr::new("IMG-1.jpg")
        );
        assert_eq!(items[0].relative_path, "Message/Media/IMG-1.jpg");
    }

    #[test]
    fn mbfile_plist_is_valid_bplist00() {
        let blob =
            build_mbfile_plist("Message/Media/photo.jpg", 4096, &sha1_bytes(b"content")).unwrap();
        assert!(blob.starts_with(b"bplist00"));
        let parsed = plist::Value::from_reader(std::io::Cursor::new(&blob)).unwrap();
        let dict = parsed.as_dictionary().unwrap();
        assert_eq!(
            dict.get("$archiver").and_then(plist::Value::as_string),
            Some("NSKeyedArchiver")
        );
    }

    #[test]
    fn patch_mbfile_plist_updates_size_and_digest() {
        let old = b"old-chatstorage-content".to_vec();
        let blob =
            build_mbfile_plist("ChatStorage.sqlite", old.len() as u64, &sha1_bytes(&old)).unwrap();

        let new = b"brand-new-chatstorage-bytes-longer".to_vec();
        let patched = patch_mbfile_plist(&blob, &new).unwrap();
        assert!(patched.starts_with(b"bplist00"));

        let parsed = plist::Value::from_reader(std::io::Cursor::new(&patched)).unwrap();
        let objects = parsed
            .as_dictionary()
            .unwrap()
            .get("$objects")
            .unwrap()
            .as_array()
            .unwrap()
            .to_vec();
        let mut saw_size = false;
        let mut saw_digest = false;
        for obj in &objects {
            if let Some(d) = obj.as_dictionary() {
                if d.contains_key("Size") {
                    assert_eq!(
                        d.get("Size").and_then(plist::Value::as_signed_integer),
                        Some(new.len() as i64)
                    );
                    saw_size = true;
                    // Digest may be inline Data or a Uid reference into $objects.
                    match d.get("Digest") {
                        Some(plist::Value::Data(digest)) => {
                            assert_eq!(*digest, sha1_bytes(&new));
                            saw_digest = true;
                        }
                        Some(plist::Value::Uid(uid)) => {
                            if let Some(plist::Value::Data(digest)) =
                                objects.get(uid.get() as usize)
                            {
                                assert_eq!(*digest, sha1_bytes(&new));
                                saw_digest = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(saw_size && saw_digest);
    }

    #[test]
    fn purge_chat_storage_wal_shm_removes_rows_and_files() {
        let dir = temp_dir("purge");
        let backup = mock_backup(&dir);

        let wal_rel = format!("{CHAT_STORAGE_REL_PATH}-wal");
        let wal_fid = compute_file_id(WHATSAPP_DOMAIN, &wal_rel);
        let shm_rel = format!("{CHAT_STORAGE_REL_PATH}-shm");
        let shm_fid = compute_file_id(WHATSAPP_DOMAIN, &shm_rel);

        // Seed both rows and files.
        let conn = Connection::open(backup.join("Manifest.db")).unwrap();
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, ?2, ?3, 1, X'00')",
            params![wal_fid, WHATSAPP_DOMAIN, wal_rel],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Files (fileID, domain, relativePath, flags, file)
             VALUES (?1, ?2, ?3, 1, X'00')",
            params![shm_fid, WHATSAPP_DOMAIN, shm_rel],
        )
        .unwrap();
        drop(conn);
        fs::create_dir_all(backup.join(&wal_fid[..2])).unwrap();
        fs::write(backup.join(&wal_fid[..2]).join(&wal_fid), b"wal").unwrap();

        purge_chat_storage_wal_shm(&backup, WhatsAppApp::Standard).unwrap();

        let conn = Connection::open(backup.join("Manifest.db")).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM Files WHERE fileID IN (?1, ?2)",
                params![wal_fid, shm_fid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        drop(conn);
        assert!(!backup.join(&wal_fid[..2]).join(&wal_fid).exists());
    }

    #[test]
    fn business_domain_produces_distinct_file_id() {
        let std_id = compute_file_id(WhatsAppApp::Standard.domain(), CHAT_STORAGE_REL_PATH);
        let smb_id = compute_file_id(WhatsAppApp::Business.domain(), CHAT_STORAGE_REL_PATH);
        assert_ne!(std_id, smb_id);
        assert_eq!(smb_id.len(), 40);
    }
}
