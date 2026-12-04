param(
    [Parameter(Mandatory)][string]$SourceArchive,
    [Parameter(Mandatory)][string]$GoExecutable,
    [Parameter(Mandatory)][string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$pins = Get-Content -Raw (Join-Path $repo 'src-tauri/resources/xray-manifest.json') | ConvertFrom-Json
$archive = (Resolve-Path -LiteralPath $SourceArchive).Path
$go = (Resolve-Path -LiteralPath $GoExecutable).Path
$patch = Join-Path $PSScriptRoot 'xray-certificate-backport.patch'
function Assert-Digest([string]$Path, [string]$Expected) {
    if ((Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -ne $Expected) {
        throw "SHA-256 mismatch for $Path"
    }
}
Assert-Digest $archive ($pins.archiveSha256 -replace '^sha256:', '')
Assert-Digest $patch $pins.backportSha256
$dependencies = Join-Path $PSScriptRoot 'xray-dependency-updates.patch'
Assert-Digest $dependencies $pins.dependencyPatchSha256
$goVersion = & $go version
if ($LASTEXITCODE -or $goVersion -ne "go version $($pins.goToolchain) windows/amd64") {
    throw "Unexpected compiler: $goVersion"
}
$output = [IO.Path]::GetFullPath($OutputDirectory)
if (Test-Path -LiteralPath $output) { throw 'Use a new output directory' }
New-Item -ItemType Directory -Path $output | Out-Null
[IO.Compression.ZipFile]::ExtractToDirectory($archive, $output)
$source = Join-Path $output 'Xray-core-26.3.27'
$raw = Join-Path $output 'xray.exe'
$branded = Join-Path $output 'Atlas.Xray.exe'
Push-Location -LiteralPath $source
$previous=@{}
try {
    foreach ($setting in @{GOWORK='off'; CGO_ENABLED='0'; GOTOOLCHAIN='local'; GOFLAGS='-mod=readonly'; GOOS='windows'; GOARCH='amd64'; GOAMD64='v1'}.GetEnumerator()) {
        $previous[$setting.Key]=[Environment]::GetEnvironmentVariable($setting.Key,'Process')
        [Environment]::SetEnvironmentVariable($setting.Key,$setting.Value,'Process')
    }
    & git init --quiet
    if ($LASTEXITCODE) { throw 'Could not initialize isolated source directory' }
    & git apply --check --whitespace=error $patch $dependencies
    if ($LASTEXITCODE) { throw 'Upstream source does not match the patch' }
    & git apply --whitespace=error $patch $dependencies
    if ($LASTEXITCODE) { throw 'Backport failed' }
    & $go build -p 4 -buildvcs=false -trimpath -ldflags '-s -w -buildid=' -o $raw ./main
    if ($LASTEXITCODE) { throw 'Xray build failed' }
    & $go mod verify
    if ($LASTEXITCODE) { throw 'Module verification failed' }
    Assert-Digest $raw $pins.originalSha256
    Copy-Item -LiteralPath $raw -Destination $branded
    & (Join-Path $PSScriptRoot 'brand-core.ps1') -Executable $branded -Engine Xray -ComponentVersion 26.3.27.2
    Assert-Digest $branded $pins.brandedSha256
    Get-Item -LiteralPath $branded
} finally {
    foreach ($setting in $previous.GetEnumerator()) {
        [Environment]::SetEnvironmentVariable($setting.Key,$setting.Value,'Process')
    }
    Pop-Location
}
