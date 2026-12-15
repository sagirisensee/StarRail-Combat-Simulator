# Build pure-static WASM bundle + pruned web data chunks for zero-backend / Bilibili Toy deployment.
param(
    [switch]$PackData,
    [switch]$BuildWeb
)

$ErrorActionPreference = "Stop"

Write-Host "[1/3] Building hsr_wasm (wasm32-unknown-unknown --release)..." -ForegroundColor Cyan
cargo build --target wasm32-unknown-unknown --release -p hsr_wasm
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$wasmPath = "target/wasm32-unknown-unknown/release/hsr_wasm.wasm"
$outWasmDir = "web/public/wasm"
New-Item -ItemType Directory -Force -Path $outWasmDir | Out-Null

if (Get-Command wasm-bindgen -ErrorAction SilentlyContinue) {
    Write-Host "[2/3] Generating JS bindings via wasm-bindgen -> $outWasmDir ..." -ForegroundColor Cyan
    wasm-bindgen --target web --out-dir $outWasmDir $wasmPath
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} else {
    Write-Warning "wasm-bindgen CLI not found on PATH. Install with: cargo install wasm-bindgen-cli"
    Write-Host "Raw WASM binary is ready at: $wasmPath" -ForegroundColor Yellow
}

if ($PackData) {
    Write-Host "[2.5/3] Packing pruned static data chunks -> web/public/data ..." -ForegroundColor Cyan
    if (-not (Test-Path "target/release/hsr.exe")) {
        cargo build --release -p hsr_cli
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    .\target\release\hsr.exe pack-web-data --out web/public/data --verify
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

if ($BuildWeb) {
    Write-Host "[3/3] Building frontend (pnpm run build)..." -ForegroundColor Cyan
    Push-Location web
    try {
        pnpm run build
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
    }
}

Write-Host "Done!" -ForegroundColor Green
