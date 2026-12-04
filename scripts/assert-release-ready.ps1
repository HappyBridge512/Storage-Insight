$ErrorActionPreference = "Stop"

$root = Resolve-Path (Join-Path $PSScriptRoot "..")
$manifestPath = Join-Path $root "crates\si-ui\Cargo.toml"
$manifest = Get-Content -LiteralPath $manifestPath -Raw
$versionMatch = [regex]::Match($manifest, '(?m)^version\s*=\s*"([^"]+)"')

if (-not $versionMatch.Success) {
    throw "Could not read the Storage Insight package version."
}

$requiredFiles = @(
    "Cargo.lock",
    "assets\storage-insight.ico",
    "crates\si-ui\build.rs",
    "scripts\package-portable.ps1",
    "RELEASE_NOTES.md"
)

foreach ($relativePath in $requiredFiles) {
    $path = Join-Path $root $relativePath
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Required Rust release file is missing: $relativePath"
    }
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "Rust Cargo was not found on PATH."
}

Write-Host "Rust workspace release configuration OK (Storage Insight $($versionMatch.Groups[1].Value))."
