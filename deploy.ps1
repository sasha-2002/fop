param(
    [string]$Server = "ubuntu@144.24.189.7",
    [string]$RemoteDir = "/var/www/fop-bot"
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$OutDir = Join-Path $RepoRoot "target-linux"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

Write-Host "==> Building Linux x86_64 release binary via Docker (rust:1-bookworm)..."
docker run --rm `
    -v "${RepoRoot}:/src" `
    -v fop-bot-cargo-registry:/usr/local/cargo/registry `
    -v fop-bot-linux-target:/target `
    -e CARGO_TARGET_DIR=/target `
    -w /src `
    rust:1-bookworm `
    sh -c "cargo test && cargo build --release && cp /target/release/fop-bot /src/target-linux/fop-bot"

if ($LASTEXITCODE -ne 0) {
    throw "Docker build failed with exit code $LASTEXITCODE"
}

$LocalBin = Join-Path $OutDir "fop-bot"
if (-not (Test-Path $LocalBin)) {
    throw "Compiled binary not found at $LocalBin"
}

Write-Host "==> Uploading binary only to ${Server}:/tmp/fop-bot.new ..."
scp $LocalBin "${Server}:/tmp/fop-bot.new"
if ($LASTEXITCODE -ne 0) {
    throw "SCP upload failed"
}

Write-Host "==> Installing binary and restarting fop-bot service..."
ssh $Server "sudo install -o fopbot -g fopbot -m 755 /tmp/fop-bot.new ${RemoteDir}/fop-bot && rm -f /tmp/fop-bot.new && sudo systemctl restart fop-bot && sudo systemctl status fop-bot --no-pager -l"
if ($LASTEXITCODE -ne 0) {
    throw "Remote install/restart failed"
}

Write-Host "==> Deployment completed successfully."
