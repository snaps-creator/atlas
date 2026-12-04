$ErrorActionPreference = 'Stop'
$desktopDir = [IO.DirectoryInfo]([IO.Path]::GetDirectoryName($atlasExe))
$rootDir = $desktopDir
if ($desktopDir.Parent -and $desktopDir.Parent.Name -eq 'versions') {
    $rootDir = $desktopDir.Parent.Parent
}
$atlasPaths = '^' + [regex]::Escape($rootDir.FullName.TrimEnd('\')) + '\\(?:versions\\[a-z0-9_-][a-z0-9._-]*\\)?Atlas\.exe$'
foreach ($spec in @(
    @{ Name = 'Atlas-LAN-Diagnostics'; DisplayName = 'Atlas LAN diagnostics'; Protocol = 'TCP'; LocalPort = 17943 }
    @{ Name = 'Atlas-LAN-Discovery'; DisplayName = 'Atlas LAN discovery'; Protocol = 'UDP'; LocalPort = 17944 }
)) {
    $rule = Get-NetFirewallRule -PolicyStore PersistentStore -Name $spec.Name -ErrorAction SilentlyContinue
    if ($null -eq $rule) {
        New-NetFirewallRule @spec -PolicyStore PersistentStore -Direction Inbound -Action Allow -Enabled True -Profile Private -RemoteAddress LocalSubnet -Program $atlasExe | Out-Null
        continue
    }
    $app = $rule | Get-NetFirewallApplicationFilter
    if ($app.Program -notmatch $atlasPaths -or $rule.Direction -ne 'Inbound' -or $rule.Action -ne 'Allow') {
        throw 'The existing firewall rule belongs to another application or policy.'
    }
    Set-NetFirewallRule -PolicyStore PersistentStore -Name $spec.Name -Program $atlasExe -Enabled True | Out-Null
}
