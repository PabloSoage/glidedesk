# Connects the control inside Microsoft's own client (mstscax.dll, what mstsc.exe shows) to a
# host on this same computer and looks at what it draws. For a computer that can be lost, in
# its console session: it covers the desktop with windows and reads the screen.
#
#     windows_rdp.ps1 path\to\glidedesk-host.exe [arguments for the host]
param([Parameter(Mandatory)] [string] $Exe, [Parameter(ValueFromRemainingArguments)] [string[]] $More)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Windows.Forms.Primitives, System.ComponentModel.Primitives -TypeDefinition @'
public class Client : System.Windows.Forms.AxHost {
    public Client(string id) : base(id) { }
}
'@
$failed = 0
function Test-That($name, $good, $extra) {
    if (-not $good) { $script:failed++ }
    Write-Host "$(if ($good) { 'PASS' } else { 'FAIL' }) $name $extra"
}
function Wait-For([scriptblock] $f, $seconds = 20) {
    $end = (Get-Date).AddSeconds($seconds)
    do {
        [Windows.Forms.Application]::DoEvents()
        if (& $f) { return $true }
        Start-Sleep -Milliseconds 20
    } while ((Get-Date) -lt $end)
    $false
}
function Read-Log { ((Get-Content "$log.out", $log -ErrorAction SilentlyContinue) -join "`n") -replace '\x1b\[[0-9;]*m' }

$screen = [Windows.Forms.Screen]::PrimaryScreen.Bounds
$log = Join-Path ([IO.Path]::GetTempPath()) "gd-rdp-$PID.log"
$env:GLIDEDESK_PASSWORD = [guid]::NewGuid().ToString(); $env:RUST_LOG = 'info,glidedesk_host=debug'; $env:NO_COLOR = '1'
$arguments = @('serve', '--user', 'me', '--bind', '127.0.0.2:3499', '--native-bind', '127.0.0.1:3491', '--no-web') + $More
$server = Start-Process $Exe $arguments -PassThru -WindowStyle Hidden -RedirectStandardError $log -RedirectStandardOutput "$log.out"
try {
    # Left, what is looked for in the picture; right, the client, half the size.
    $w = [int]($screen.Width / 2); $h = [int]($screen.Height / 2)
    $scene = [Windows.Forms.Form]@{ FormBorderStyle = 'None'; StartPosition = 'Manual'; TopMost = $true; Bounds = [Drawing.Rectangle]::new(0, 0, $w, $screen.Height); BackColor = 'Black' }
    $colours = 'Red', 'Lime', 'Blue', 'White', 'Yellow', 'Gray'; $tile = [int]($screen.Height / $colours.Count)
    for ($i = 0; $i -lt $colours.Count; $i++) {
        $scene.Controls.Add([Windows.Forms.Panel]@{ BackColor = $colours[$i]; Bounds = [Drawing.Rectangle]::new(0, $i * $tile, $w - 60, $tile) })
    }
    $mover = [Windows.Forms.Panel]@{ BackColor = 'White'; Bounds = [Drawing.Rectangle]::new($w - 50, 0, 40, 40) }
    $scene.Controls.Add($mover); $scene.Show()
    $form = [Windows.Forms.Form]@{ FormBorderStyle = 'None'; StartPosition = 'Manual'; TopMost = $true; Bounds = [Drawing.Rectangle]::new($w, 0, $w, $h) }
    $class = [Type]::GetTypeFromProgID('MsTscAx.MsTscAx.12')
    $client = [Client]::new($class.GUID.ToString()); $client.Dock = 'Fill'
    $form.Controls.Add($client); $form.Show()
    $rdp = $client.GetOcx()
    $rdp.Server = '127.0.0.2'; $rdp.UserName = 'me'; $rdp.DesktopWidth = $screen.Width; $rdp.DesktopHeight = $screen.Height; $rdp.ColorDepth = 32
    $a = $rdp.AdvancedSettings9
    $a.RDPPort = 3499; $a.ClearTextPassword = $env:GLIDEDESK_PASSWORD; $a.EnableCredSspSupport = $true; $a.AuthenticationLevel = 0
    $a.SmartSizing = $true; $a.RedirectClipboard = $false; $a.GrabFocusOnConnect = $false
    Test-That 'the host listens' (Wait-For { Get-NetTCPConnection -LocalPort 3499 -State Listen -ErrorAction SilentlyContinue })
    $rdp.Connect()
    Test-That 'connected' (Wait-For { $rdp.Connected -eq 1 }) "state $($rdp.Connected), reason $($rdp.ExtendedDisconnectReason)"

    # Something moves for a while.
    $end = (Get-Date).AddSeconds(12); $n = 0
    while ((Get-Date) -lt $end) { $n++; $mover.Top = ($n * 7) % ($screen.Height - 40); [Windows.Forms.Application]::DoEvents(); Start-Sleep -Milliseconds 15 }
    $rates = [regex]::Matches((Read-Log), 'client_fps="([\d.]+)"') | ForEach-Object { [double] $_.Groups[1].Value }
    $best = ($rates | Measure-Object -Maximum).Maximum
    Test-That 'it draws what moves' ($best -gt 10) "$best frames a second"

    # Then all is still, and the colours in the client's window are those of the scene.
    $null = Wait-For { $false } 2
    $shot = [Drawing.Bitmap]::new($w, $h); [Drawing.Graphics]::FromImage($shot).CopyFromScreen($w, 0, 0, 0, $shot.Size)
    for ($i = 0; $i -lt $colours.Count; $i++) {
        $want = [Drawing.Color]::FromName($colours[$i]); $got = $shot.GetPixel([int]($w / 4), [int](($i + .5) * $tile / 2))
        $off = [Math]::Max([Math]::Max([Math]::Abs($want.R - $got.R), [Math]::Abs($want.G - $got.G)), [Math]::Abs($want.B - $got.B))
        Test-That "$($colours[$i])" ($off -le 12) "$($got.R),$($got.G),$($got.B)"
    }
    if ($env:GD_SHOT) { $shot.Save($env:GD_SHOT) }
    Test-That 'still connected' ($rdp.Connected -eq 1)
    $rdp.Disconnect(); Test-That 'it ends' (Wait-For { $rdp.Connected -eq 0 })
    Test-That 'the host is still there' (-not $server.HasExited)
    $form.Close(); $scene.Close()
} finally {
    if (-not $server.HasExited) { Stop-Process $server }
    if ($failed -or $env:GD_LOG) { (Read-Log) -split "`n" | Where-Object { $_ -notmatch ' Frame |FFmpeg frame|Quality pass|Motion|libx264|_qsv|_amf' } | Select-Object -Last 70 | ForEach-Object { $_.Substring(0, [Math]::Min(300, $_.Length)) } }
}
Write-Host "$failed failed"
exit [int]($failed -gt 0)
