$ErrorActionPreference = "Stop"

$root = Resolve-Path (Join-Path $PSScriptRoot "..")
$manifestPath = Join-Path $root "crates\si-ui\Cargo.toml"
$manifest = Get-Content -LiteralPath $manifestPath -Raw
$versionMatch = [regex]::Match($manifest, '(?m)^version\s*=\s*"([^"]+)"')

if (-not $versionMatch.Success) {
    throw "Could not read the Storage Insight package version."
}
if ($env:OS -ne "Windows_NT") {
    throw "The portable release package must be built on Windows."
}

$rustcInfo = rustc -vV
$hostLine = $rustcInfo | Where-Object { $_ -like "host:*" } | Select-Object -First 1
if ($hostLine -notmatch "x86_64-pc-windows-msvc") {
    throw "The current release workflow supports the x86_64-pc-windows-msvc target only."
}

$version = $versionMatch.Groups[1].Value
$outputDirectory = Join-Path $root "dist"
$packageName = "Storage-Insight-$version-windows-x64.zip"
$packagePath = Join-Path $outputDirectory $packageName
if (Test-Path -LiteralPath $packagePath) {
    throw "The release package already exists: $packagePath"
}

Push-Location $root
try {
    cargo build --release -p storage-insight
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo release build failed with exit code $LASTEXITCODE."
    }
}
finally {
    Pop-Location
}

$executable = Join-Path $root "target\release\storage-insight.exe"
if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) {
    throw "Release executable was not produced: $executable"
}

$versionInfo = (Get-Item -LiteralPath $executable).VersionInfo
if ($versionInfo.ProductName -ne "Storage Insight") {
    throw "The executable is missing the expected Windows product metadata."
}

New-Item -ItemType Directory -Path $outputDirectory -Force | Out-Null
$stagingDirectory = Join-Path ([System.IO.Path]::GetTempPath()) (
    "storage-insight-release-" + [guid]::NewGuid().ToString("N")
)
New-Item -ItemType Directory -Path $stagingDirectory | Out-Null

try {
    Copy-Item -LiteralPath $executable -Destination $stagingDirectory
    Copy-Item -LiteralPath (Join-Path $root "README.md") -Destination $stagingDirectory
    Copy-Item -LiteralPath (Join-Path $root "RELEASE_NOTES.md") -Destination $stagingDirectory
    $buildInfo = @(
        "Product: Storage Insight"
        "Version: $version"
        "Target: x86_64-pc-windows-msvc"
        "Built (UTC): $([DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ'))"
    ) -join [Environment]::NewLine
    [System.IO.File]::WriteAllText(
        (Join-Path $stagingDirectory "BUILD_INFO.txt"),
        $buildInfo,
        [System.Text.UTF8Encoding]::new($false)
    )
    Compress-Archive -Path (Join-Path $stagingDirectory "*") -DestinationPath $packagePath
}
finally {
    if (Test-Path -LiteralPath $stagingDirectory) {
        Remove-Item -LiteralPath $stagingDirectory -Recurse -Force
    }
}

Write-Host "Portable release package created: $packagePath"
