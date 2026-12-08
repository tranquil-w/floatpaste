#requires -Version 5.1
[CmdletBinding()]
param(
    [switch]$MeasureSearch, [switch]$Fresh, [switch]$ReuseOnly,
    [switch]$MeasureLatency, [switch]$Release, [switch]$Prepare,
    [ValidateSet('1', '1.25', '1.5')][string]$SnapshotScale
)

$ErrorActionPreference = 'Stop'
if (($Prepare -or $Fresh) -and ($ReuseOnly -or $MeasureSearch -or $MeasureLatency -or $Release -or $SnapshotScale)) {
    throw '-Prepare 和 -Fresh 只用于准备沙盒，不能与测试参数同用。'
}
if ($SnapshotScale -and ($MeasureSearch -or $MeasureLatency)) { throw '单档截图不能与基准测量同用。' }

$repo = Split-Path -Parent $PSScriptRoot
$channel = Join-Path $repo '.artifacts\sandbox-channel'
$inputDir = Join-Path $channel 'input'
$results = Join-Path $channel 'results'
$config = Join-Path $channel 'FloatPaste-E2E.wsb'
$request = Join-Path $inputDir 'request-v3.txt'
$ready = Join-Path $results 'ready-v3.txt'
$runner = Join-Path $PSScriptRoot 'test-sandbox-guest.ps1'
$launcher = Join-Path $env:WINDIR 'System32\WindowsSandbox.exe'
$runtime = Join-Path $env:WINDIR 'System32\vcruntime140.dll'

if (!(Test-Path -LiteralPath $launcher -PathType Leaf)) {
    throw 'Windows Sandbox 不可用。可通过 check.ps1 -NoDesktop 运行非桌面检查，或在专用 Windows 会话中通过 -NoSandbox 完整检查。'
}

Add-Type -Namespace FloatPaste -Name SandboxWindow -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool IsWindow(System.IntPtr window);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool IsIconic(System.IntPtr window);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow();
[System.Runtime.InteropServices.DllImport("kernel32.dll")] public static extern bool TerminateProcess(System.IntPtr process, uint exitCode);
'@

$sessionId = (Get-Process -Id $PID).SessionId
function Get-SessionSandboxProcesses {
    # 旧版由系统进程托管，新版由 Windows Sandbox 应用的远程会话进程托管。
    Get-CimInstance Win32_Process -Filter "SessionId=$sessionId AND (Name='WindowsSandbox.exe' OR Name='WindowsSandboxRemoteSession.exe')"
}

function Get-ProjectSandbox {
    $running = @(Get-SessionSandboxProcesses)
    if ($running.Count -gt 1 -or ($running.Count -eq 1 -and
        (!$running[0].CommandLine -or
            $running[0].CommandLine.IndexOf('"' + $config + '"', [StringComparison]::OrdinalIgnoreCase) -lt 0))) {
        throw '当前桌面已有其他 Windows Sandbox。请在保存所需文件后关闭它，再运行此命令。'
    }
    $running
}

function Stop-ProjectSandbox ($expected) {
    $owned = @(Get-ProjectSandbox)
    if ($owned.Count -eq 0) { return }
    if ($owned[0].ProcessId -ne $expected.ProcessId -or $owned[0].CreationDate -ne $expected.CreationDate) {
        throw '测试沙盒已更换，请重新运行。'
    }
    $process = Get-Process -Id $expected.ProcessId
    try {
        $handle = $process.Handle
        # CIM 的创建时间精确到微秒，进程句柄的创建时间精确到 100ns。
        $difference = $process.StartTime.ToUniversalTime() - $expected.CreationDate.ToUniversalTime()
        if ([Math]::Abs($difference.Ticks) -ge 10) { throw '测试沙盒已更换，请重新运行。' }
        if (![FloatPaste.SandboxWindow]::TerminateProcess($handle, 0) -and !$process.HasExited) {
            throw '无法关闭本项目的测试沙盒。'
        }
    } finally {
        $process.Dispose()
    }
    $wait = [Diagnostics.Stopwatch]::StartNew()
    do {
        # 退出中的进程可能已读不到命令行，仅等待；启动前仍会重新检查归属。
        if (@(Get-SessionSandboxProcesses).Count -eq 0) { return }
        Start-Sleep -Milliseconds 200
    } while ($wait.Elapsed.TotalSeconds -lt 20)
    throw '测试沙盒未在时限内关闭。'
}

