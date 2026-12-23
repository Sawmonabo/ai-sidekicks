# Create a development shortcut only on request, after the app has reached its final location.
#Requires -Version 5.1
[CmdletBinding(DefaultParameterSetName = 'Native')]
param(
    [Parameter(Mandatory, ParameterSetName = 'WSL')]
    [ValidatePattern('^[^"]+$')]
    [string]$Distro,
    [Parameter(Mandatory, ParameterSetName = 'WSL')]
    [ValidatePattern('^/[^"]+$')]
    [string]$Checkout,
    [string]$Icon,
    [string]$Destination = [Environment]::GetFolderPath('DesktopDirectory')
)

$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'electron')) {
    $root = $PSScriptRoot
    $distribution = Join-Path $root 'electron'
} else {
    $root = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '../..')).FullName
    $distribution = Join-Path $root '.cache/windows/desktop/electron'
}

if (!$Icon) { $Icon = Join-Path $distribution 'icon.ico' }
$iconFile = (Get-Item -LiteralPath $Icon).FullName
$app = Join-Path $root 'apps/desktop'
$manifest = Get-Content -Encoding UTF8 -Raw -LiteralPath (Join-Path $app 'package.json') | ConvertFrom-Json
$link = Join-Path $Destination "$($manifest.productName).lnk"
if ($Distro) {
    $target = Join-Path ([Environment]::SystemDirectory) 'wsl.exe'
    $workingDirectory = [Environment]::SystemDirectory
    $arguments = "--distribution `"$Distro`" --cd `"$Checkout`" " +
        '--exec ./apps/desktop/node_modules/electron/dist/electron --ozone-platform=x11 apps/desktop'
} else {
    $target = (Get-Item -LiteralPath (Join-Path $distribution 'electron.exe')).FullName
    $workingDirectory = $root
    $arguments = "`"$app`""
}

$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($link)
if ((Test-Path -LiteralPath $link) -and
    ($shortcut.TargetPath -ne $target -or $shortcut.Arguments -cne $arguments)) {
    throw "Another shortcut uses $link. Move it or choose a different -Destination folder."
}
$shortcut.TargetPath = $target
$shortcut.Arguments = $arguments
$shortcut.WorkingDirectory = $workingDirectory
$shortcut.IconLocation = "$iconFile,0"
# Minimize only the WSL console. The GUI opens in its own window.
if ($Distro) { $shortcut.WindowStyle = 7 }
$shortcut.Save()
Write-Output $link
