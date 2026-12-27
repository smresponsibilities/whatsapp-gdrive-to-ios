use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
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
    pub id: String,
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

pub const DEFAULT_WA_BACKUP_API_BASE: &str = "https://backup.googleapis.com/v1";

/// Real WhatsApp Android backups live behind WhatsApp's dedicated backup API
/// (`backup.googleapis.com/v1/clients/wa/backups`), not the generic Drive v3
/// `files` endpoint, which returns 403/empty for appDataFolder-scoped tokens.
#[derive(Debug, Clone)]
pub struct HttpDriveTransport {
    pub base_url: String,
    pub agent: ureq::Agent,
}

impl Default for HttpDriveTransport {
    fn default() -> Self {
        Self::new(DEFAULT_WA_BACKUP_API_BASE)
    }
}

impl HttpDriveTransport {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            agent: ureq::AgentBuilder::new().build(),
        }
    }
}

#[derive(Deserialize)]
struct WaBackupsResponse {
    #[serde(default)]
    backups: Vec<WaBackupMeta>,
}

#[derive(Deserialize)]
struct WaBackupMeta {
    name: String, // e.g. "clients/wa/backups/15551234567"
}

#[derive(Deserialize)]
struct WaFilesResponse {
    #[serde(default)]
    files: Vec<WaFileItem>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct WaFileItem {
    name: String, // e.g. "clients/wa/backups/15551234567/files/Databases/msgstore.db.crypt15"
    #[serde(rename = "sizeBytes", default)]
    size_bytes: Option<String>,
    #[serde(rename = "md5Hash", default)]
    md5_hash: Option<String>, // base64-encoded MD5 in backup.googleapis.com
}

/// backup.googleapis.com returns MD5 hashes base64-encoded; accept hex too.
fn normalize_md5(raw: &str) -> Result<String, GDriveError> {
    let raw = raw.trim();
    if raw.len() == 32 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(raw.to_lowercase());
    }
    use base64::Engine as _;
    for engine in [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::URL_SAFE,
    ] {
        if let Ok(bytes) = engine.decode(raw) {
            if bytes.len() == 16 {
                return Ok(hex::encode(bytes));
            }
        }
    }
    Err(GDriveError::Transport(format!(
        "unrecognised md5 hash format: {raw}"
    )))
}

impl DriveTransport for HttpDriveTransport {
    fn list_entries(&self, token: &str) -> Result<Vec<DriveBackupEntry>, GDriveError> {
        let auth = format!("Bearer {token}");
        let backups_url = format!("{}/clients/wa/backups", self.base_url);
        let resp = self
            .agent
            .get(&backups_url)
            .set("Authorization", &auth)
            .call()
            .map_err(|e| GDriveError::Transport(format!("list_backups HTTP error: {e}")))?;
        let backups: WaBackupsResponse = resp
            .into_json()
            .map_err(|e| GDriveError::Transport(format!("invalid backups JSON: {e}")))?;
        let Some(backup) = backups.backups.into_iter().next() else {
            return Ok(Vec::new());
        };

        let mut entries = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut url = format!("{}/{}/files?pageSize=1000", self.base_url, backup.name);
            if let Some(t) = &page_token {
                url.push_str("&pageToken=");
                url.push_str(t);
            }
            let resp = self
                .agent
                .get(&url)
                .set("Authorization", &auth)
                .call()
                .map_err(|e| GDriveError::Transport(format!("list_files HTTP error: {e}")))?;
            let page: WaFilesResponse = resp
                .into_json()
                .map_err(|e| GDriveError::Transport(format!("invalid files JSON: {e}")))?;

            for f in page.files {
                let Some(md5_raw) = f.md5_hash.filter(|s| !s.is_empty()) else {
                    continue;
                };
                let md5_hex = normalize_md5(&md5_raw)?;
                let file_name = f.name.rsplit('/').next().unwrap_or(&f.name).to_string();
                entries.push(DriveBackupEntry {
                    id: f.name,
                    name: file_name,
                    size_bytes: f.size_bytes.and_then(|s| s.parse().ok()).unwrap_or(0),
                    md5_hex,
                });
            }

            match page.next_page_token {
                Some(t) => page_token = Some(t),
                None => break,
            }
        }
        Ok(entries)
    }

    fn download_entry(
        &self,
        token: &str,
        entry: &DriveBackupEntry,
    ) -> Result<Vec<u8>, GDriveError> {
        let url = format!("{}/{}?alt=media", self.base_url, entry.id);
        let resp = self
            .agent
            .get(&url)
            .set("Authorization", &format!("Bearer {token}"))
            .call()
            .map_err(|e| GDriveError::Transport(format!("download HTTP error: {e}")))?;

        let mut buf = Vec::new();
        resp.into_reader().read_to_end(&mut buf)?;
        Ok(buf)
    }
}

