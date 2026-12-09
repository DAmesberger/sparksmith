# Opens .sparksmith files with the Sparksmith in this folder, for this user
# only; or no longer.
#   powershell -ExecutionPolicy Bypass -File file-type.ps1
#   powershell -ExecutionPolicy Bypass -File file-type.ps1 -Remove
param([switch]$Remove)
$ErrorActionPreference = 'Stop'
$classes = 'HKCU:\Software\Classes'
$type = "$classes\io.sparksmith.project"
$extension = "$classes\.sparksmith"
$scheme = "$classes\sparksmith"
if ($Remove) {
    if (Test-Path $type) { Remove-Item $type -Recurse }
    if ((Test-Path $extension) -and
        (Get-Item $extension).GetValue('') -eq 'io.sparksmith.project') {
        Remove-Item $extension -Recurse
    }
    if (Test-Path $scheme) { Remove-Item $scheme -Recurse }
    Write-Output '.sparksmith files and sparksmith:// links are no longer opened by Sparksmith'
    exit
}
$app = Join-Path $PSScriptRoot 'sparksmith-desktop.exe'
if (-not (Test-Path $app)) { throw "$app is not there" }
New-Item "$type\shell\open\command" -Force | Out-Null
Set-Item $type 'Sparksmith project'
Set-Item "$type\shell\open\command" "`"$app`" `"%1`""
New-Item $extension -Force | Out-Null
Set-Item $extension 'io.sparksmith.project'
New-Item "$scheme\shell\open\command" -Force | Out-Null
Set-Item $scheme 'URL:Sparksmith Protocol'
New-ItemProperty -Path $scheme -Name 'URL Protocol' -Value '' -PropertyType String -Force | Out-Null
Set-Item "$scheme\shell\open\command" "`"$app`" `"%1`""
Write-Output ".sparksmith files and sparksmith:// links open with $app"
