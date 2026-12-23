# One-time native developer setup for a Windows checkout without Workbench.
# The regular pnpm commands handle the project-specific tools on subsequent runs.
#Requires -Version 5.1
$ErrorActionPreference = 'Stop'
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
    throw 'Open a native x64 PowerShell session to set up this checkout.'
}

function Install-MissingDeveloperTool {
    param([string]$Command, [string]$Package, [string]$Version)
    if (Get-Command $Command -CommandType Application -ErrorAction SilentlyContinue) { return }
    $options = @('install', '--exact', '--source', 'winget', '--id', $Package)
    if ($Version) { $options += @('--version', $Version) }
    & winget.exe @options
    if ($LASTEXITCODE -ne 0) { throw "WinGet could not install $Package." }
    # Pick up installer additions without discarding paths private to the invoking shell.
    $paths = @(
        $initialPath
        [Environment]::GetEnvironmentVariable('Path', 'Machine')
        [Environment]::GetEnvironmentVariable('Path', 'User')
    )
    $env:Path = ($paths -split ';' | Select-Object -Unique) -join ';'
    if (!(Get-Command $Command -CommandType Application -ErrorAction SilentlyContinue)) {
        throw "Reopen PowerShell after installing $Package and run setup again."
    }
}

function Install-BuildCache {
    $directory = Join-Path $env:LOCALAPPDATA 'mbx'
    $env:Path += ";$directory"
    if (!(Get-Command mbx.exe -ErrorAction SilentlyContinue)) {
        $archive = 'mbx-x86_64-pc-windows-msvc.zip'
        $url = "https://github.com/jdx/mr-boxington/releases/download/v1.32.0/$archive"
        $digest = '160057793539b429c4175c6f879defc763cf4725df08c5ccfabd03d238eb3d59'
        $temporary = New-Item -Type Directory -Path (Join-Path $directory ([guid]::NewGuid()))
        try {
            $file = Join-Path $temporary.FullName $archive
            Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $file
            if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $digest) {
                throw 'The downloaded mbx archive failed its SHA-256 check.'
            }
            Expand-Archive -LiteralPath $file -DestinationPath $temporary.FullName
            Move-Item -LiteralPath (Join-Path $temporary.FullName 'mbx.exe') -Destination $directory
        } finally {
            Remove-Item -LiteralPath $temporary.FullName -Recurse -Force
        }
    }
    & mbx.exe setup
    if ($LASTEXITCODE -ne 0) { throw 'mbx could not prepare the Cargo shim.' }
    $env:Path = (Join-Path $directory 'bin') + ';' + $env:Path
}

$initialPath = $env:Path
Push-Location (Join-Path $PSScriptRoot '../..')
try {
    $desktop = Get-Content -Raw -LiteralPath 'apps/desktop/package.json' | ConvertFrom-Json
    $minimumNode = [version]($desktop.engines.node -replace '^>=', '')
    Install-MissingDeveloperTool 'node.exe' 'OpenJS.NodeJS.LTS'
    $node = & node.exe -p 'process.versions.node'
    if ($LASTEXITCODE -ne 0 -or [version]$node -lt $minimumNode) {
        throw "This checkout needs Node $minimumNode or later. Upgrade Node LTS and reopen PowerShell."
    }
    $manifest = Get-Content -Raw -LiteralPath 'package.json' | ConvertFrom-Json
    $version = $manifest.packageManager -replace '^pnpm@', ''
    Install-MissingDeveloperTool 'pnpm' 'pnpm.pnpm' $version
    $pnpm = Get-Command pnpm -CommandType Application | Select-Object -First 1
    $reported = & $pnpm.Source --version
    if ($LASTEXITCODE -ne 0 -or $reported -ne $version) {
        throw "Select pnpm $version for this checkout and run setup again."
    }
    Install-MissingDeveloperTool 'rustup.exe' 'Rustlang.Rustup'
    Install-BuildCache
    & $pnpm.Source windows:setup
    if ($LASTEXITCODE -ne 0) { throw 'Windows development setup failed.' }
} finally {
    Pop-Location
}
