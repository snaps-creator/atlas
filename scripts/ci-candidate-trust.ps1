# A disposable CI candidate has a per-run key. Previously shipped baselines
# and production releases always use the public key in the checkout.
function Set-CiCandidatePublicKey([string]$KeyFile) {
    if ($env:GITHUB_ACTIONS -ne 'true' -or ($env:GITHUB_REF -eq 'refs/heads/main' -and $env:GITHUB_EVENT_NAME -in @('push','workflow_dispatch'))) {
        throw 'A candidate trust root is restricted to non-release CI checkouts'
    }
    $configPath = (Resolve-Path -LiteralPath 'src-tauri/tauri.conf.json').Path
    $config = Get-Content -Raw -LiteralPath $configPath | ConvertFrom-Json
    $config.plugins.updater.pubkey = (Get-Content -LiteralPath $KeyFile -Raw).Trim()
    [IO.File]::WriteAllText($configPath, ($config | ConvertTo-Json -Depth 64), [Text.UTF8Encoding]::new($false))
}

function New-CiCandidateTrust {
    if ($env:GITHUB_ACTIONS -ne 'true' -or -not $env:RUNNER_TEMP -or $env:TAURI_SIGNING_PRIVATE_KEY) {
        throw 'An isolated CI runner without a release key is required'
    }
    $keyFile = Join-Path $env:RUNNER_TEMP ('atlas-ci-' + [guid]::NewGuid().ToString('N') + '.key')
    $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = [guid]::NewGuid().ToString('N')
    & npm.cmd run tauri -- signer generate --ci --password $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD --write-keys $keyFile | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not generate the CI verification key' }
    Set-CiCandidatePublicKey "$keyFile.pub"
    $env:TAURI_SIGNING_PRIVATE_KEY = (Get-Content -LiteralPath $keyFile -Raw).Trim()
    New-Item -Type Directory -Force -Path 'artifacts/release' | Out-Null
    Copy-Item -LiteralPath "$keyFile.pub" -Destination 'artifacts/release/ci-verification.pub'
}

function Invoke-WithCiCandidateTrust([bool]$FixtureMode, [scriptblock]$Action) {
    $publicKey = 'candidate-installer/ci-verification.pub'
    if (-not $FixtureMode) {
        if (Test-Path -LiteralPath $publicKey) { throw 'Release candidate included a CI trust root' }
        & $Action
        return
    }
    $path = (Resolve-Path -LiteralPath 'src-tauri/tauri.conf.json').Path
    $original = [IO.File]::ReadAllBytes($path)
    try {
        Set-CiCandidatePublicKey $publicKey
        & $Action
    } finally {
        [IO.File]::WriteAllBytes($path, $original)
    }
}
