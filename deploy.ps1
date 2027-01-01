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

$LocalKepHelper = Join-Path $RepoRoot "kep-helper\sign.js"
if (-not (Test-Path $LocalKepHelper)) {
    throw "KEP helper not found at $LocalKepHelper"
}

Write-Host "==> Uploading binary and kep-helper/sign.js to ${Server}:/tmp/ ..."
scp $LocalBin "${Server}:/tmp/fop-bot.new"
if ($LASTEXITCODE -ne 0) {
    throw "SCP upload of fop-bot failed"
}
scp $LocalKepHelper "${Server}:/tmp/sign.js.new"
if ($LASTEXITCODE -ne 0) {
    throw "SCP upload of sign.js failed"
}

Write-Host "==> Installing binary and sign.js, restarting fop-bot service..."
ssh $Server "sudo install -o fopbot -g fopbot -m 755 /tmp/fop-bot.new ${RemoteDir}/fop-bot && sudo install -o fopbot -g fopbot -m 644 /tmp/sign.js.new ${RemoteDir}/kep-helper/sign.js && rm -f /tmp/fop-bot.new /tmp/sign.js.new && sudo systemctl restart fop-bot && sudo systemctl status fop-bot --no-pager -l"
if ($LASTEXITCODE -ne 0) {
    throw "Remote install/restart failed"
}

Write-Host "==> Deployment completed successfully."
