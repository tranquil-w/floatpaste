#requires -Version 5.1
$ErrorActionPreference = 'Stop'
if ($env:USERNAME -ne 'WDAGUtilityAccount') { throw 'This runner is for Windows Sandbox only.' }

$inputDir = 'C:\Users\WDAGUtilityAccount\Desktop\FloatPasteInput'
$results = 'C:\Users\WDAGUtilityAccount\Desktop\FloatPasteResults'
$request = Join-Path $inputDir 'request.txt'
Add-Type -Namespace FloatPaste -Name GuestDesktop -MemberDefinition @'
[System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential)]
public struct Point { public int X, Y; }
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError=true)]
public static extern bool GetCursorPos(out Point point);
[System.Runtime.InteropServices.DllImport("user32.dll")]
public static extern System.IntPtr GetForegroundWindow();
'@
$hash = (Get-FileHash -LiteralPath $PSCommandPath).Hash
[IO.File]::WriteAllText((Join-Path $results 'ready.tmp'), $hash)
Move-Item -LiteralPath (Join-Path $results 'ready.tmp') -Destination (Join-Path $results 'ready.txt') -Force

$lastId = ''
$lastProbe = ''
while ($true) {
    Start-Sleep -Milliseconds 150
    if (!(Test-Path -LiteralPath $request)) { continue }
    try {
        $id = [IO.File]::ReadAllText($request)
    } catch [IO.IOException] {
        continue
    }
    if ($id -cmatch '^probe-(reuse|cold)-([0-9a-f]{32})$') {
        if ($id -eq $lastProbe) { continue }
        $lastProbe = $id
        $phase = $Matches[1]
        $probeReport = Join-Path $results $Matches[2]
        if (!(Test-Path -LiteralPath $probeReport)) { continue }
        $point = New-Object 'FloatPaste.GuestDesktop+Point'
        $cursor = [FloatPaste.GuestDesktop]::GetCursorPos([ref]$point)
        $cursorError = if ($cursor) { 0 } else { [Runtime.InteropServices.Marshal]::GetLastWin32Error() }
        $foreground = [FloatPaste.GuestDesktop]::GetForegroundWindow() -ne [IntPtr]::Zero
        $probePath = Join-Path $probeReport "desktop-$phase.json"
        @{
            # 刚启动的桌面可能暂时没有前台窗口；读取光标才是输入桌面的可访问性探针。
            Ready = $cursor
            CursorError = $cursorError
            HasForeground = $foreground
        } | ConvertTo-Json | Set-Content -LiteralPath "$probePath.tmp" -Encoding UTF8
        Move-Item -LiteralPath "$probePath.tmp" -Destination $probePath
        continue
    }
    if ($id -eq $lastId -or $id -cnotmatch '^[0-9a-f]{32}$') { continue }
    $lastId = $id
    $job = Join-Path $inputDir $id
    $report = Join-Path $results $id
    $resultPath = Join-Path $report 'result.json'
    if (!(Test-Path -LiteralPath $report) -or (Test-Path -LiteralPath $resultPath)) { continue }

    $outcome = @{
        ExitCode = $null; UnitExitCode = $null; SearchBenchmarkExitCode = $null; LatencyBenchmarkExitCode = $null
        Seconds = $null; Error = $null
        FocusPassed = $false; PickerPastePassed = $false; SearchPastePassed = $false
    }
    $work = Join-Path $env:LOCALAPPDATA "FloatPaste-E2E-$id"
    try {
        if (Get-Process -Name floatpaste -ErrorAction SilentlyContinue) {
            throw 'FloatPaste is already running in this sandbox.'
        }
        $temp = Join-Path $work 'temp'
        New-Item -ItemType Directory -Path $work | Out-Null
        New-Item -ItemType Directory -Path $temp | Out-Null
        foreach ($file in 'floatpaste.exe', 'floatpaste-test.exe', 'e2e_smoke.exe', 'vcruntime140.dll') {
            Copy-Item -LiteralPath (Join-Path $job $file) -Destination $work
        }

        # 先跑 bin 单元测试（纯逻辑断言与无头呈现契约），失败即报不进 E2E。
        $suites = @(@{ Args = '--nocapture'; Log = 'unit.log'; Field = 'UnitExitCode' })
        if (Test-Path -LiteralPath (Join-Path $job 'measure-search.txt')) {
            $suites += @{
                Args = '--ignored --exact search::benchmark::measure_search_repository --nocapture'
                Log = 'search-benchmark.log'
                Field = 'SearchBenchmarkExitCode'
            }
        }
        foreach ($suite in $suites) {
            $unitStartInfo = New-Object Diagnostics.ProcessStartInfo
            $unitStartInfo.FileName = Join-Path $work 'floatpaste-test.exe'
            $unitStartInfo.Arguments = $suite.Args
            $unitStartInfo.WorkingDirectory = $work
            $unitStartInfo.UseShellExecute = $false
            $unitStartInfo.CreateNoWindow = $true
            $unitStartInfo.RedirectStandardOutput = $true
            $unitStartInfo.RedirectStandardError = $true
            $unitStartInfo.StandardOutputEncoding = [Text.Encoding]::UTF8
            $unitStartInfo.StandardErrorEncoding = [Text.Encoding]::UTF8
            $unitStartInfo.EnvironmentVariables['TEMP'] = $temp
            $unitStartInfo.EnvironmentVariables['TMP'] = $temp
            $unit = [Diagnostics.Process]::Start($unitStartInfo)
            try {
                $unitStdout = $unit.StandardOutput.ReadToEndAsync()
                $unitStderr = $unit.StandardError.ReadToEndAsync()
                if (-not $unit.WaitForExit(120000)) {
                    $unit.Kill()
                    throw "$($suite.Log) exceeded the 120-second limit."
                }
                if (-not [Threading.Tasks.Task]::WaitAll([Threading.Tasks.Task[]]@($unitStdout, $unitStderr), 3000)) {
                    throw "$($suite.Log) closed without releasing its output streams."
                }
                $outcome[$suite.Field] = $unit.ExitCode
                [IO.File]::WriteAllText((Join-Path $report $suite.Log), $unitStdout.Result + $unitStderr.Result)
                if ($unit.ExitCode -ne 0) { throw "Tests failed; see $($suite.Log)." }
                if ($suite.Field -eq 'SearchBenchmarkExitCode' -and
                    $unitStdout.Result -cnotmatch '(?m)^search_benchmark complete\r?$') {
                    throw 'Search benchmark did not complete; see search-benchmark.log.'
                }
            } finally {
                $unit.Dispose()
            }
        }

        $startInfo = New-Object Diagnostics.ProcessStartInfo
        $startInfo.FileName = Join-Path $work 'e2e_smoke.exe'
        $startInfo.WorkingDirectory = $work
        $startInfo.UseShellExecute = $false
        $startInfo.CreateNoWindow = $true
        $startInfo.RedirectStandardOutput = $true
        $startInfo.RedirectStandardError = $true
        $startInfo.StandardOutputEncoding = [Text.Encoding]::UTF8
        $startInfo.StandardErrorEncoding = [Text.Encoding]::UTF8
        $startInfo.EnvironmentVariables['TEMP'] = $temp
        $startInfo.EnvironmentVariables['TMP'] = $temp
        $startInfo.EnvironmentVariables['FLOATPASTE_E2E_EXE'] = Join-Path $work 'floatpaste.exe'
        if (Test-Path -LiteralPath (Join-Path $job 'measure-latency.txt')) {
            $startInfo.Arguments = '--ignored --exact latency_benchmark::interaction_latency_benchmark --nocapture'
            $startInfo.EnvironmentVariables.Remove('FLOATPASTE_E2E_STRICT')
            $benchmark = [Diagnostics.Process]::Start($startInfo)
            try {
                $stdout = $benchmark.StandardOutput.ReadToEndAsync()
                $stderr = $benchmark.StandardError.ReadToEndAsync()
                $finished = $benchmark.WaitForExit(600000)
                if (!$finished) { $benchmark.Kill() }
                if (-not [Threading.Tasks.Task]::WaitAll([Threading.Tasks.Task[]]@($stdout, $stderr), 3000)) {
                    throw 'Latency benchmark closed without releasing its output streams.'
                }
                [IO.File]::WriteAllText((Join-Path $report 'latency-benchmark.log'), $stdout.Result + $stderr.Result)
                if (!$finished) { throw 'Latency benchmark exceeded the 600-second limit; see latency-benchmark.log.' }
                $outcome.LatencyBenchmarkExitCode = $benchmark.ExitCode
                if ($benchmark.ExitCode -ne 0) { throw 'Latency benchmark failed; see latency-benchmark.log.' }
                if ($stdout.Result -cnotmatch '(?m)^latency_benchmark complete\r?$') {
                    throw 'Latency benchmark did not complete; see latency-benchmark.log.'
                }
            } finally {
                $benchmark.Dispose()
            }
        }
        $startInfo.Arguments = '--nocapture'
        $startInfo.EnvironmentVariables['FLOATPASTE_E2E_STRICT'] = '1'

        $timer = [Diagnostics.Stopwatch]::StartNew()
        $test = [Diagnostics.Process]::Start($startInfo)
        try {
            $stdout = $test.StandardOutput.ReadToEndAsync()
            $stderr = $test.StandardError.ReadToEndAsync()
            if (-not $test.WaitForExit(150000)) {
                $test.Kill()
                throw 'E2E exceeded the 150-second limit.'
            }
            if (-not [Threading.Tasks.Task]::WaitAll([Threading.Tasks.Task[]]@($stdout, $stderr), 3000)) {
                throw 'E2E closed without releasing its output streams.'
            }
            $outcome.Seconds = [Math]::Round($timer.Elapsed.TotalSeconds, 2)
            $outcome.ExitCode = $test.ExitCode
            $outcome.FocusPassed = $stderr.Result.Contains('焦点还原段通过')
            $outcome.PickerPastePassed = $stderr.Result.Contains('速贴快捷键与普通文本上屏通过')
            $outcome.SearchPastePassed = $stderr.Result.Contains('搜索快捷键与富文本按纯文本上屏通过')
            [IO.File]::WriteAllText((Join-Path $report 'stdout.log'), $stdout.Result)
            [IO.File]::WriteAllText((Join-Path $report 'stderr.log'), $stderr.Result)
        } finally {
            $test.Dispose()
        }
    } catch {
        $outcome.Error = $_.Exception.Message
    } finally {
        $outcome | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $report 'result.tmp') -Encoding UTF8
        if (!$outcome.Error -and $outcome.ExitCode -eq 0 -and $outcome.FocusPassed -and
            $outcome.PickerPastePassed -and $outcome.SearchPastePassed) {
            foreach ($file in 'floatpaste.exe', 'floatpaste-test.exe', 'e2e_smoke.exe', 'vcruntime140.dll') {
                Remove-Item -LiteralPath (Join-Path $work $file) -ErrorAction SilentlyContinue
            }
            foreach ($dir in $temp, $work) {
                if (-not (Get-ChildItem -LiteralPath $dir -Force)) { [IO.Directory]::Delete($dir) }
            }
        }
        Move-Item -LiteralPath (Join-Path $report 'result.tmp') -Destination $resultPath
    }
}
