use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::fs;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "wag2i",
    about = "Local-first Rust CLI to transfer WhatsApp Google Drive (.crypt15) & Android backups to iOS without iCloud."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Check local environment and locate Windows iPhone backup folders.
    Doctor {
        /// Print fileIDs for WhatsApp Business instead of the standard app.
        #[arg(long)]
        business: bool,
    },
    /// Decrypt a WhatsApp .crypt15 backup locally using a 64-digit hex key.
    Decrypt {
        #[arg(long)]
        key: String,
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Convert decrypted Android msgstore.db into iOS ChatStorage.sqlite.
    Convert {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Optional existing iOS ChatStorage.sqlite to merge into, preserving
        /// CoreData metadata (Z_METADATA, Z_PRIMARYKEY, Z_ENT/Z_OPT).
        #[arg(long)]
        template: Option<PathBuf>,
        /// Report counts only; never creates or modifies the output file.
        #[arg(long)]
        dry_run: bool,
    },
    /// Inject ChatStorage.sqlite into a staged copy of an unencrypted iPhone backup.
    Inject {
        /// Source iPhone backup directory (contains Manifest.db); never modified.
        #[arg(long)]
        backup: PathBuf,
        /// Directory to stage the patched copy of the backup into.
        #[arg(long)]
        out_backup: PathBuf,
        /// The converted ChatStorage.sqlite to inject.
        #[arg(long)]
        chat_storage: PathBuf,
        /// Optional directory with Android WhatsApp media files to stage too.
        #[arg(long)]
        media_dir: Option<PathBuf>,
        /// Target a WhatsApp Business backup instead of the standard app.
        #[arg(long)]
        business: bool,
        /// Report what would happen; creates no files.
        #[arg(long)]
        dry_run: bool,
        /// Overwrite an existing --out-backup directory.
        #[arg(long)]
        force: bool,
    },
    /// [Experimental] Pull WhatsApp backup files from Google Drive appDataFolder.
    Pull {
        /// Acknowledge experimental Google Drive pull support.
        #[arg(long)]
        experimental: bool,
        /// Environment variable holding your Android backup auth token.
        #[arg(long, default_value = "WAG2I_GDRIVE_TOKEN")]
        token_env: String,
        /// Google account email for gpsoauth master-token exchange.
        #[arg(long)]
        email: Option<String>,
        /// Environment variable holding your Android master token (aas_et/...).
        #[arg(long, default_value = "WAG2I_MASTER_TOKEN")]
        master_token_env: String,
        /// Android device ID for gpsoauth exchange.
        #[arg(long, default_value = "0123456789abcdef")]
        android_id: String,
        /// Output directory for downloaded backup files.
        #[arg(long)]
        out_dir: PathBuf,
        /// List remote entries without downloading.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run a full staged end-to-end verification pipeline (decrypt -> template convert -> staged inject).
    Verify {
        /// Path to msgstore.db.crypt15 (or let --pull download it first).
        #[arg(long)]
        crypt15: PathBuf,
        /// 64-character hex E2EE backup key.
        #[arg(long)]
        key: String,
        /// Path to existing unencrypted iPhone backup directory (never modified).
        #[arg(long)]
        backup: PathBuf,
        /// Staging workspace directory for decrypted DB, converted ChatStorage, and staged backup.
        #[arg(long)]
        work_dir: PathBuf,
        /// Optional Android media directory to stage alongside ChatStorage.sqlite.
        #[arg(long)]
        media_dir: Option<PathBuf>,
        /// Target WhatsApp Business (WhatsAppSMB) instead of standard WhatsApp.
        #[arg(long)]
        business: bool,
        /// Dry-run conversion and injection without writing staged backup files.
        #[arg(long)]
        dry_run: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Doctor { business } => {
            let app = if business {
                wag2i_iosbackup::WhatsAppApp::Business
            } else {
                wag2i_iosbackup::WhatsAppApp::Standard
            };
            println!("wag2i doctor — checking Windows iPhone backup paths:");
            for root in wag2i_iosbackup::default_windows_backup_roots() {
                let status = if root.exists() { "FOUND" } else { "missing" };
                println!("  [{status}] {}", root.display());
            }
            println!(
                "Expected ChatStorage.sqlite fileID: {}",
                wag2i_iosbackup::compute_file_id(
                    app.domain(),
                    wag2i_iosbackup::CHAT_STORAGE_REL_PATH
                )
            );
        }
        Commands::Decrypt { key, input, output } => {
            let raw =
                fs::read(&input).with_context(|| format!("cannot read {}", input.display()))?;
            let root_key = wag2i_crypto::parse_hex_key(&key)?;
            let db_bytes = wag2i_crypto::decrypt_crypt15(&raw, &root_key)?;
            fs::write(&output, &db_bytes)
                .with_context(|| format!("cannot write {}", output.display()))?;
            println!("Decrypted {} bytes -> {}", db_bytes.len(), output.display());
        }
        Commands::Convert {
            input,
            template,
            output,
            dry_run,
        } => {
            let report = wag2i_schema::convert_msgstore_with_template(
                &input,
                template.as_deref(),
                &output,
                dry_run,
            )
            .with_context(|| format!("cannot convert {}", input.display()))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Commands::Pull {
            experimental,
            token_env,
            email,
            master_token_env,
            android_id,
            out_dir,
            dry_run,
        } => {
            if !experimental {
                anyhow::bail!(
                    "`wag2i pull` is experimental. Re-run with `--experimental` or use local `--input msgstore.db.crypt15` with `wag2i decrypt`."
                );
            }
            let token_set = std::env::var(&token_env)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .is_some();
            if !token_set {
                let email = email.ok_or_else(|| {
                    anyhow::anyhow!(
                        "no {token_env} set: export a Bearer token or pass --email with {master_token_env}"
                    )
                })?;
                let master = std::env::var(&master_token_env)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        wag2i_gdrive::GDriveError::MissingAuthToken(master_token_env.clone())
                    })?;
                let token = wag2i_gdrive::exchange_master_token(&wag2i_gdrive::GpsOAuthConfig {
                    email,
                    master_token: master,
                    android_id,
                    auth_url: wag2i_gdrive::DEFAULT_ANDROID_AUTH_URL.into(),
                })?;
                std::env::set_var(&token_env, &token);
            }
            let cfg = wag2i_gdrive::PullConfig {
                token_env,
                out_dir,
                dry_run,
            };
            let transport = wag2i_gdrive::HttpDriveTransport::default();
            let report = wag2i_gdrive::pull_backup_with_transport(&cfg, &transport)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Commands::Verify {
            crypt15,
            key,
            backup,
            work_dir,
            media_dir,
            business,
            dry_run,
        } => {
            std::fs::create_dir_all(&work_dir)?;
            let app = if business {
                wag2i_iosbackup::WhatsAppApp::Business
            } else {
                wag2i_iosbackup::WhatsAppApp::Standard
            };

            let raw = std::fs::read(&crypt15)?;
            let parsed_key = wag2i_crypto::parse_hex_key(&key)?;
            let decrypted_bytes = wag2i_crypto::decrypt_crypt15(&raw, &parsed_key)?;
            let decrypted_db = work_dir.join("msgstore.db");
            std::fs::write(&decrypted_db, decrypted_bytes)?;

            let chat_fid = wag2i_iosbackup::compute_file_id(
                app.domain(),
                wag2i_iosbackup::CHAT_STORAGE_REL_PATH,
            );
            let template_db = backup.join(&chat_fid[..2]).join(&chat_fid);
            if !template_db.exists() {
                anyhow::bail!(
                    "Real iPhone ChatStorage.sqlite template not found at {}",
                    template_db.display()
                );
            }

            let out_chat_db = work_dir.join("ChatStorage.sqlite");
            let report = wag2i_schema::convert_msgstore_with_template(
                &decrypted_db,
                Some(&template_db),
                &out_chat_db,
                dry_run,
            )?;

            let staged_backup = work_dir.join("staged-ios-backup");
            let injected_fid = wag2i_iosbackup::stage_and_inject_chat_storage_for_app(
                &backup,
                &staged_backup,
                &out_chat_db,
                dry_run,
                true,
                app,
            )?;

            // Stage media for real when --media-dir is given (dry-run only
            // reports; the template DB carries the same ZWAMEDIAITEM rows).
            let media_report = if let Some(ref mdir) = media_dir {
                let db = if dry_run {
                    template_db.as_path()
                } else {
                    out_chat_db.as_path()
                };
                let (items, unresolved) = wag2i_iosbackup::collect_media_items(db, mdir)?;
                if dry_run {
                    Some(serde_json::json!({
                        "dry_run": true,
                        "items": items.len(),
                        "unresolved": unresolved
                    }))
                } else {
                    let staged =
                        wag2i_iosbackup::stage_media_for_app(&staged_backup, &items, false, app)?;
                    Some(serde_json::json!({
                        "staged": staged,
                        "unresolved": unresolved
                    }))
                }
            } else {
                None
            };

            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "verified": true,
                    "dry_run": dry_run,
                    "app": if business { "business" } else { "standard" },
                    "decrypted_db": decrypted_db,
                    "template_db": template_db,
                    "staged_backup": staged_backup,
                    "injected_file_id": injected_fid,
                    "media": media_report,
                    "conversion": report,
                }))?
            );
        }
        Commands::Inject {
            backup,
            out_backup,
            chat_storage,
            media_dir,
            business,
            dry_run,
            force,
        } => {
            let app = if business {
                wag2i_iosbackup::WhatsAppApp::Business
            } else {
                wag2i_iosbackup::WhatsAppApp::Standard
            };
            let file_id = wag2i_iosbackup::stage_and_inject_chat_storage_for_app(
                &backup,
                &out_backup,
                &chat_storage,
                dry_run,
                force,
                app,
            )?;
            let mode = if dry_run { "DRY RUN" } else { "INJECTED" };
            println!("[{mode}] fileID = {file_id}");
            if !dry_run {
                println!("Staged backup: {}", out_backup.display());
            }
            if let Some(media_dir) = media_dir {
                let (items, unresolved) =
                    wag2i_iosbackup::collect_media_items(&chat_storage, &media_dir)?;
                if dry_run {
                    println!(
                        "[DRY RUN] Would stage {} media item(s) ({} unresolved)",
                        items.len(),
                        unresolved
                    );
                } else {
                    let staged =
                        wag2i_iosbackup::stage_media_for_app(&out_backup, &items, false, app)?;
                    println!("[INJECTED] Staged {staged} media item(s) ({unresolved} unresolved)");
                }
            }
        }
    }

    Ok(())
}
