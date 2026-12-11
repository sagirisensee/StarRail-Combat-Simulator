param(
    [string]$Filter = "",
    [switch]$VerboseOutput
)

$ErrorActionPreference = "Stop"

$env:CARGO_HOME = 'D:\Downloads\veritas-toolchain\cargo'
$env:RUSTUP_HOME = 'D:\Downloads\veritas-toolchain\rustup'
$env:PATH = 'D:\Downloads\veritas-toolchain\cargo\bin;D:\Downloads\veritas-toolchain\llvm\bin;' + $env:PATH
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = 'D:\Downloads\veritas-toolchain\llvm\bin\lld-link.exe'
$env:RUSTFLAGS = '-L native=D:\Downloads\veritas-toolchain\xwin-cache\xwin\crt\lib\x86_64 -L native=D:\Downloads\veritas-toolchain\xwin-cache\xwin\sdk\lib\ucrt\x86_64 -L native=D:\Downloads\veritas-toolchain\xwin-cache\xwin\sdk\lib\um\x86_64'

cargo test --manifest-path rust/Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

maturin build --manifest-path rust/hsr_py/Cargo.toml --release -i python
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

pip install --force-reinstall --no-deps rust\target\wheels\hsr_kernel-0.1.0-cp312-cp312-win_amd64.whl
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$pyArgs = @('-B', 'scripts/rust_parity_matrix.py')
if ($Filter -ne "") { $pyArgs += @('--filter', $Filter) }
if ($VerboseOutput) { $pyArgs += '--verbose' }

python @pyArgs
exit $LASTEXITCODE
