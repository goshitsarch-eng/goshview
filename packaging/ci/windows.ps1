$ErrorActionPreference = 'Stop'
$arch = $env:ARCH
if ($arch -notin 'arm64','x64') { throw 'Unknown architecture' }
$version = (Select-String -Path Cargo.toml -Pattern '^version = "([0-9.]+)"').Matches[0].Groups[1].Value
$prefix = "dist/goshview-$version-windows-$arch"
$files = 'target/release/goshview.exe', 'target/release/goshview-host.exe'
foreach ($file in $files) {
    $bytes = [IO.File]::ReadAllBytes((Resolve-Path $file))
    $offset = [BitConverter]::ToInt32($bytes, 60)
    $machine = [BitConverter]::ToUInt16($bytes, $offset + 4)
    if ($machine -ne @{arm64=0xaa64;x64=0x8664}[$arch]) { throw "Wrong architecture in $file" }
}
New-Item -ItemType Directory -Force dist | Out-Null
Compress-Archive -Path $files -DestinationPath "$prefix-portable.zip"
$iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
if (!(Test-Path $iscc)) {
    choco install innosetup --yes --no-progress
    if ($LASTEXITCODE) { throw 'Inno Setup installation failed' }
}
& $iscc "/DVersion=$version" "/DArch=$arch" "/DPlatform=$arch" packaging/ci/windows.iss
if ($LASTEXITCODE) { throw 'Installer compilation failed' }
$folder = Join-Path $env:RUNNER_TEMP 'goshview-install'
function Invoke-Installer($file) {
    $result = Start-Process -FilePath $file -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART',"/DIR=`"$folder`"" -Wait -PassThru
    if ($result.ExitCode) { throw "Installer failed with $($result.ExitCode)" }
}
foreach ($round in 1,2) {
    Invoke-Installer "$prefix-setup.exe"
    foreach ($file in $files) {
        $installed = Join-Path $folder (Split-Path -Leaf $file)
        if ((Get-FileHash $file).Hash -ne (Get-FileHash $installed).Hash) { throw "Mismatch for $file" }
        & $installed --version
        if ($LASTEXITCODE) { throw "Launch failed for $installed" }
    }
}
Invoke-Installer "$folder\unins000.exe"
if (Test-Path "$folder\goshview.exe") { throw 'Removal failed' }