function Start-ProjectSandbox {
    if (@(Get-ProjectSandbox).Count -ne 0) { throw '测试沙盒已更换，请重新运行。' }
    Remove-Item -LiteralPath $ready, $request -ErrorAction SilentlyContinue
    Copy-Item -LiteralPath $runner -Destination (Join-Path $inputDir 'run-v3.ps1') -Force
    $mappedInput = [Security.SecurityElement]::Escape($inputDir)
    $mappedResults = [Security.SecurityElement]::Escape($results)
    @"
<Configuration>
  <Networking>Disable</Networking>
  <ClipboardRedirection>Disable</ClipboardRedirection>
  <AudioInput>Disable</AudioInput>
  <MappedFolders>
    <MappedFolder><HostFolder>$mappedInput</HostFolder><SandboxFolder>C:\Users\WDAGUtilityAccount\Desktop\FloatPasteInput</SandboxFolder><ReadOnly>true</ReadOnly></MappedFolder>
    <MappedFolder><HostFolder>$mappedResults</HostFolder><SandboxFolder>C:\Users\WDAGUtilityAccount\Desktop\FloatPasteResults</SandboxFolder><ReadOnly>false</ReadOnly></MappedFolder>
  </MappedFolders>
  <LogonCommand>
    <Command>cmd.exe /d /c "(copy /y C:\Users\WDAGUtilityAccount\Desktop\FloatPasteInput\run-v3.ps1 %TEMP%\FloatPasteSandbox-v3.ps1 &amp;&amp; powershell.exe -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File %TEMP%\FloatPasteSandbox-v3.ps1) &gt; C:\Users\WDAGUtilityAccount\Desktop\FloatPasteResults\launcher.log 2&gt;&amp;1"</Command>
  </LogonCommand>
</Configuration>
"@ | Set-Content -LiteralPath $config -Encoding UTF8
    Write-Host '正在打开 FloatPaste 测试沙盒窗口。'
    Start-Process -FilePath $launcher -ArgumentList ('"' + $config + '"')
    $boot = [Diagnostics.Stopwatch]::StartNew()
    while (!(Test-Path -LiteralPath $ready) -and $boot.Elapsed.TotalSeconds -lt 120) {
        Start-Sleep -Milliseconds 200
    }
    if (!(Test-Path -LiteralPath $ready) -or (Get-Content -LiteralPath $ready -Raw).Trim() -ne $runnerHash) {
        throw "沙盒启动超时或未载入当前测试脚本。查看 $results\launcher.log"
    }
}

function Get-BackgroundClient {
    $clients = @(Get-Process -Name WindowsSandboxClient, WindowsSandboxRemoteSession -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -eq $sessionId -and $_.MainWindowHandle -ne 0 })
    if ($clients.Count -ne 1) { throw '找不到唯一的沙盒桌面窗口。' }
    $window = $clients[0].MainWindowHandle
    if ([FloatPaste.SandboxWindow]::IsIconic($window) -or
        [FloatPaste.SandboxWindow]::GetForegroundWindow() -eq $window) {
        throw '测试沙盒必须位于后台并保持非最小化。请切换到其他宿主窗口后重试。'
    }
    $clients[0]
}

function Test-GuestDesktop ([string]$report, [string]$phase) {
    $reportId = Split-Path -Leaf $report
    $probePath = Join-Path $report "desktop-$phase.json"
    try {
        [IO.File]::WriteAllText($request, "probe-$phase-$reportId")
        $wait = [Diagnostics.Stopwatch]::StartNew()
        while (!(Test-Path -LiteralPath $probePath) -and $wait.Elapsed.TotalSeconds -lt 10) {
            Start-Sleep -Milliseconds 100
        }
        if (!(Test-Path -LiteralPath $probePath)) {
            @{ Ready = $false; Error = 'Guest probe timed out' } |
                ConvertTo-Json | Set-Content -LiteralPath (Join-Path $report "desktop-$phase-timeout.json") -Encoding UTF8
            return $false
        }
        return (Get-Content -LiteralPath $probePath -Raw | ConvertFrom-Json).Ready -eq $true
    } finally {
        Remove-Item -LiteralPath $request -ErrorAction SilentlyContinue
    }
}

New-Item -ItemType Directory -Force -Path $inputDir, $results | Out-Null
$lockPath = Join-Path $channel 'channel.lock'
try {
    $lock = [IO.File]::Open($lockPath, 'OpenOrCreate', 'ReadWrite', 'None')
} catch [IO.IOException] {
    throw '同一个工作区已有沙盒测试在运行。'
}

