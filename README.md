# whatsapp-gdrive-to-ios (wag2i)

[![CI](https://github.com/smresponsibilities/whatsapp-gdrive-to-ios/actions/workflows/ci.yml/badge.svg)](https://github.com/smresponsibilities/whatsapp-gdrive-to-ios/actions/workflows/ci.yml)

Free, local-first Rust CLI to transfer WhatsApp chats from a Google Drive backup
(`.crypt15`) or Android `msgstore.db` to an iPhone — no iCloud, no factory reset,
no paid subscriptions.

No local Rust toolchain is required: GitHub Actions `windows-latest` builds, lints
and tests every push, and every CI run publishes `wag2i.exe` (with SHA-256) as a
downloadable artifact.

## Quick Start (PowerShell)

```powershell
cargo build --release
.\target\release\wag2i.exe doctor
.\target\release\wag2i.exe decrypt --key <64_HEX_KEY> --input msgstore.db.crypt15 --output msgstore.db
.\target\release\wag2i.exe convert --input msgstore.db --output ChatStorage.sqlite --dry-run
.\target\release\wag2i.exe inject --backup "$env:APPDATA\Apple Computer\MobileSync\Backup\<UDID>" --chat-storage ChatStorage.sqlite --out-backup "$env:USERPROFILE\Desktop\staged-backup"
```

Or skip the build entirely: download `wag2i.exe` from the latest green CI run's
artifact (`wag2i-windows-x64`), verify it with the bundled `.sha256`, and run the
commands above.

## Commands

| Command | What it does |
|---|---|
| `wag2i doctor` | Locates Windows Apple Devices / iTunes backup folders (exits 0 even when none exist yet) and prints the expected `ChatStorage.sqlite` fileID. |
| `wag2i decrypt` | Decrypts a `.crypt15` backup (WhatsApp `encryptionLoop` HMAC-SHA256 + AES-256-GCM + gunzip) using the 64-digit hex key. Bad keys, truncated files or tampered backups fail with a clear non-zero exit. |
| `wag2i convert` | Converts Android `msgstore.db` into an iOS CoreData `ChatStorage.sqlite` (Unix epoch → CoreData 2001 epoch), with a dry-run report. `--dry-run` never creates or modifies the output file. Optional Android columns (`subject`, `archived`, `key_id`, `text_data`, `message_type`) are guarded so schema variations do not crash. |
| `wag2i inject` | Stages the converted database into an unencrypted local iPhone backup (SHA-1 fileID + `Manifest.db` patch). |

### Safe injection

`wag2i inject` never mutates a real backup directory unless you tell it to:

```powershell
# Recommended: stage a full copy of the backup and patch the copy.
wag2i inject --backup <UDID-dir> --chat-storage ChatStorage.sqlite --out-backup <staged-dir>

# Explicitly patch the real backup directory in place.
wag2i inject --backup <UDID-dir> --chat-storage ChatStorage.sqlite --force

# Preview: creates no files, touches nothing.
wag2i inject --backup <UDID-dir> --chat-storage ChatStorage.sqlite --out-backup <staged-dir> --dry-run
```

When a `Files` row for `ChatStorage.sqlite` already exists in `Manifest.db`, its
MBFile blob is preserved byte-for-byte; `fileID` is written as the raw 20-byte
SHA-1 blob, exactly as iTunes stores it.

## Workspace

- `crates/wag2i-crypto` — crypt15 key derivation, AES-256-GCM, gunzip
- `crates/wag2i-schema` — msgstore.db → ChatStorage.sqlite + conversion report
- `crates/wag2i-iosbackup` — Windows backup discovery + staged Manifest.db patcher
- `crates/wag2i-cli` — the `wag2i` binary (clap)

## CI & Releases

- **CI** (`.github/workflows/ci.yml`, `windows-latest`): `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test --workspace`, release build, CLI smoke tests, SHA-256 + artifact upload of `wag2i.exe`.
- **Release** (`.github/workflows/release.yml`): pushing a tag `v*` builds, zips `wag2i.exe` + `README.md`, generates a SHA-256 checksum and publishes a GitHub Release.

## Roadmap

- **v0.2** — Media injection: `message_media` → `ZWAMEDIAITEM` (`ZMEDIALOCALPATH`), copy files into `AppDomainGroup-group.net.whatsapp.WhatsApp.shared`, register SHA-1s in `Manifest.db`.
- **v0.3** — `wag2i pull`: download `msgstore.db.crypt15` + media from Google Drive `appDataFolder` via Google Play Services OAuth (gpsoauth), with resume and MD5 verification.
- **v0.4** — Parity & shipping: replies/quotes (`message_quoted`), reactions, `@lid` mapping, WhatsApp Business support, WinGet / Scoop / Homebrew bundles.
