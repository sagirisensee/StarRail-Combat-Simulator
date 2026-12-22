param(
    [string]$Filter = ""
)

$ErrorActionPreference = "Stop"

cargo test --workspace
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

cargo build --release -p hsr_cli
exit $LASTEXITCODE
