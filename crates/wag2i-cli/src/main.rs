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
        /// Output directory for downloaded backup files.
        #[arg(long)]
        out_dir: PathBuf,
        /// List remote entries without downloading.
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
            out_dir,
            dry_run,
        } => {
            if !experimental {
                anyhow::bail!(
                    "`wag2i pull` is experimental. Re-run with `--experimental` or use local `--input msgstore.db.crypt15` with `wag2i decrypt`."
                );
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
