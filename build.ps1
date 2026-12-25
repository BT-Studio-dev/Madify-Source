# Builds Madify.exe, Madify-Setup.exe, and Madify-Portable.zip into dist\.  Usage: .\build.ps1 [-Test]
param([switch]$Test)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "$PSScriptRoot\target" }
function Invoke-Cargo { cargo @args; if ($LASTEXITCODE) { throw "cargo $args failed" } }

# Keep local folder names out of the released programs.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$HOME\.cargo" }
# The whole CRT (vcruntime and ucrt) is linked in so the programs also start on a clean old Windows, where they can
# say that Windows 10 or 11 is needed instead of dying on a missing DLL. combase.dll (COM, Windows 8+),
# bcryptprimitives.dll (ProcessPrng, Windows 10+), api-ms-win-core-synch-l1-2-0.dll (WaitOnAddress and friends,
# Windows 8+) and kernel32.dll are delay-loaded for the same reason: the loader must not stop the programs before
# they can show that message. kernel32 is delay-loaded as a whole because the Rust standard library statically
# imports Windows 8+ functions from it (GetFileInformationByHandleEx, SetFileInformationByHandle,
# CreateWaitableTimerExW, GetSystemTimePreciseAsFileTime, GetCurrentPackageFamilyName); delay-loaded, each function
# is resolved on first use, and the unsupported-Windows branch leaves before any of those is called. The
# "List imported DLLs" workflow step prints what is imported and fails the build if one of these DLLs (or a
# Windows 8+ function) ever comes back as a regular import, so a new blocker is seen there first, not by a user.
$env:RUSTFLAGS = "-C target-feature=+crt-static -C link-arg=/DELAYLOAD:combase.dll -C link-arg=/DELAYLOAD:bcryptprimitives.dll -C link-arg=/DELAYLOAD:api-ms-win-core-synch-l1-2-0.dll -C link-arg=/DELAYLOAD:kernel32.dll -C link-arg=/DEFAULTLIB:delayimp.lib --remap-path-prefix=$cargoHome=cargo --remap-path-prefix=$PSScriptRoot=madify"
New-Item -ItemType Directory -Force dist | Out-Null
if ($Test) { Invoke-Cargo test -p madify }
Invoke-Cargo build --release -p madify
Copy-Item "$target\release\madify.exe" dist\Madify.exe -Force
# The installer embeds Microsoft's WebView2 Evergreen bootstrapper when it is there (setup\build.rs), so a clean
# Windows 10 gets the runtime during install. A failed download only loses that, never the build: Madify offers
# to install the runtime itself the first time a website is opened.
$boot = "$PSScriptRoot\MicrosoftEdgeWebView2RuntimeInstallerX64.exe"
try { Invoke-WebRequest "https://go.microsoft.com/fwlink/p/?LinkId=2124703" -OutFile $boot -UseBasicParsing } catch { Write-Warning "WebView2 bootstrapper download failed; the installer will be built without it." }
# The installer embeds dist\Madify.exe, so it is built second.
Invoke-Cargo build --release -p madify-setup
Copy-Item "$target\release\madify-setup.exe" dist\Madify-Setup.exe -Force
# Portable: Madify keeps everything in a "data" folder when one sits next to Madify.exe.
$portable = "$target\portable\Madify"
if (Test-Path "$target\portable") { Remove-Item "$target\portable" -Recurse -Force }
New-Item -ItemType Directory -Force "$portable\data" | Out-Null
Copy-Item dist\Madify.exe $portable
Copy-Item assets\portable.txt "$portable\data\README.txt"
Copy-Item LICENSE "$portable\LICENSE.txt"
# The source code goes along: only files that Git tracks, so nothing private such as google.json can slip in.
# In a copy without Git (an unpacked source folder) every file came from such a list, except what is built here.
if (Test-Path .git) {
    $files = git -c core.quotepath=off ls-files
    if ($LASTEXITCODE) { throw 'git ls-files failed' }
} else {
    $files = Get-ChildItem -Recurse -File -Force | ForEach-Object { $_.FullName.Substring($PSScriptRoot.Length + 1).Replace('\', '/') } |
        Where-Object { $_ -notmatch '^(target|dist|data)/|^(Madify\.exe|Madify-lama\.exe|google\.json)$' }
}
foreach ($f in $files | Where-Object { $_ -notmatch '^(screenshot|store/screenshots)/' }) {
    $to = "$portable\source\$f"
    New-Item -ItemType Directory -Force (Split-Path $to) | Out-Null
    Copy-Item -LiteralPath $f $to
}
Compress-Archive -Path $portable -DestinationPath dist\Madify-Portable.zip -Force
Get-ChildItem dist\*.exe, dist\*.zip | ForEach-Object { '{0,-20} {1,8:N0} KB  {2}' -f $_.Name, ($_.Length / 1KB), (Get-FileHash $_ -Algorithm SHA256).Hash }
