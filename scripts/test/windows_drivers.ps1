# Installs what windows_service.py needs: WinFsp, two of VB-Audio's cables, usbip-win2 and
# usbipd-win. For a machine that can be lost: it trusts VB-Audio's signature without asking.
$ErrorActionPreference = 'Stop'
$tmp = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { $env:TEMP }

function Get-Checked($url, $file, $sha256) {
    Invoke-WebRequest $url -OutFile "$tmp\$file"
    if ((Get-FileHash "$tmp\$file").Hash -ne $sha256) { throw "$file is not the one expected" }
    "$tmp\$file"
}
function Wait-Setup($program, $arguments) {
    $p = Start-Process $program -ArgumentList $arguments -PassThru -NoNewWindow
    if (-not $p.WaitForExit(90000)) { $p.Kill(); throw "$program is waiting for something" }
}

choco install winfsp vb-cable devcon.portable -y --no-progress | Select-Object -Last 8
Set-Service Audiosrv -StartupType Automatic
Start-Service Audiosrv

# The package leaves the device out, and its own installer asks whether to trust who signed it.
Push-Location C:\ProgramData\chocolatey\lib\vb-cable\tools
(Get-AuthenticodeSignature vbaudio_cable64_win7.cat).SignerCertificate |
    Export-Certificate -FilePath "$tmp\vb.cer" | Out-Null
Import-Certificate "$tmp\vb.cer" -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null
Wait-Setup .\VBCABLE_Setup_x64.exe '-i', '-h'
# With no other sound card one of them becomes the default output, and the microphone is the other.
$devcon = Get-ChildItem C:\ProgramData\chocolatey\lib\devcon.portable -Recurse -Filter devcon*64*.exe
Wait-Setup $devcon[0].FullName 'install', 'vbMmeCable64_win7.inf', 'VBAudioVACWDM'
Pop-Location
# Programs may record.
foreach ($root in 'HKLM:', 'HKCU:') {
    foreach ($kind in '', '\NonPackaged') {
        $key = "$root\SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone$kind"
        New-Item $key -Force | Out-Null
        Set-ItemProperty $key Value Allow
    }
}

$usbip = Get-Checked https://github.com/vadimgrn/usbip-win2/releases/download/v.0.9.8.1/USBip-0.9.8.1-x64.exe usbip.exe 38cad6d4432b52d5bb9409d9ad03b72fdffc4ada4cd3a48fbeca1a2752a8518a
Wait-Setup $usbip '/VERYSILENT', '/NORESTART', '/SUPPRESSMSGBOXES'
$usbipd = Get-Checked https://github.com/dorssel/usbipd-win/releases/download/v5.3.0/usbipd-win_5.3.0_x64.msi usbipd.msi 1c984914aec944de19b64eff232421439629699f8138e3ddc29301175bc6d938
Wait-Setup msiexec '/i', $usbipd, '/qn', '/norestart'
if ($env:GITHUB_PATH) { "$env:ProgramFiles\usbipd-win" | Add-Content $env:GITHUB_PATH }
