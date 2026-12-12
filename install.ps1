# Installs sharp-search and its bot-check solver from the GitHub release, then registers the MCP
# server with Claude Code and Codex when they are installed. Safe to run again to update.
#
#   irm https://github.com/hoveychen/sharp-search-rs/releases/latest/download/install.ps1 | iex
#
# $env:SHARP_SEARCH_VERSION   a tag such as v0.1.0 (default: the latest release)
# $env:SHARP_SEARCH_DIR       where to put the executables (default: %LOCALAPPDATA%\Programs\sharp-search)
# $env:SHARP_SEARCH_NO_MCP=1  don't register the MCP server
# Everything runs in its own scope, so nothing is left behind in the shell that ran iex.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    $repo = 'hoveychen/sharp-search-rs'
    $dir = if ($env:SHARP_SEARCH_DIR) { $env:SHARP_SEARCH_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\sharp-search' }
    $base = if ($env:SHARP_SEARCH_VERSION) { "https://github.com/$repo/releases/download/$($env:SHARP_SEARCH_VERSION)" } else { "https://github.com/$repo/releases/latest/download" }

    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -and $env:PROCESSOR_ARCHITEW6432 -ne 'AMD64') {
        # Windows on ARM runs the x86_64 build under emulation.
        Write-Host "Note: installing the x86_64 build on $($env:PROCESSOR_ARCHITECTURE)"
    }
    $name = 'sharp-search-x86_64-pc-windows-msvc'

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        Write-Host "Downloading $name.zip from $base"
        Invoke-WebRequest "$base/$name.zip" -OutFile "$tmp\$name.zip" -UseBasicParsing
        Invoke-WebRequest "$base/SHA256SUMS" -OutFile "$tmp\SHA256SUMS" -UseBasicParsing
        $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match " $([regex]::Escape("$name.zip"))$" }
        $expected = if ($line) { ($line -split '\s+')[0] } else { '' }
        $actual = (Get-FileHash "$tmp\$name.zip" -Algorithm SHA256).Hash.ToLower()
        if (-not $expected -or $expected -ne $actual) { throw "checksum mismatch for $name.zip" }

        Expand-Archive "$tmp\$name.zip" -DestinationPath $tmp
        New-Item -ItemType Directory -Force $dir | Out-Null
        foreach ($file in 'sharp-search.exe', 'challenge.exe') {
            $path = Join-Path $dir $file
            # A running executable can't be overwritten on Windows, but it can be renamed.
            if (Test-Path $path) {
                Remove-Item "$path.old" -Force -ErrorAction SilentlyContinue
                Move-Item $path "$path.old" -Force
            }
            Copy-Item (Join-Path "$tmp\$name" $file) $path
            Remove-Item "$path.old" -Force -ErrorAction SilentlyContinue
        }
    } finally {
        Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
    $exe = Join-Path $dir 'sharp-search.exe'
    Write-Host "Installed $exe and $(Join-Path $dir 'challenge.exe')"

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($userPath -split ';') -notcontains $dir) {
        [Environment]::SetEnvironmentVariable('Path', (@($userPath, $dir) | Where-Object { $_ }) -join ';', 'User')
        Write-Host "Added $dir to your user PATH (new terminals pick it up)"
    }

    if ($env:SHARP_SEARCH_NO_MCP -ne '1') {
        if (Get-Command claude -ErrorAction SilentlyContinue) {
            & claude mcp remove -s user sharp-search *> $null
            & claude mcp add -s user sharp-search -- $exe | Out-Null
            if ($LASTEXITCODE -eq 0) { Write-Host 'Registered with Claude Code (user scope); new sessions get search and fetch' }
        }
        if (Get-Command codex -ErrorAction SilentlyContinue) {
            & codex mcp remove sharp-search *> $null
            & codex mcp add sharp-search -- $exe | Out-Null
            if ($LASTEXITCODE -eq 0) { Write-Host 'Registered with Codex' }
        }
    }
}
