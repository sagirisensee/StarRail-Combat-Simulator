param(
    [string]$Filter = ""
)

$ErrorActionPreference = "Stop"

$env:CARGO_HOME = 'D:\Downloads\veritas-toolchain\cargo'
$env:RUSTUP_HOME = 'D:\Downloads\veritas-toolchain\rustup'
$env:PATH = 'D:\Downloads\veritas-toolchain\cargo\bin;D:\Downloads\veritas-toolchain\llvm\bin;' + $env:PATH
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = 'D:\Downloads\veritas-toolchain\llvm\bin\lld-link.exe'
$env:RUSTFLAGS = '-L native=D:\Downloads\veritas-toolchain\xwin-cache\xwin\crt\lib\x86_64 -L native=D:\Downloads\veritas-toolchain\xwin-cache\xwin\sdk\lib\ucrt\x86_64 -L native=D:\Downloads\veritas-toolchain\xwin-cache\xwin\sdk\lib\um\x86_64'

cargo test --manifest-path rust/Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

cargo build --release --manifest-path rust/Cargo.toml -p hsr_cli
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$cliArgs = @('reconcile')
if ($Filter -ne "") {
    $cliArgs += $Filter
} else {
    $cliArgs += '--all'
}

& .\rust\target\release\hsr.exe @cliArgs
exit $LASTEXITCODE