$submitted = $false
$job = $null
$hostRecord = $null
try {
    $running = @(Get-ProjectSandbox)
    $runnerHash = (Get-FileHash -LiteralPath $runner).Hash
    if ($Prepare -or $Fresh) {
        if ($Fresh -and $running.Count -eq 1) {
            Stop-ProjectSandbox $running[0]
            $running = @()
        }
        if ($running.Count -eq 0) { Start-ProjectSandbox }
        if (!(Test-Path -LiteralPath $ready) -or (Get-Content -LiteralPath $ready -Raw).Trim() -ne $runnerHash) {
            throw '沙盒中的测试运行器未就绪或版本已变化。需要重新准备时使用 -Fresh。'
        }
        Write-Host '测试沙盒已准备好。切换回日常应用并保持沙盒窗口非最小化，即可运行检查。'
        return
    }
    if ($running.Count -ne 1) {
        throw '没有正在运行的 FloatPaste 测试沙盒。可在方便打开窗口时使用 test-sandbox.ps1 -Prepare，或运行 check.ps1 -NoDesktop。'
    }

    $id = [guid]::NewGuid().ToString('N')
    $job = Join-Path $inputDir $id
    $report = Join-Path $results $id
    New-Item -ItemType Directory -Path $report | Out-Null
    Write-Host "沙盒报告目录 $report"
    $resultPath = Join-Path $report 'result.json'
    $hostRecord = [ordered]@{
        SandboxClientId = $null; Reused = $true; ForegroundAtSubmit = $null
        KeptInBackground = $false; DesktopInterruption = $null
        Release = [bool]$Release; SnapshotScale = $SnapshotScale; Seconds = $null; Error = $null
    }
    if (!(Test-Path -LiteralPath $ready) -or (Get-Content -LiteralPath $ready -Raw).Trim() -ne $runnerHash) {
        throw '沙盒里的测试运行器未就绪或版本已变化。可在方便打开窗口时运行 test-sandbox.ps1 -Fresh。'
    }
    if (!(Test-Path -LiteralPath $runtime -PathType Leaf)) { throw '请先安装 x64 Microsoft Visual C++ Redistributable。' }
    $client = Get-BackgroundClient
    if (!(Test-GuestDesktop $report 'reuse')) { throw "沙盒交互桌面未响应。查看 $report 下的 desktop-reuse 日志。" }

    New-Item -ItemType Directory -Path $job | Out-Null
    if ($MeasureSearch) { New-Item -ItemType File -Path (Join-Path $job 'measure-search.txt') | Out-Null }
    if ($MeasureLatency) { New-Item -ItemType File -Path (Join-Path $job 'measure-latency.txt') | Out-Null }
    if ($SnapshotScale) { [IO.File]::WriteAllText((Join-Path $job 'snapshot-scale.txt'), $SnapshotScale) }
    Push-Location $repo
    $originalTarget = $env:CARGO_TARGET_DIR
    $originalScale = $env:SLINT_SCALE_FACTOR
    try {
        $cargoLog = Join-Path $report 'cargo.jsonl'
        $buildArgs = @('--locked', '-p', 'floatpaste-native', '--bin', 'floatpaste', '--no-run', '--message-format=json-render-diagnostics')
        if ($SnapshotScale) {
            $env:SLINT_SCALE_FACTOR = $SnapshotScale
        } else {
            Remove-Item Env:SLINT_SCALE_FACTOR -ErrorAction SilentlyContinue
            $buildArgs += @('--test', 'e2e_smoke')
        }
        if ($Release) {
            # 日常实例可能正占用 target\release\floatpaste.exe。
            $env:CARGO_TARGET_DIR = Join-Path $repo 'target\sandbox-release'
            $buildArgs += '--release'
        }
        Write-Host '编译本轮沙盒测试产物。'
        cargo test @buildArgs | Set-Content -LiteralPath $cargoLog -Encoding UTF8
        if ($LASTEXITCODE -ne 0) { throw "编译失败，见 $cargoLog" }
        $executables = Get-Content -LiteralPath $cargoLog | ForEach-Object { $_ | ConvertFrom-Json } |
            Where-Object { $_.reason -eq 'compiler-artifact' -and $_.executable }
        $unit = @($executables | Where-Object { $_.target.name -eq 'floatpaste' -and $_.profile.test })
        if ($unit.Count -ne 1) { throw "单元测试产物不完整，见 $cargoLog" }
        Copy-Item -LiteralPath $unit[0].executable -Destination (Join-Path $job 'floatpaste-test.exe')
        if (!$SnapshotScale) {
            $app = @($executables | Where-Object { $_.target.name -eq 'floatpaste' -and -not $_.profile.test })
            $test = @($executables | Where-Object { $_.target.name -eq 'e2e_smoke' -and $_.profile.test })
            if ($app.Count -ne 1 -or $test.Count -ne 1) { throw "程序或 L3 产物不完整，见 $cargoLog" }
            Copy-Item -LiteralPath $app[0].executable -Destination (Join-Path $job 'floatpaste.exe')
            Copy-Item -LiteralPath $test[0].executable -Destination (Join-Path $job 'e2e_smoke.exe')
        }
        Copy-Item -LiteralPath $runtime -Destination $job
        Get-ChildItem -LiteralPath $job -File | Get-FileHash | Select-Object Hash, Path |
            ConvertTo-Json | Set-Content -LiteralPath (Join-Path $report 'artifacts.json') -Encoding UTF8
        git rev-parse HEAD | Set-Content -LiteralPath (Join-Path $report 'commit.txt') -Encoding ASCII
    } finally {
        [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $originalTarget, 'Process')
        [Environment]::SetEnvironmentVariable('SLINT_SCALE_FACTOR', $originalScale, 'Process')
        Pop-Location
    }

    $current = @(Get-ProjectSandbox)
    if ($current.Count -ne 1 -or $current[0].ProcessId -ne $running[0].ProcessId -or
        $current[0].CreationDate -ne $running[0].CreationDate) { throw '编译期间测试沙盒已更换，请重新运行。' }
    $desktop = Get-BackgroundClient
    if ($desktop.Id -ne $client.Id -or $desktop.MainWindowHandle -ne $client.MainWindowHandle) {
        throw '编译期间沙盒客户端已更换，请重新运行。'
    }
    $window = $desktop.MainWindowHandle
    $hostRecord.SandboxClientId = $desktop.Id
    $hostRecord.ForegroundAtSubmit = $false
    $submitted = $true
    [IO.File]::WriteAllText($request, $id)
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $timeoutSeconds = if ($SnapshotScale) { 360 } else { 320 }
    if ($MeasureSearch) { $timeoutSeconds += 120 }
    if ($MeasureLatency) { $timeoutSeconds += 600 }
    do {
        if (![FloatPaste.SandboxWindow]::IsWindow($window)) { throw "沙盒在测试期间关闭。报告目录 $report" }
        if (!$hostRecord.DesktopInterruption) {
            $reason = if ([FloatPaste.SandboxWindow]::IsIconic($window)) {
                'Minimized'
            } elseif ([FloatPaste.SandboxWindow]::GetForegroundWindow() -eq $window) {
                'Foreground'
            }
            if ($reason) {
                $hostRecord.DesktopInterruption = @{ Reason = $reason; ElapsedMilliseconds = $timer.ElapsedMilliseconds }
            }
        }
        if (Test-Path -LiteralPath $resultPath -PathType Leaf) { break }
        if ($timer.Elapsed.TotalSeconds -ge $timeoutSeconds) { throw "沙盒测试超时，见 $report" }
        Start-Sleep -Milliseconds 75
    } while ($true)
    $hostRecord.Seconds = [Math]::Round($timer.Elapsed.TotalSeconds, 2)
    $hostRecord.KeptInBackground = !$hostRecord.DesktopInterruption
    $outcome = Get-Content -LiteralPath $resultPath -Raw | ConvertFrom-Json
    if ($outcome.Error -or $outcome.UnitExitCode -ne 0) {
        throw "沙盒测试失败。查看 $resultPath 和 $report 下的日志。"
    }
    if ($hostRecord.DesktopInterruption) {
        $reason = if ($hostRecord.DesktopInterruption.Reason -eq 'Minimized') { '被最小化' } else { '进入前台' }
        throw "沙盒在提交请求后 $($hostRecord.DesktopInterruption.ElapsedMilliseconds) ms $reason。报告目录 $report"
    }
    if ($SnapshotScale) {
        if ($outcome.SnapshotScale -cne $SnapshotScale -or $outcome.SnapshotCount -le 0) {
            throw "沙盒未生成所选缩放档的截图，见 $resultPath"
        }
        Write-Host "沙盒 L2 截图通过，缩放 $SnapshotScale，生成 $($outcome.SnapshotCount) 张截图。"
    } else {
        if ($outcome.ExitCode -ne 0 -or !$outcome.FocusPassed -or !$outcome.PickerPastePassed -or !$outcome.SearchPastePassed -or
            ($MeasureSearch -and $outcome.SearchBenchmarkExitCode -ne 0) -or
            ($MeasureLatency -and $outcome.LatencyBenchmarkExitCode -ne 0)) {
            throw "E2E 未完整通过。查看 $resultPath 和 stdout.log、stderr.log。"
        }
        Write-Host ('E2E 通过，包含焦点还原、速贴与搜索上屏；单元测试通过。沙盒测试耗时 {0:N2} 秒。' -f $outcome.Seconds)
    }
} catch {
    if ($hostRecord) { $hostRecord.Error = $_.Exception.Message }
    throw
} finally {
    try {
        if ($submitted) { Remove-Item -LiteralPath $request -ErrorAction SilentlyContinue }
        if ($hostRecord) { $hostRecord | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $report 'host.json') -Encoding UTF8 }
        # 没有结束报告时，来宾可能还持有输入文件；超时保留目录用于排查。
        if ($job -and (Test-Path -LiteralPath $job) -and (!$submitted -or (Test-Path -LiteralPath $resultPath))) {
            Get-ChildItem -LiteralPath $job -File | Remove-Item -ErrorAction Stop
            [IO.Directory]::Delete($job)
        }
    } finally {
        $lock.Dispose()
    }
}
