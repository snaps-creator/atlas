# Exercises the embedded script without changing machine firewall rules or HKLM.
$ErrorActionPreference = 'Stop'
$sut = Join-Path $PSScriptRoot '../src-tauri/src/lan_trust.ps1'
$atlasExe = 'C:\Program Files\Atlas\versions\3.3.2-office\Atlas.exe'
$office = '192.168.1.0/24,192.168.2.0/24'
$rules = @{}
$registry = [pscustomobject]@{ Exists = $false; Value = $null }
$registry | Add-Member ScriptMethod GetValue { param($name,$default) return $this.Value }
$fail = @{ Name = ''; Registry = $false }
$tcp = 'Atlas-LAN-Diagnostics'
$udp = 'Atlas-LAN-Discovery'
$extraTcp = "$tcp-Trusted"
$extraUdp = "$udp-Trusted"
function Get-NetFirewallRule($PolicyStore,$Name,$ErrorAction) { $rules[$Name] }
function Get-NetFirewallApplicationFilter { process { $_ } }
function Get-NetFirewallAddressFilter { process { $_ } }
function Get-NetFirewallPortFilter { process { $_ } }
function New-NetFirewallRule($PolicyStore,$Name,$DisplayName,$Direction,$Action,$Enabled,$Profile,$Protocol,$LocalPort,$Program,$RemoteAddress) {
    if ($rules.ContainsKey($Name)) { throw "Duplicate $Name" }
    $rules[$Name] = [pscustomobject]@{ Program=$Program; Enabled=$Enabled; Name=$Name; DisplayName=$DisplayName; Profile=$Profile;
        Protocol=$Protocol; LocalPort=$LocalPort; RemoteAddress=$RemoteAddress; Direction=$Direction; Action=$Action; InterfaceAlias='Office VLAN' }
}
function Copy-NetFirewallRule($PolicyStore,$NewPolicyStore,$Name,$NewName) {
    if ($rules.ContainsKey($NewName)) { throw "Duplicate $NewName" }
    $rules[$NewName] = $rules[$Name].psobject.Copy()
    $rules[$NewName].Name = $NewName
}
function Set-NetFirewallRule($PolicyStore,$Name,$Program,$Enabled,$RemoteAddress,$NewDisplayName) {
    if ($Name -eq $fail.Name) { $fail.Name=''; throw 'Injected rule failure' }
    foreach ($key in @('Program','Enabled','RemoteAddress')) {
        if ($PSBoundParameters.ContainsKey($key)) { $rules[$Name].$key = $PSBoundParameters[$key] }
    }
    if ($NewDisplayName) { $rules[$Name].DisplayName = $NewDisplayName }
}
function Remove-NetFirewallRule($PolicyStore,$Name) { $rules.Remove($Name) }
function Test-Path($LiteralPath) { $registry.Exists }
function Get-Item($LiteralPath) { $registry }
function New-Item($Path,[switch]$Force) { $registry.Exists=$true }
function New-ItemProperty($LiteralPath,$Name,$PropertyType,$Value,[switch]$Force) {
    if ($fail.Registry) { throw 'Injected registry failure' }
    $registry.Value=$Value
}
function Apply([string]$cidrs,[bool]$seed) {
    $atlasCidrs = $cidrs
    $atlasSeed = $seed
    & $sut
}
function Expect($ok,$message) { if (!$ok) { throw $message } }
$originalModules = $env:PSModulePath
try {
    Apply $office $true
    Expect ($rules.Count -eq 0 -and !$registry.Exists) 'Fresh or unconsented machine enrolled'
    New-NetFirewallRule -Name $tcp -DisplayName 'Atlas LAN diagnostics' -Direction Inbound -Action Allow -Enabled True -Profile Private -Protocol TCP -LocalPort 17943 -Program $atlasExe -RemoteAddress LocalSubnet
    Apply $office $true
    Expect ($rules.Count -eq 1 -and !$registry.Exists) 'A single previous grant enrolled'
    New-NetFirewallRule -Name $udp -DisplayName 'Atlas LAN discovery' -Direction Inbound -Action Allow -Enabled False -Profile Private -Protocol UDP -LocalPort 17944 -Program $atlasExe -RemoteAddress LocalSubnet
    Apply $office $true
    Expect ($rules.Count -eq 2 -and !$registry.Exists) 'Disabled discovery grant enrolled'
    $rules[$udp].Enabled='True'
    $rules[$tcp].RemoteAddress='192.168.1.55'
    Apply $office $true
    Expect ($rules.Count -eq 2 -and !$registry.Exists) 'Customized grant broadened'
    $rules[$tcp].RemoteAddress='LocalSubnet'
    $fail.Name=$extraUdp
    $caught=$false
    try { Apply $office $true } catch { $caught=$true }
    Expect ($caught -and $rules.Count -eq 2 -and !$registry.Exists) 'Incomplete pair was left behind'
    Apply $office $true
    Expect ($registry.Value -eq $office -and $rules.Count -eq 4) 'Office preset was not committed'
    foreach ($id in @($extraTcp,$extraUdp)) {
        Expect (($rules[$id].RemoteAddress -join ',') -eq $office -and $rules[$id].Profile -eq 'Private' -and $rules[$id].InterfaceAlias -eq 'Office VLAN') 'Office scope or inherited filter changed'
    }
    Expect ($rules[$tcp].RemoteAddress -eq 'LocalSubnet' -and $rules[$udp].RemoteAddress -eq 'LocalSubnet') 'Base scope changed'
    $fail.Registry=$true
    $caught=$false
    try { Apply '10.5.0.0/24' $false } catch { $caught=$true }
    $fail.Registry=$false
    Expect ($caught -and $registry.Value -eq $office -and ($rules[$extraTcp].RemoteAddress -join ',') -eq $office -and ($rules[$extraUdp].RemoteAddress -join ',') -eq $office) 'Failed save was not rolled back'
    Apply '10.5.0.0/24' $false
    Apply $office $true
    Expect ($registry.Value -eq '10.5.0.0/24' -and ($rules[$extraUdp].RemoteAddress -join ',') -eq '10.5.0.0/24') 'Update replaced explicit choice'
    Apply '' $false
    Apply $office $true
    Expect ($registry.Value -eq '' -and $rules[$extraTcp].Enabled -eq 'False' -and $rules[$extraUdp].Enabled -eq 'False') 'Opt-out did not survive upgrade'
    $rules[$extraUdp].Program='C:\Other\Atlas.exe'
    $caught=$false
    try { Apply $office $false } catch { $caught=$true }
    Expect ($caught -and $rules[$extraTcp].Enabled -eq 'False' -and $rules[$extraUdp].Program -eq 'C:\Other\Atlas.exe') 'Foreign rule was overwritten'
    $rules.Clear()
    Apply $office $false
    Expect ($rules.Count -eq 2 -and $rules[$extraTcp].LocalPort -eq '17943' -and $rules[$extraUdp].LocalPort -eq '17944') 'Manual grant failed without base rules'
    'PASS office preset, both private grants, filter preservation, partial failures, manual edit, opt-out, foreign rule and explicit creation'
} finally { $env:PSModulePath=$originalModules }
