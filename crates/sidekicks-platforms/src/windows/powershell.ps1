# Run in the interactive session after its profiles, leaving the user's editor and theme in place.
& {
    $file = $env:SIDEKICKS_SHELL_MARK_NONCE_FILE
    $env:SIDEKICKS_SHELL_MARK_NONCE_FILE = $null
    try {
        $nonce = [IO.File]::ReadAllText($file).Trim()
    } finally {
        [IO.File]::Delete($file)
    }
    $global:__SidekicksShell = @{
        Prompt = $function:prompt
        Editor = $function:PSConsoleHostReadLine
        Prefix = [string][char]27 + ']133;'
        Nonce = ';nonce=' + $nonce
        Reading = $false
        Running = $false
        PreviousError = $null
    }
}

function global:PSConsoleHostReadLine {
    $state = $global:__SidekicksShell
    $state.Reading = $true
    try {
        if ($state.Editor) {
            $line = & $state.Editor
        } else {
            # ConsoleHost can skip loading PSReadLine, for example with a screen reader.
            $line = [Console]::ReadLine()
            if ($null -eq $line) { exit }
        }
    } finally {
        $state.Reading = $false
    }
    if (![string]::IsNullOrWhiteSpace($line)) {
        $state.PreviousError = if ($global:Error.Count) { $global:Error[0] }
        $state.Running = $true
        [Console]::Write($state.Prefix + 'C' + $state.Nonce + [char]7)
    }
    $line
}

function global:prompt {
    $success = $global:?
    $state = $global:__SidekicksShell
    # A redraw by the editor must not turn a half-typed line into an idle prompt.
    if (!$state.Reading) {
        $marks = ''
        if ($state.Running) {
            $state.Running = $false
            $code = 0
            if (!$success) {
                # A failed cmdlet leaves the previous native program's exit code in place.
                $last = if ($global:Error.Count) { $global:Error[0] }
                $native = $ExecutionContext.SessionState.PSVariable.GetValue('global:LASTEXITCODE')
                if ($native -and (!$last -or $last -eq $state.PreviousError -or
                        $last.FullyQualifiedErrorId -eq 'ProgramExitedWithNonZeroCode')) {
                    $code = [long]$native -band 0xffffffffL
                } else {
                    $code = 1
                }
            }
            $marks = $state.Prefix + 'D;' + $code + $state.Nonce + [char]7
        }
        $folder = $ExecutionContext.SessionState.Path.CurrentFileSystemLocation.ProviderPath
        $path = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($folder))
        [Console]::Write($marks + $state.Prefix + 'A' + $state.Nonce + ';cwd=' + $path + [char]7)
    }
    if (!$success) { Microsoft.PowerShell.Utility\Write-Error 'failure' -ErrorAction Ignore }
    & $state.Prompt
}
