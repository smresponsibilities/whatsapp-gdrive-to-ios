# whatsapp-gdrive-to-ios (wag2i)

[![CI](https://github.com/smresponsibilities/whatsapp-gdrive-to-ios/actions/workflows/ci.yml/badge.svg)](https://github.com/smresponsibilities/whatsapp-gdrive-to-ios/actions/workflows/ci.yml)

Free, local-first Rust CLI to transfer WhatsApp chats from a Google Drive backup
(`.crypt15`) or Android `msgstore.db` to an iPhone — no iCloud, no factory reset,
no paid subscriptions.

No local Rust toolchain is required: GitHub Actions `windows-latest` builds, lints
and tests every push, and every green CI run publishes `wag2i.exe` (with a
SHA-256 checksum) as a downloadable artifact.

## Quick Start (PowerShell)

```powershell
cargo build --release
.\target\release\wag2i.exe doctor
.\target\release\wag2i.exe decrypt --key <64_HEX_KEY> --input msgstore.db.crypt15 --output msgstore.db
.\target\release\wag2i.exe convert --input msgstore.db --output ChatStorage.sqlite --dry-run
.\target\release\wag2i.exe inject --backup "$env:APPDATA\Apple Computer\MobileSync\Backup\<UDID>" --out-backup "$env:USERPROFILE\Desktop\staged-backup" --chat-storage ChatStorage.sqlite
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

`wag2i inject` never touches the real backup directory: it stages a full copy of
the backup into `--out-backup` and patches the copy.

```powershell
# Stage a patched copy of the backup (recommended).
wag2i inject --backup <UDID-dir> --out-backup <staged-dir> --chat-storage ChatStorage.sqlite

# Also stage WhatsApp media (e.g. an extracted Android WhatsApp Media folder).
# Each ZWAMEDIAITEM is copied into the WhatsApp shared domain under
# Message/Media/<basename> and registered in Manifest.db by SHA-1 fileID.
wag2i inject --backup <UDID-dir> --out-backup <staged-dir> --chat-storage ChatStorage.sqlite --media-dir <whatsapp-media-dir>

# Preview: reports the fileID, creates no files.
wag2i inject --backup <UDID-dir> --out-backup <staged-dir> --chat-storage ChatStorage.sqlite --dry-run

# Re-run into an existing --out-backup directory (deletes and re-stages it).
wag2i inject --backup <UDID-dir> --out-backup <staged-dir> --chat-storage ChatStorage.sqlite --force
```

Details:

- `fileID` is written to `Manifest.db` as the raw 20-byte SHA-1 blob, exactly as
  iTunes stores it.
- When a `Files` row for `ChatStorage.sqlite` already exists, its MBFile blob is
  preserved byte-for-byte; only the domain/relativePath/flags columns are
  normalised.
- If there is no existing `Files` row for the fileID, `wag2i inject` refuses
  rather than synthesizing a blob for `ChatStorage.sqlite`. New **media** rows
  get a valid `bplist00` NSKeyedArchiver `MBFile` blob (path, size, mode,
  timestamps) synthesized automatically.

### Google Drive pull (experimental)

```powershell
wag2i pull --experimental --out-dir <out-dir>            # download backup files over HTTPS
wag2i pull --experimental --out-dir <out-dir> --dry-run  # list remote entries only
```

- The auth token is read from the `WAG2I_GDRIVE_TOKEN` environment variable
  (override with `--token-env`) and sent as a Bearer access token to the
  Google Drive v3 API in the `appDataFolder` space. Any valid Drive access
  token for the account holding the Android backup works today; gpsoauth
  token minting is the next step.
- Downloads are verified by MD5, already-verified files are skipped (resume),
  and mismatches fail fast with the offending filename.

### WhatsApp Business

```powershell
wag2i doctor --business   # prints the ChatStorage fileID for WhatsAppSMB.shared
wag2i inject --backup <UDID-dir> --out-backup <staged-dir> --chat-storage ChatStorage.sqlite --business
```

`--business` targets WhatsApp Business backups, whose shared container uses the
`AppDomainGroup-group.net.whatsapp.WhatsAppSMB.shared` domain (chat, media and
Manifest registration all follow it).

### Packaging

Every GitHub Release (v0.4.0+) also carries stamped Scoop and WinGet manifests
(`dist/wag2i.json`, `dist/smresponsibilities.wag2i.yaml`) with the real version
and SHA-256. Add this repository as a Scoop bucket to install with
`scoop install wag2i`, or submit the WinGet manifest to microsoft/winget-pkgs.

### CoreData template merge (v0.5.0+)

Real iOS WhatsApp databases carry Apple CoreData metadata (`Z_METADATA`,
`Z_MODELCACHE`, `Z_PRIMARYKEY`) that a bare schema lacks. To merge into a copy
of the iPhone's real `ChatStorage.sqlite` instead of creating a fresh one:

```powershell
wag2i convert --input msgstore.db --template "$env:APPDATA\Apple Computer\MobileSync\Backup\<UDID>\7c\7c7fba...f01d" --output ChatStorage.sqlite
```

The template is copied first, migrated rows are appended, and
`Z_PRIMARYKEY.Z_MAX`, `Z_ENT`/`Z_OPT` and the chat summary counters
(`ZMESSAGECOUNTER`, `ZLASTMESSAGEDATE`, `ZLASTMESSAGE`) are finalized
automatically.

### Real-device verification (v1.0.0 gate)

`scripts/verify-windows.ps1` runs the full pipeline against a real `.crypt15`
backup and a real unencrypted iPhone backup — strictly in a staging folder, the
original backup is never touched:

```powershell
.\scripts\verify-windows.ps1 -Wag2iExe .\wag2i.exe -Crypt15Path msgstore.db.crypt15 -HexKey64 <64_HEX_KEY> -IosBackupDir "$env:APPDATA\Apple Computer\MobileSync\Backup\<UDID>"
# add -Business for WhatsApp Business backups
```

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