pub const DEFAULT_ANDROID_AUTH_URL: &str = "https://android.clients.google.com/auth";
pub const WHATSAPP_ANDROID_PKG: &str = "com.whatsapp";
pub const WHATSAPP_CLIENT_SIG: &str = "38a0f7d505fe18fec64fbf343ecaaaf310dbd799";
pub const DRIVE_APPDATA_SERVICE: &str = "oauth2:https://www.googleapis.com/auth/drive.appdata https://www.googleapis.com/auth/drive.file";

#[derive(Debug, Clone)]
pub struct GpsOAuthConfig {
    pub email: String,
    pub master_token: String,
    pub android_id: String,
    pub auth_url: String,
}

/// Exchanges a Google Android master token (`aas_et/...`) for a short-lived
/// Drive `appDataFolder` Bearer access token via
/// `android.clients.google.com/auth`.
pub fn exchange_master_token(cfg: &GpsOAuthConfig) -> Result<String, GDriveError> {
    if cfg.email.trim().is_empty() || cfg.master_token.trim().is_empty() {
        return Err(GDriveError::MissingAuthToken("WAG2I_MASTER_TOKEN".into()));
    }
    let agent = ureq::AgentBuilder::new().build();
    let resp = agent
        .post(&cfg.auth_url)
        .set("User-Agent", "WhatsApp/2.24.20.78 Android/14")
        .send_form(&[
            ("accountType", "HOSTED_OR_GOOGLE"),
            ("Email", cfg.email.trim()),
            ("has_permission", "1"),
            ("EncryptedPasswd", cfg.master_token.trim()),
            ("Token", cfg.master_token.trim()),
            ("service", DRIVE_APPDATA_SERVICE),
            ("source", "android"),
            ("androidId", cfg.android_id.trim()),
            ("app", WHATSAPP_ANDROID_PKG),
            ("client_sig", WHATSAPP_CLIENT_SIG),
            ("device_country", "us"),
            ("operatorCountry", "us"),
            ("lang", "en"),
            ("sdk_version", "34"),
        ])
        .map_err(|e| GDriveError::Transport(format!("gpsoauth HTTP error: {e}")))?;

    let body = resp
        .into_string()
        .map_err(|e| GDriveError::Transport(format!("gpsoauth body read error: {e}")))?;

    for line in body.lines() {
        if let Some(token) = line.strip_prefix("Auth=") {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }
    Err(GDriveError::Transport(
        "gpsoauth response did not contain an `Auth=` token (check master token or 2FA)".into(),
    ))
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
                    id: name.clone(),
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

    #[test]
    fn http_transport_lists_and_downloads_over_local_server() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::thread;

        use base64::Engine as _;

        let payload = b"crypt15-http-payload".to_vec();
        let expected_md5_b64 =
            base64::engine::general_purpose::STANDARD.encode(Md5::digest(&payload));
        let backups_json = r#"{"backups":[{"name":"clients/wa/backups/15551234567"}]}"#;
        let files_json = format!(
            r#"{{"files":[{{"name":"clients/wa/backups/15551234567/files/Databases/msgstore.db.crypt15","sizeBytes":"{}","md5Hash":"{}"}}]}}"#,
            payload.len(),
            expected_md5_b64
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_payload = payload.clone();
        let handle = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                }
                let (header, body): (String, Vec<u8>) = if req_line
                    .starts_with("GET /clients/wa/backups HTTP")
                {
                    (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                backups_json.len()
                            ),
                            backups_json.as_bytes().to_vec(),
                        )
                } else if req_line.contains("/files?") {
                    (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                files_json.len()
                            ),
                            files_json.as_bytes().to_vec(),
                        )
                } else {
                    (
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            server_payload.len()
                        ),
                        server_payload.clone(),
                    )
                };
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
            }
        });

        let env_key = "WAG2I_TEST_HTTP_TOKEN";
        std::env::set_var(env_key, "test-bearer-token");
        let out_dir = temp_dir("http_e2e");

        let transport = HttpDriveTransport::new(format!("http://{addr}"));
        let report = pull_backup_with_transport(
            &PullConfig {
                token_env: env_key.into(),
                out_dir: out_dir.clone(),
                dry_run: false,
            },
            &transport,
        )
        .unwrap();

        handle.join().unwrap();
        assert_eq!(report.downloaded, 1);
        assert_eq!(
            fs::read(out_dir.join("msgstore.db.crypt15")).unwrap(),
            payload
        );
        let _ = fs::remove_dir_all(out_dir);
    }

    #[test]
    fn gpsoauth_exchange_parses_auth_token_over_local_server() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
            }
            let body = "SID=abc\nAuth=ya29.mock-drive-appdata-token\nExpiry=3600\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let token = exchange_master_token(&GpsOAuthConfig {
            email: "user@example.com".into(),
            master_token: "aas_et/mock_master".into(),
            android_id: "0123456789abcdef".into(),
            auth_url: format!("http://{addr}/auth"),
        })
        .unwrap();

        handle.join().unwrap();
        assert_eq!(token, "ya29.mock-drive-appdata-token");
    }
}
