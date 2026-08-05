# rstdl — one-line installer for Windows.
#
#     irm https://raw.githubusercontent.com/<REPO>/main/scripts/install.ps1 | iex
#
# Downloads the prebuilt binary for the latest GitHub Release, extracts it to
# %LOCALAPPDATA%\rstdl and adds it to your user PATH.
#
# Overrides (set before running):
#   $env:RSTDL_REPO, $env:RSTDL_VERSION, $env:RSTDL_BASE_URL
$ErrorActionPreference = "Stop"

$Repo    = if ($env:RSTDL_REPO)    { $env:RSTDL_REPO }    else { "snap-star/rstdl" }
$Version = if ($env:RSTDL_VERSION) { $env:RSTDL_VERSION } else { "latest" }
if ($env:RSTDL_BASE_URL) {
    $BaseUrl = $env:RSTDL_BASE_URL
} elseif ($Version -eq "latest") {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    # A pinned tag uses GitHub's canonical asset path.
    $BaseUrl = "https://github.com/$Repo/releases/download/$Version"
}

$Target = "x86_64-pc-windows-msvc"
$Url    = "$BaseUrl/rstdl-$Target.zip"
$Dest   = Join-Path $env:LOCALAPPDATA "rstdl"
$Bin    = Join-Path $Dest "bin"
$Tmp    = Join-Path $env:TEMP "rstdl-install"

Write-Host "==> downloading $Url"
Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Path $Tmp | Out-Null
$Zip = Join-Path $Tmp "rstdl.zip"
Invoke-WebRequest -Uri $Url -OutFile $Zip

# Verify the published sha256 checksum when available.
try {
    $Expected = ((Invoke-WebRequest -Uri "$Url.sha256").Content -split '\s+' | Select-Object -First 1)
    $Actual = (Get-FileHash -Algorithm SHA256 -Path $Zip).Hash.ToLower()
    if ($Expected -and $Expected -ne $Actual) {
        throw "checksum mismatch: expected $Expected, got $Actual"
    }
    Write-Host "==> checksum OK"
}
catch {
    # A failed checksum download is not fatal; a mismatch is.
    if ($_.Exception.Message -like 'checksum mismatch*') { throw }
}

Expand-Archive -Path $Zip -DestinationPath $Tmp -Force

New-Item -ItemType Directory -Path $Bin -Force | Out-Null
Copy-Item -Force (Join-Path $Tmp "rstdl.exe") (Join-Path $Bin "rstdl.exe")
$Ext = Join-Path $Tmp "extension"
if (Test-Path $Ext) {
    New-Item -ItemType Directory -Path $Dest -Force | Out-Null
    Copy-Item -Recurse -Force $Ext (Join-Path $Dest "extension")
    Write-Host "==> Chrome extension copied to $(Join-Path $Dest 'extension')"
}

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($UserPath -notlike "*$Bin*") {
    $NewPath = if ($UserPath) { "$UserPath;$Bin" } else { $Bin }
    [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
    Write-Host "==> added $Bin to your user PATH (open a new terminal to use it)"
}

Write-Host "==> installed rstdl to $Bin\rstdl.exe"
Write-Host "==> run 'rstdl' to start the TUI, or 'rstdl serve' for headless mode."
