param(
    [Parameter(Mandatory=$true)][string]$Wag2iExe,
    [Parameter(Mandatory=$true)][string]$Crypt15Path,
    [Parameter(Mandatory=$true)][string]$HexKey64,
    [Parameter(Mandatory=$true)][string]$IosBackupDir,
    [string]$WorkDir = "D:\tmp\wag2i-verify",
    [switch]$Business
)

$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

$bizFlag = if ($Business) { @("--business") } else { @() }
$decryptedDb = Join-Path $WorkDir "msgstore.db"
$outChatStorage = Join-Path $WorkDir "ChatStorage.sqlite"
$stagedBackup = Join-Path $WorkDir "staged-ios-backup"

Write-Host "[1/5] Running doctor..."
& $Wag2iExe doctor @bizFlag

Write-Host "[2/5] Decrypting real .crypt15..."
& $Wag2iExe decrypt --key $HexKey64 --input $Crypt15Path --output $decryptedDb

Write-Host "[3/5] Locating real iPhone ChatStorage.sqlite template..."
$chatFileId = if ($Business) {
    # Let doctor output guide or compute standard vs business
    (& $Wag2iExe doctor --business | Select-String "fileID:").ToString().Split(":")[-1].Trim()
} else {
    "7c7fba66680ef796b916b067077cc246adacf01d"
}
$templateDb = Join-Path (Join-Path $IosBackupDir $chatFileId.Substring(0,2)) $chatFileId
if (-not (Test-Path $templateDb)) { throw "Template ChatStorage.sqlite not found at $templateDb" }

Write-Host "[4/5] Dry-run + real CoreData template conversion..."
& $Wag2iExe convert --input $decryptedDb --output $outChatStorage --dry-run
& $Wag2iExe convert --input $decryptedDb --template $templateDb --output $outChatStorage

Write-Host "[5/5] Staged injection (original backup untouched)..."
& $Wag2iExe inject --backup $IosBackupDir --out-backup $stagedBackup --chat-storage $outChatStorage @bizFlag

Write-Host "DONE. Inspect $stagedBackup before restoring via Apple Devices / iTunes."
