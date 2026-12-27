# wag2i — WhatsApp Google Drive (`.crypt15`) to iOS Transfer CLI

[![CI](https://github.com/smresponsibilities/whatsapp-gdrive-to-ios/actions/workflows/ci.yml/badge.svg)](https://github.com/smresponsibilities/whatsapp-gdrive-to-ios/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/smresponsibilities/whatsapp-gdrive-to-ios)](https://github.com/smresponsibilities/whatsapp-gdrive-to-ios/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**`wag2i`** is a local-first, open-source Rust CLI that transfers WhatsApp chat history and media from **Android / Google Drive `.crypt15` backups** into an **existing iPhone backup** — **without iCloud, without factory-resetting your iPhone, and without paid third-party tools.**

## Table of Contents

1. [Why `wag2i`?](#why-wag2i)
2. [Feature Matrix](#feature-matrix)
3. [Architecture](#architecture)
4. [Installation](#installation)
5. [Prerequisites](#prerequisites)
6. [Quick Start (Windows PowerShell)](#quick-start-windows-powershell)
7. [Pulling Backups From Google Drive (`wag2i pull`)](#pulling-backups-from-google-drive-wag2i-pull)
8. [Full Command Reference](#full-command-reference)
9. [Safety & CoreData Guarantees](#safety--coredata-guarantees)
10. [Development & CI](#development--ci)

## Why `wag2i`?

| Method | Factory Reset Required? | Requires iCloud? | Paid Software? | Local-First / Open Source? |
| :--- | :---: | :---: | :---: | :---: |
| Apple "Move to iOS" | Yes | No | No | No |
| Paid Transfer Suites | No | No | Yes ($30–$60) | No |
| **`wag2i` (this tool)** | **No** | **No** | **No (MIT)** | **Yes (100% Rust)** |

## Feature Matrix

- **`.crypt15` Decryption (`wag2i-crypto`):** 64-character hex E2EE key validation, WhatsApp `encryptionLoop` HMAC-SHA256 key derivation, protobuf IV framing with strict bounds checks, AES-256-GCM decryption, and gzip decompression.
- **CoreData Template Merging (`wag2i-schema`):** Converts Android `msgstore.db` (`chat`, `jid`, `message`, `message_media`, `message_quoted`, `message_add_on_reaction`, `jid_map`) into your iPhone's real `ChatStorage.sqlite` template — preserving `Z_METADATA`, `Z_MODELCACHE`, and updating `Z_PRIMARYKEY.Z_MAX`, `Z_ENT`, `Z_OPT`, `ZMESSAGECOUNTER`, `ZLASTMESSAGEDATE`, and `ZLASTMESSAGE`.
- **Parity Support:** Replies/quotes (`ZPARENTMESSAGE`), emoji reactions (`ZREACTIONTEXT`), `@lid` → phone JID resolution, media linking (`ZWAMEDIAITEM`), and **WhatsApp Business** (`--business` / `WhatsAppSMB`).
- **Safe iOS Backup Injection (`wag2i-iosbackup`):** Staged copy by default (never mutates `%APPDATA%\Apple Computer\MobileSync\Backup` in place without `--force`), raw 20-byte SHA-1 `fileID` lookups, byte-for-byte preservation of existing `MBFile` blobs, and valid `bplist00` `NSKeyedArchiver` `MBFile` synthesis for newly injected media.
- **Google Drive `appDataFolder` Pull (`wag2i-gdrive`):** Pulls backups via WhatsApp's dedicated backup API (`backup.googleapis.com/v1/clients/wa/backups`) using a Bearer token (`WAG2I_GDRIVE_TOKEN`) or Android `gpsoauth` master-token exchange (`WAG2I_MASTER_TOKEN`), with pagination, MD5 verification (base64 or hex) and resume-skip.
- **Built-in Verifier (`wag2i verify`):** Runs `decrypt → template convert → staged inject` in one non-destructive command.

## Architecture

| Crate | Responsibility |
| :--- | :--- |
| `crates/wag2i-crypto` | `.crypt15` key parsing, HMAC-SHA256 derivation, protobuf header walker, AES-256-GCM + gunzip |
| `crates/wag2i-schema` | Android SQLite → iOS CoreData `ChatStorage.sqlite` conversion, template merging, replies/reactions/`@lid`/media |
| `crates/wag2i-iosbackup` | Staged iTunes/Apple Devices backup copying, SHA-1 `fileID`, `Manifest.db` patching, `bplist00` `MBFile` synthesis |
| `crates/wag2i-gdrive` | Google Drive v3 `appDataFolder` HTTP client (`ureq`/rustls), `gpsoauth` token exchange, MD5 verification |
| `crates/wag2i-cli` | `wag2i` binary (`doctor`, `pull`, `decrypt`, `convert`, `inject`, `verify`) |

## Installation

### Option 1: GitHub Releases (Recommended on Windows)

Download `wag2i-vX.Y.Z-x86_64-pc-windows-msvc.zip` and `.sha256` from [Releases](https://github.com/smresponsibilities/whatsapp-gdrive-to-ios/releases):

```powershell
Get-FileHash .\wag2i-vX.Y.Z-x86_64-pc-windows-msvc.zip -Algorithm SHA256
Get-Content .\wag2i-vX.Y.Z-x86_64-pc-windows-msvc.zip.sha256
```

### Option 2: Scoop / WinGet

Stamped `wag2i.json` (Scoop) and `smresponsibilities.wag2i.yaml` (WinGet) manifests are attached to every GitHub Release.

### Option 3: Build From Source

```powershell
cargo build --release --workspace
.\target\release\wag2i.exe --help
```

## Prerequisites

- Unencrypted local iPhone backup created via Apple Devices (Windows) or Finder (macOS) with WhatsApp already installed on the iPhone.
- Your 64-character hex E2EE backup key (from WhatsApp → Settings → Chats → Chat backup → End-to-end encrypted backup).
- `msgstore.db.crypt15` — either copied from Android (`Internal Storage\Android\media\com.whatsapp\WhatsApp\Databases\`) or pulled via `wag2i pull --experimental`.

## Quick Start (Windows PowerShell)

### One-Command Staged Verification (Recommended First Run)

```powershell
.\wag2i.exe verify `
  --crypt15 "D:\tmp\msgstore.db.crypt15" `
  --key "<YOUR_64_CHAR_HEX_KEY>" `
  --backup "$env:APPDATA\Apple Computer\MobileSync\Backup\<UDID>" `
  --work-dir "D:\tmp\wag2i-verify" `
  --dry-run
```

Remove `--dry-run` to generate the staged iPhone backup inside `D:\tmp\wag2i-verify\staged-ios-backup` without touching your original backup.

### Step-by-Step Pipeline

```powershell
# 1. Check backup discovery and expected ChatStorage.sqlite fileID
.\wag2i.exe doctor

# 2. Decrypt .crypt15 -> msgstore.db
.\wag2i.exe decrypt --key "<YOUR_64_CHAR_HEX_KEY>" --input "D:\tmp\msgstore.db.crypt15" --output "D:\tmp\msgstore.db"

# 3. Convert into a copy of your real iPhone ChatStorage.sqlite template
.\wag2i.exe convert `
  --input "D:\tmp\msgstore.db" `
  --template "$env:APPDATA\Apple Computer\MobileSync\Backup\<UDID>\7c\7c7fba66680ef796b916b067077cc246adacf01d" `
  --output "D:\tmp\ChatStorage.sqlite"

# 4. Stage into a copy of your iPhone backup (+ optional media)
.\wag2i.exe inject `
  --backup "$env:APPDATA\Apple Computer\MobileSync\Backup\<UDID>" `
  --out-backup "D:\tmp\staged-ios-backup" `
  --chat-storage "D:\tmp\ChatStorage.sqlite" `
  --media-dir "D:\tmp\WhatsApp\Media"
```

## Pulling Backups From Google Drive (`wag2i pull`)

WhatsApp stores Android backups in Google Drive's hidden `appDataFolder`. `wag2i pull --experimental` supports two auth modes:

- **Direct Bearer Token (`WAG2I_GDRIVE_TOKEN`):**

  ```powershell
  $env:WAG2I_GDRIVE_TOKEN = "<YOUR_BEARER_TOKEN>"
  .\wag2i.exe pull --experimental --out-dir "D:\tmp\gdrive-backup"
  ```

- **Android Master Token (`gpsoauth` exchange via `WAG2I_MASTER_TOKEN`):**

  ```powershell
  $env:WAG2I_MASTER_TOKEN = "aas_et/..."
  .\wag2i.exe pull --experimental --email "you@gmail.com" --out-dir "D:\tmp\gdrive-backup"
  ```

## Full Command Reference

| Command | Purpose | Key Flags |
|---|---|---|
| `wag2i doctor` | Detects Windows/macOS iPhone backup roots & prints expected fileID | `--business` |
| `wag2i pull` | Downloads `.crypt15` & media from Google Drive `appDataFolder` | `--experimental`, `--out-dir`, `--token-env`, `--email`, `--master-token-env`, `--dry-run` |
| `wag2i decrypt` | Decrypts `.crypt15` using 64-char hex key | `--key`, `--input`, `--output` |
| `wag2i convert` | Converts Android `msgstore.db` → iOS `ChatStorage.sqlite` | `--input`, `--output`, `--template`, `--dry-run` |
| `wag2i inject` | Stages `ChatStorage.sqlite` & media into an iOS backup copy | `--backup`, `--out-backup`, `--chat-storage`, `--media-dir`, `--business`, `--dry-run`, `--force` |
| `wag2i verify` | Runs full staged verification (decrypt → convert `--template` → inject) | `--crypt15`, `--key`, `--backup`, `--work-dir`, `--media-dir`, `--business`, `--dry-run` |

## Safety & CoreData Guarantees

- **Non-destructive by default:** `wag2i inject` refuses to mutate an existing backup in place unless `--force` is explicitly passed. Always use `--out-backup`.
- **Dry-run purity:** `--dry-run` across `pull`, `convert`, `inject`, and `verify` performs zero destination writes.
- **Valid `Manifest.db` metadata:** `fileID` rows are matched as either 40-char hex TEXT or raw 20-byte BLOB (both typings occur in real Apple backups); existing `MBFile` blobs have their `Size`/`Digest` patched so restore accepts the replaced database; stale `ChatStorage.sqlite-wal`/`-shm` rows and files are purged so iOS cannot replay old WAL pages; newly added media rows receive valid `bplist00` `NSKeyedArchiver` `MBFile` plists.

## Development & CI

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --nocapture
```

GitHub Actions runs full Windows lint/test/release builds plus Ubuntu and macOS workspace tests on every push.
