# Installs, updates and removes the service with the setup, and looks each time
# which services Windows has for the user, and with which arguments:
#
#   powershell -File check.ps1 SETUP FOLDER
#
# The last line says PASSED. After a failure, the new FOLDER has a picture of the
# desktop, where the setup may wait for an answer, the list of the windows, the
# services and their logs. CI runs this after each build for x86-64.
#
# Run it only in a virtual machine: it removes the service at the end.
param([Parameter(Mandatory)] [string] $Setup, [Parameter(Mandatory)] [string] $Folder)
$ErrorActionPreference = 'Stop'

$Setup = Resolve-Path $Setup
$installed = "$env:LOCALAPPDATA\IP-KVM OS Services"
$entry = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\IP-KVM OS Services'
# An update took more than four minutes on a busy computer.
$limit = [TimeSpan]::FromMinutes(10)

function Start-Program([string] $Path, [string] $Arguments, [int] $EndsWith = 0) {
    $process = [Diagnostics.Process]::Start($Path, $Arguments)
    if (-not $process.WaitForExit($limit.TotalMilliseconds)) {
        throw "$Path $Arguments does not end"
    }
    if ($process.ExitCode -ne $EndsWith) {
        throw "$Path $Arguments ends with $($process.ExitCode), and not with $EndsWith"
    }
}

# The registered services, each by its arguments and its state. Or an error:
# Windows cannot list the tasks when one goes away meanwhile, of any program.
function Get-Services {
    try {
        Get-ScheduledTask -TaskPath '\' | Where-Object TaskName -like 'IP-KVM OS Services*' |
            ForEach-Object { "$($_.Actions.Arguments) ($($_.State))" } | Sort-Object
    } catch {
        "error: $_"
    }
}

# Waits until the services with these arguments run, and no other one is
# registered. It has as long as a program, since the uninstaller works on after
# its program ends.
function Wait-ForServices([string] $When, [string[]] $Arguments = @()) {
    $expected = ($Arguments | ForEach-Object { "$_ (Running)" }) -join ', '
    $deadline = (Get-Date) + $limit
    while (($found = (Get-Services) -join ', ') -ne $expected) {
        if ((Get-Date) -gt $deadline) {
            throw "${When}: the services are [$found], and not [$expected]"
        }
        Start-Sleep -Milliseconds 200
    }
    "ok: $When"
}

try {
    Start-Program $Setup '/S'
    Wait-ForServices 'installed' '--run'
    Start-Program "$installed\ipkvm-os-services.exe" '--install-service --serve'
    $both = '--run', '--run --serve'
    Wait-ForServices 'the user registered the service for viewers without a KVM' $both

    # The PowerShell of the setup loads no module here, so the setup cannot find out
    # which services there are.
    try {
        $env:PSModuleAutoLoadingPreference = 'None'
        Start-Program $Setup '/S' -EndsWith 2
    } finally {
        Remove-Item env:PSModuleAutoLoadingPreference
    }
    Wait-ForServices 'without an answer of Windows, the setup changed nothing' $both

    # With /P, the setup clicks through its pages itself. Over the same version it
    # runs the uninstaller first, which removes the entry with this value.
    Set-ItemProperty $entry -Name Before -Value 1
    Start-Program $Setup '/P'
    if ((Get-ItemProperty $entry).Before) {
        throw 'the setup did not uninstall first'
    }
    Wait-ForServices 'updated, with the version before uninstalled first' $both

    # As the update from the KVM does.
    Start-Program $Setup '/S'
    Wait-ForServices 'updated without pages' $both

    # Whoever has no KVM can do without its service. The hardest update for that is
    # the one that uninstalls first.
    Start-Program "$installed\ipkvm-os-services.exe" '--uninstall-service'
    $direct = '--run --serve'
    Wait-ForServices 'the user removed the service for a KVM' $direct
    Start-Program $Setup '/P'
    Wait-ForServices 'updated without the service for a KVM' $direct

    Start-Program "$installed\uninstall.exe" '/S'
    Wait-ForServices 'removed'
    'PASSED'
} catch {
    "FAILED: $_"
    New-Item -ItemType Directory $Folder | Out-Null
    C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe -nologo "-out:$Folder\window.exe" `
        -r:System.Drawing.dll -r:System.Windows.Forms.dll "$PSScriptRoot\..\standin\window.cs"
    & "$Folder\window.exe" desktop "$Folder\desktop.png" | Set-Content "$Folder\desktop.txt"
    Get-Services | Set-Content "$Folder\services.txt"
    Copy-Item -Recurse "$installed\logs" $Folder
    exit 1
}
