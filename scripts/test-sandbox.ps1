#requires -Version 5.1
param([switch]$MeasureSearch, [switch]$Fresh, [switch]$ReuseOnly, [switch]$MeasureLatency, [switch]$Release)

$ErrorActionPreference = 'Stop'
if ($ReuseOnly -and $Fresh) { throw '-ReuseOnly 与 -Fresh 不能同时使用。' }

$repo = Split-Path -Parent $PSScriptRoot
$channel = Join-Path $repo '.artifacts\sandbox-channel'
$inputDir = Join-Path $channel 'input'
$results = Join-Path $channel 'results'
$config = Join-Path $channel 'FloatPaste-E2E.wsb'
$request = Join-Path $inputDir 'request.txt'
$ready = Join-Path $results 'ready.txt'
$runner = Join-Path $PSScriptRoot 'test-sandbox-guest.ps1'
$launcher = Join-Path $env:WINDIR 'System32\WindowsSandbox.exe'
$runtime = Join-Path $env:WINDIR 'System32\vcruntime140.dll'
if (-not (Test-Path -LiteralPath $launcher)) { throw '请先启用 Windows Sandbox 并重启。' }
if (-not (Test-Path -LiteralPath $runtime)) { throw '请先安装 x64 Microsoft Visual C++ Redistributable。' }

Add-Type -Namespace FloatPaste -Name SandboxWindow -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool IsWindow(System.IntPtr window);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool IsIconic(System.IntPtr window);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow();
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool ShowWindowAsync(System.IntPtr window, int command);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool SetWindowPos(System.IntPtr window, System.IntPtr after, int x, int y, int cx, int cy, uint flags);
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
    Copy-Item -LiteralPath $runner -Destination (Join-Path $inputDir 'run.ps1') -Force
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
    <Command>cmd.exe /d /c "(copy /y C:\Users\WDAGUtilityAccount\Desktop\FloatPasteInput\run.ps1 %TEMP%\FloatPasteSandbox.ps1 &amp;&amp; powershell.exe -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File %TEMP%\FloatPasteSandbox.ps1) &gt; C:\Users\WDAGUtilityAccount\Desktop\FloatPasteResults\launcher.log 2&gt;&amp;1"</Command>
  </LogonCommand>
</Configuration>
"@ | Set-Content -LiteralPath $config -Encoding UTF8
    Write-Host '首次启动 FloatPaste 测试沙盒。'
    Start-Process -FilePath $launcher -ArgumentList ('"' + $config + '"')
    $boot = [Diagnostics.Stopwatch]::StartNew()
    while (!(Test-Path -LiteralPath $ready) -and $boot.Elapsed.TotalSeconds -lt 120) {
        Start-Sleep -Milliseconds 200
    }
    if (!(Test-Path -LiteralPath $ready) -or (Get-Content -LiteralPath $ready -Raw).Trim() -ne $runnerHash) {
        throw "沙盒启动超时或未载入当前测试脚本。查看 $results\launcher.log"
    }
}

function Get-ClientWindow ([switch]$PlaceInBackground) {
    $clients = @(Get-Process -Name WindowsSandboxClient, WindowsSandboxRemoteSession -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -eq $sessionId -and $_.MainWindowHandle -ne 0 })
    if ($clients.Count -ne 1) { throw '找不到唯一的沙盒桌面窗口。' }
    $window = $clients[0].MainWindowHandle
    # 只在刚启动后摆放一次。复用时入口不再移动沙盒窗口：用户自己打开或最小化都只提示。
    if ($PlaceInBackground) {
        if ([FloatPaste.SandboxWindow]::GetForegroundWindow() -eq $window) {
            # SW_MINIMIZE 让出前台给宿主的下一个窗口。
            [void][FloatPaste.SandboxWindow]::ShowWindowAsync($window, 6)
            $wait = [Diagnostics.Stopwatch]::StartNew()
            while (![FloatPaste.SandboxWindow]::IsIconic($window) -and $wait.ElapsedMilliseconds -lt 2000) {
                Start-Sleep -Milliseconds 50
            }
        }
        if ([FloatPaste.SandboxWindow]::IsIconic($window)) {
            # SW_SHOWNOACTIVATE 恢复桌面，HWND_BOTTOM + SWP_NOACTIVATE 保持在宿主窗口后面。
            [void][FloatPaste.SandboxWindow]::ShowWindowAsync($window, 4)
            $wait = [Diagnostics.Stopwatch]::StartNew()
            while ([FloatPaste.SandboxWindow]::IsIconic($window) -and $wait.ElapsedMilliseconds -lt 2000) {
                Start-Sleep -Milliseconds 50
            }
            [void][FloatPaste.SandboxWindow]::SetWindowPos($window, [IntPtr]1, 0, 0, 0, 0, 0x13)
        }
        if ([FloatPaste.SandboxWindow]::IsIconic($window) -or
            [FloatPaste.SandboxWindow]::GetForegroundWindow() -eq $window) {
            throw '沙盒未能进入可交互的后台状态。请切换到其他宿主窗口，保持沙盒非最小化后重试。'
        }
    }

    $clients[0]
}

