$ErrorActionPreference = 'Stop'
$identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
$name = "$env:OS_SERVICES_TASK $($identity.User.Value)"
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\')

# Stops the task and waits for its process to exit, so the installer can
# replace the executable. Get-ScheduledTask reads the tasks of all programs to
# find one, and fails when any of them goes away meanwhile.
function Stop-Task {
    try {
        $task = $folder.GetTask($name)
    } catch [System.IO.FileNotFoundException] {
        return $false
    }
    $task.Stop(0)
    $running = 4
    $deadline = (Get-Date).AddSeconds(10)
    while ($task.State -eq $running) {
        if ((Get-Date) -ge $deadline) {
            throw 'the service did not stop'
        }
        Start-Sleep -Milliseconds 200
    }
    return $true
}

if ($env:OS_SERVICES_INSTALL -eq '1') {
    $user = $identity.Name
    $action = New-ScheduledTaskAction -Execute $env:OS_SERVICES_EXECUTABLE -Argument $env:OS_SERVICES_ARGUMENTS
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
    $principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
    # Windows runs a task below the programs of the user unless it says 4, which
    # is normal.
    $settings = New-ScheduledTaskSettingsSet -Priority 4 -ExecutionTimeLimit ([TimeSpan]::Zero) `
        -RestartCount 255 -RestartInterval (New-TimeSpan -Minutes 1) `
        -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    # A missing task tells the next update that the user removed the service.
    Stop-Task | Out-Null
    Register-ScheduledTask -Force -TaskName $name -Action $action -Trigger $trigger `
        -Principal $principal -Settings $settings | Out-Null
    # A task that an elevated installer registers gives the user only read
    # access. Full access lets a later update or removal without elevation
    # change it.
    $folder.GetTask($name).SetSecurityDescriptor(
        "D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;$($identity.User.Value))", 0)
    Start-ScheduledTask -TaskName $name
} elseif (Stop-Task) {
    $folder.DeleteTask($name, 0)
}
