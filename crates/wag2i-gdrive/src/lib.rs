use md5::{Digest, Md5};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum GDriveError {
    #[error(
        "Missing auth token in env var `{0}`. Export a valid token or use local `--input msgstore.db.crypt15` with `wag2i decrypt`."
    )]
    MissingAuthToken(String),
    #[error("Transport error: {0}")]
    Transport(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("MD5 mismatch for `{name}`: expected {expected}, got {actual}")]
    Md5Mismatch {
        name: String,
        expected: String,
        actual: String,
    },
    #[error("Invalid remote filename: `{0}`")]
    InvalidFileName(String),
}

#[derive(Debug, Clone)]
pub struct PullConfig {
    pub token_env: String,
    pub out_dir: PathBuf,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DriveBackupEntry {
    pub name: String,
    pub size_bytes: u64,
    pub md5_hex: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct PullReport {
    pub dry_run: bool,
    pub total_entries: usize,
    pub downloaded: usize,
    pub skipped_existing: usize,
    pub entries: Vec<DriveBackupEntry>,
}

pub trait DriveTransport {
    fn list_entries(&self, token: &str) -> Result<Vec<DriveBackupEntry>, GDriveError>;
    fn download_entry(&self, token: &str, entry: &DriveBackupEntry)
        -> Result<Vec<u8>, GDriveError>;
}

pub fn md5_hex(bytes: &[u8]) -> String {
    hex::encode(Md5::digest(bytes))
}

fn sanitize_name(name: &str) -> Result<&str, GDriveError> {
    if name.is_empty()
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
    {
        return Err(GDriveError::InvalidFileName(name.to_string()));
    }
    Ok(name)
}

fn file_matches_md5(path: &Path, expected_hex: &str) -> Result<bool, GDriveError> {
    if !path.exists() {
        return Ok(false);
    }
    let bytes = fs::read(path)?;
    Ok(md5_hex(&bytes).eq_ignore_ascii_case(expected_hex))
}

pub fn pull_backup_with_transport<T: DriveTransport>(
    cfg: &PullConfig,
    transport: &T,
) -> Result<PullReport, GDriveError> {
    let token = std::env::var(&cfg.token_env)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| GDriveError::MissingAuthToken(cfg.token_env.clone()))?;

    let entries = transport.list_entries(&token)?;
    if cfg.dry_run {
        return Ok(PullReport {
            dry_run: true,
            total_entries: entries.len(),
            downloaded: 0,
            skipped_existing: 0,
            entries,
        });
    }

    fs::create_dir_all(&cfg.out_dir)?;

    let mut downloaded = 0usize;
    let mut skipped_existing = 0usize;

    for entry in &entries {
        let safe_name = sanitize_name(&entry.name)?;
        let target = cfg.out_dir.join(safe_name);

        if file_matches_md5(&target, &entry.md5_hex)? {
            skipped_existing += 1;
            continue;
        }

        let data = transport.download_entry(&token, entry)?;
        let actual = md5_hex(&data);
        if !actual.eq_ignore_ascii_case(&entry.md5_hex) {
            let _ = fs::remove_file(&target);
            return Err(GDriveError::Md5Mismatch {
                name: entry.name.clone(),
                expected: entry.md5_hex.clone(),
                actual,
            });
        }

        fs::write(&target, &data)?;
        downloaded += 1;
    }

    Ok(PullReport {
        dry_run: false,
        total_entries: entries.len(),
        downloaded,
        skipped_existing,
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct MockTransport {
        files: HashMap<String, Vec<u8>>,
        corrupt_name: Option<String>,
    }

    impl DriveTransport for MockTransport {
        fn list_entries(&self, _token: &str) -> Result<Vec<DriveBackupEntry>, GDriveError> {
            let mut out: Vec<DriveBackupEntry> = self
                .files
                .iter()
                .map(|(name, bytes)| DriveBackupEntry {
                    name: name.clone(),
                    size_bytes: bytes.len() as u64,
                    md5_hex: md5_hex(bytes),
                })
                .collect();
            out.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(out)
        }

        fn download_entry(
            &self,
            _token: &str,
            entry: &DriveBackupEntry,
        ) -> Result<Vec<u8>, GDriveError> {
            if self.corrupt_name.as_deref() == Some(entry.name.as_str()) {
                return Ok(b"corrupted-bytes".to_vec());
            }
            self.files
                .get(&entry.name)
                .cloned()
                .ok_or_else(|| GDriveError::Transport("not found".into()))
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("wag2i_gdrive_{name}_{nanos}"))
    }

    #[test]
    fn missing_token_returns_error() {
        let env_key = "WAG2I_TEST_MISSING_TOKEN_999";
        std::env::remove_var(env_key);
        let cfg = PullConfig {
            token_env: env_key.into(),
            out_dir: temp_dir("missing"),
            dry_run: true,
        };
        let transport = MockTransport {
            files: HashMap::new(),
            corrupt_name: None,
        };
        let err = pull_backup_with_transport(&cfg, &transport).unwrap_err();
        assert!(matches!(err, GDriveError::MissingAuthToken(_)));
    }

    #[test]
    fn dry_run_download_resume_and_md5_mismatch() {
        let env_key = "WAG2I_TEST_TOKEN_OK";
        std::env::set_var(env_key, "dummy-token");

        let mut files = HashMap::new();
        files.insert("msgstore.db.crypt15".into(), b"payload-crypt15".to_vec());
        let out_dir = temp_dir("run");

        let transport = MockTransport {
            files: files.clone(),
            corrupt_name: None,
        };

        // 1. Dry-run writes nothing
        let dry = pull_backup_with_transport(
            &PullConfig {
                token_env: env_key.into(),
                out_dir: out_dir.clone(),
                dry_run: true,
            },
            &transport,
        )
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.total_entries, 1);
        assert!(!out_dir.exists());

        // 2. Real download writes and verifies MD5
        let real = pull_backup_with_transport(
            &PullConfig {
                token_env: env_key.into(),
                out_dir: out_dir.clone(),
                dry_run: false,
            },
            &transport,
        )
        .unwrap();
        assert_eq!(real.downloaded, 1);
        assert_eq!(real.skipped_existing, 0);

        // 3. Re-run skips already-verified file
        let resumed = pull_backup_with_transport(
            &PullConfig {
                token_env: env_key.into(),
                out_dir: out_dir.clone(),
                dry_run: false,
            },
            &transport,
        )
        .unwrap();
        assert_eq!(resumed.downloaded, 0);
        assert_eq!(resumed.skipped_existing, 1);

        // 4. Corrupted payload fails with Md5Mismatch and cleans up
        let bad_dir = temp_dir("bad");
        let bad_transport = MockTransport {
            files,
            corrupt_name: Some("msgstore.db.crypt15".into()),
        };
        let err = pull_backup_with_transport(
            &PullConfig {
                token_env: env_key.into(),
                out_dir: bad_dir.clone(),
                dry_run: false,
            },
            &bad_transport,
        )
        .unwrap_err();
        assert!(matches!(err, GDriveError::Md5Mismatch { .. }));
        assert!(!bad_dir.join("msgstore.db.crypt15").exists());

        let _ = fs::remove_dir_all(out_dir);
        let _ = fs::remove_dir_all(bad_dir);
    }
}