function Test-GuestDesktop ([string]$report, [string]$phase) {
    $reportId = Split-Path -Leaf $report
    $probePath = Join-Path $report "desktop-$phase.json"
    [IO.File]::WriteAllText($request, "probe-$phase-$reportId")
    try {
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
$files = 'floatpaste.exe', 'floatpaste-test.exe', 'e2e_smoke.exe', 'vcruntime140.dll'
try {
    [void]@(Get-ProjectSandbox)
    # -ReuseOnly 供要求不打断当前桌面的调用方复用：不启动、不重建、不关闭沙盒，条件不满足就报错。
    if ($ReuseOnly -and @(Get-ProjectSandbox).Count -ne 1) {
        throw '本项目的测试沙盒没有在运行。-ReuseOnly 不启动沙盒；需要启动时去掉该开关。'
    }
    $runnerHash = (Get-FileHash -LiteralPath $runner).Hash
    $id = [guid]::NewGuid().ToString('N')
    $job = Join-Path $inputDir $id
    $report = Join-Path $results $id
    New-Item -ItemType Directory -Path $job, $report | Out-Null
    if ($MeasureSearch) {
        New-Item -ItemType File -Path (Join-Path $job 'measure-search.txt') | Out-Null
        $files += 'measure-search.txt'
    }
    if ($MeasureLatency) {
        New-Item -ItemType File -Path (Join-Path $job 'measure-latency.txt') | Out-Null
        $files += 'measure-latency.txt'
    }
    Write-Host '编译当前工作区的 FloatPaste、单元测试和 L3 测试。'
    Push-Location $repo
    try {
        $cargoLog = Join-Path $report 'cargo.jsonl'
        # release 产物写独立目录：target\release\floatpaste.exe 可能正被日常实例占用。
        $profileArgs = @()
        if ($Release) {
            $env:CARGO_TARGET_DIR = Join-Path $repo 'target\sandbox-release'
            $profileArgs += '--release'
            Write-Host "按 release 构建，产物目录 $env:CARGO_TARGET_DIR。"
        }
        cargo test @profileArgs --locked -p floatpaste-native --test e2e_smoke --bin floatpaste --no-run --message-format=json-render-diagnostics |
            Set-Content -LiteralPath $cargoLog -Encoding UTF8
        if ($LASTEXITCODE -ne 0) { throw "编译失败，见 $cargoLog" }
        $executables = Get-Content -LiteralPath $cargoLog | ForEach-Object { $_ | ConvertFrom-Json } |
            Where-Object { $_.reason -eq 'compiler-artifact' -and $_.executable }
        $app = $executables | Where-Object { $_.target.name -eq 'floatpaste' -and -not $_.profile.test }
        $test = $executables | Where-Object { $_.target.name -eq 'e2e_smoke' -and $_.profile.test }
        $unit = $executables | Where-Object { $_.target.name -eq 'floatpaste' -and $_.profile.test }
        if (@($app).Count -ne 1 -or @($test).Count -ne 1 -or @($unit).Count -ne 1) { throw "编译产物不完整，见 $cargoLog" }
        Copy-Item -LiteralPath $app.executable -Destination (Join-Path $job 'floatpaste.exe')
        Copy-Item -LiteralPath $test.executable -Destination (Join-Path $job 'e2e_smoke.exe')
        Copy-Item -LiteralPath $unit.executable -Destination (Join-Path $job 'floatpaste-test.exe')
        Copy-Item -LiteralPath $runtime -Destination $job
        Get-ChildItem -LiteralPath $job -File | Get-FileHash | Select-Object Hash, Path |
            ConvertTo-Json | Set-Content -LiteralPath (Join-Path $report 'artifacts.json') -Encoding UTF8
        git rev-parse HEAD | Set-Content -LiteralPath (Join-Path $report 'commit.txt') -Encoding ASCII
    } finally {
        Pop-Location
    }

    $running = @(Get-ProjectSandbox)
    $reused = $running.Count -eq 1
    $recovery = $null
    if ($reused -and $Fresh) {
        $recovery = 'FreshRequested'
    } elseif ($reused) {
        # 复用不移动沙盒窗口，也不重建沙盒：不可复用的原因直接报告，由调用方决定是否加 -Fresh。
        $client = Get-ClientWindow
        if (!(Test-Path -LiteralPath $ready) -or
            (Get-Content -LiteralPath $ready -Raw).Trim() -ne $runnerHash) {
            throw "沙盒里的测试脚本不是当前版本（改过 scripts/test-sandbox-guest.ps1 后要重建才生效）。入口不自动重建沙盒；确认可以重启时加 -Fresh。"
        }
        if ([FloatPaste.SandboxWindow]::IsIconic($client.MainWindowHandle)) {
            throw '测试沙盒窗口已最小化。入口不代为移动沙盒窗口：请手动恢复该窗口（不必置前）后重试。'
        }
        if (!(Test-GuestDesktop $report 'reuse')) {
            throw "测试沙盒的交互桌面没有响应，探测记录在 $report 下的 desktop-*.json。入口不自动重建沙盒；确认可以重启时加 -Fresh。"
        }
    }
    if ($recovery) {
        Write-Host '按 -Fresh 重新创建本项目的测试沙盒。'
        Stop-ProjectSandbox $running[0]
        $reused = $false
    }
    if (!$reused) {
        Start-ProjectSandbox
        $client = Get-ClientWindow -PlaceInBackground
        if (!(Test-GuestDesktop $report 'cold')) {
            throw "新测试沙盒的交互桌面不可用。查看 $report 下的 desktop-cold 日志"
        }
    }
    $window = $client.MainWindowHandle
    # 提交时窗口已在前台多半是用户自己打开了沙盒：入口不动它，也不把保持前台算作干扰。
    $foregroundAtSubmit = [FloatPaste.SandboxWindow]::GetForegroundWindow() -eq $window

    # The guest accepts only a complete ID and retries transient mapped-folder reads.
    [IO.File]::WriteAllText($request, $id)
    $submitted = $true
    Write-Host "已提交 E2E，报告目录 $report"
    $resultPath = Join-Path $report 'result.json'
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $timeoutSeconds = 320
    if ($MeasureSearch) { $timeoutSeconds += 120 }
    if ($MeasureLatency) { $timeoutSeconds += 600 }
    $desktopInterruption = $null
    while (!(Test-Path -LiteralPath $resultPath)) {
        if (![FloatPaste.SandboxWindow]::IsWindow($window)) { throw "沙盒在测试期间关闭。报告目录 $report" }
        if (!$desktopInterruption) {
            $reason = if ([FloatPaste.SandboxWindow]::IsIconic($window)) {
                'Minimized'
            } elseif (!$foregroundAtSubmit -and [FloatPaste.SandboxWindow]::GetForegroundWindow() -eq $window) {
                'Foreground'
            }
            if ($reason) {
                $desktopInterruption = @{ Reason = $reason; ElapsedMilliseconds = $timer.ElapsedMilliseconds }
            }
        }
        if ($timer.Elapsed.TotalSeconds -ge $timeoutSeconds) { throw "沙盒测试超时，见 $report" }
        Start-Sleep -Milliseconds 75
    }
    foreach ($file in $files) { Remove-Item -LiteralPath (Join-Path $job $file) }
    [IO.Directory]::Delete($job)
    $outcome = Get-Content -LiteralPath $resultPath -Raw | ConvertFrom-Json
    $elapsed = [Math]::Round($timer.Elapsed.TotalSeconds, 2)
    @{ SandboxClientId = $client.Id; Reused = $reused; Recovery = $recovery; ForegroundAtSubmit = $foregroundAtSubmit
        KeptInBackground = !$desktopInterruption -and !$foregroundAtSubmit
        DesktopInterruption = $desktopInterruption; Release = [bool]$Release; Seconds = $elapsed } |
        ConvertTo-Json | Set-Content -LiteralPath (Join-Path $report 'host.json') -Encoding UTF8
    if ($outcome.Error -or $outcome.ExitCode -ne 0 -or -not $outcome.FocusPassed -or
        $outcome.UnitExitCode -ne 0 -or -not $outcome.PickerPastePassed -or -not $outcome.SearchPastePassed -or
        ($MeasureSearch -and $outcome.SearchBenchmarkExitCode -ne 0) -or
        ($MeasureLatency -and $outcome.LatencyBenchmarkExitCode -ne 0)) {
        throw "E2E 或单元测试未完整通过。查看 $resultPath 和 stdout.log、stderr.log、unit.log。"
    }
    if ($desktopInterruption) {
        $reason = if ($desktopInterruption.Reason -eq 'Minimized') { '被最小化' } else { '进入前台' }
        throw "E2E 已通过，但沙盒在提交请求后 $($desktopInterruption.ElapsedMilliseconds) ms $reason。报告目录 $report"
    }
    if ($foregroundAtSubmit) { Write-Host '沙盒窗口在提交时已位于前台，入口没有移动它；本轮不计为后台运行。' }
    Write-Host ('E2E 通过，包含焦点还原、速贴与搜索上屏；单元测试通过。沙盒测试耗时 {0:N2} 秒。' -f $outcome.Seconds)
} finally {
    if ($submitted) { Remove-Item -LiteralPath $request -ErrorAction SilentlyContinue }
    $lock.Dispose()
}
