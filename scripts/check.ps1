#Requires -Version 7.2
[CmdletBinding()]
param(
    [ValidateSet('All', 'Rust', 'Scripts')]
    [string]$Scope = 'All',
    [switch]$UiSnapshots,
    [switch]$NoSandbox,
    [switch]$ReuseOnly
)

$ErrorActionPreference = 'Stop'
if ($NoSandbox -and $ReuseOnly) { throw '-NoSandbox 与 -ReuseOnly 不能同时使用。' }

$PSNativeCommandUseErrorActionPreference = $false
$repoRoot = Split-Path $PSScriptRoot -Parent
$runId = (Get-Date -Format 'yyyyMMdd-HHmmss') + '-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
$runDir = Join-Path $repoRoot ".artifacts/checks/$runId"
$reportPath = Join-Path $runDir 'result.json'
$steps = [System.Collections.Generic.List[object]]::new()

function Add-Check([string]$Name, [string]$Program, [string[]]$Arguments) {
    $steps.Add([ordered]@{
        name = $Name; program = $Program; arguments = $Arguments
        status = 'not_run'; exit_code = $null; log = "$Name.log"
    })
}

function Get-SourceSnapshot {
    $head = & git rev-parse HEAD
    if ($LASTEXITCODE -ne 0) { throw '无法读取 Git 提交。' }
    $status = @(& git -c core.quotepath=false status --short --untracked-files=all)
    if ($LASTEXITCODE -ne 0) { throw '无法读取工作区状态。' }
    $files = & git ls-files --cached --others --exclude-standard -z
    if ($LASTEXITCODE -ne 0) { throw '无法枚举验证源码。' }
    # 哈希包含未跟踪源码与删除标记，排除 Git 忽略的构建产物和报告。
    $entries = foreach ($file in (($files -join "`n").Split([char]0, [StringSplitOptions]::RemoveEmptyEntries) | Sort-Object -Unique)) {
        $path = Join-Path $repoRoot $file
        $hash = if (Test-Path -LiteralPath $path -PathType Leaf) { (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash } else { 'deleted' }
        "$file`0$hash"
    }
    $bytes = [Text.Encoding]::UTF8.GetBytes(($entries -join "`n"))
    $digest = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes))
    return [ordered]@{ head = "$head"; status = $status; content_sha256 = $digest }
}

if ($Scope -in 'All', 'Scripts') {
    Add-Check 'scripts' 'node' @('--test', 'scripts/check.test.mjs', 'scripts/release-notes.test.mjs')
}
$sandbox = $null
if ($Scope -in 'All', 'Rust') {
    Add-Check 'fmt' 'cargo' @('fmt', '--all', '--', '--check')
    $rustArgs = @('test', '--locked', '-p', 'floatpaste-core', '-p', 'floatpaste-native', '--', '--nocapture')
    if (!$NoSandbox) {
        $rustArgs += @('--skip', 'l2_headless_ui_contracts', '--skip', 'app_e2e_smoke_flow')
    }
    Add-Check 'rust-tests' 'cargo' $rustArgs
    Add-Check 'native-build' 'cargo' @('build', '--locked', '-p', 'floatpaste-native')
    if (!$NoSandbox) {
        $sandboxArgs = @('-NoProfile', '-File', 'scripts/test-sandbox.ps1')
        if ($ReuseOnly) { $sandboxArgs += '-ReuseOnly' }
        Add-Check 'sandbox' 'pwsh' $sandboxArgs
        $sandbox = [ordered]@{
            result = $null; host = $null; exit_code = $null; unit_exit_code = $null
            focus_passed = $null; picker_paste_passed = $null; search_paste_passed = $null
            reused = $null; foreground_at_submit = $null; kept_in_background = $null
        }
    }
}
if ($UiSnapshots) {
    foreach ($scale in '1', '1.25', '1.5') {
        Add-Check "ui-$scale" 'cargo' @('test', '--locked', '-p', 'floatpaste-native', '--bin', 'floatpaste', 'l2_headless_ui_contracts', '--', '--nocapture')
    }
}

$report = [ordered]@{
    scope = $Scope; ui_snapshots = [bool]$UiSnapshots; status = 'running'
    environment = [ordered]@{ os = [Environment]::OSVersion.VersionString; powershell = "$($PSVersionTable.PSVersion)"; repo = $repoRoot }
    started_at = [DateTimeOffset]::Now.ToString('o'); finished_at = $null
    source_start = $null; source_end = $null; source_changed = $null
    steps = $steps; sandbox = $sandbox; coverage_notes = @(); error = $null
}
$exitCode = 1
$savedEnv = @{}
$savedConsoleEncoding = [Console]::OutputEncoding
$savedOutputEncoding = $OutputEncoding
Push-Location $repoRoot
try {
    New-Item -ItemType Directory -Path $runDir -ErrorAction Stop | Out-Null
    # Node 与 Rust 输出 UTF-8，不能按宿主 Windows 代码页解码中文证据。
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    $OutputEncoding = [Console]::OutputEncoding
    $report.source_start = Get-SourceSnapshot
    foreach ($name in 'FLOATPASTE_E2E_STRICT', 'FLOATPASTE_E2E_KEEP', 'FLOATPASTE_E2E_EXE', 'FLOATPASTE_UI_SNAPSHOTS', 'SLINT_SCALE_FACTOR', 'FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS') {
        $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }
    $env:FLOATPASTE_E2E_STRICT = '1'
    $env:FLOATPASTE_E2E_KEEP = '1'
    # 完整门槛以默认呈现配置运行；截图步骤再逐档设置并经 Cargo 重编译。
    Remove-Item Env:FLOATPASTE_E2E_EXE, Env:FLOATPASTE_UI_SNAPSHOTS, Env:SLINT_SCALE_FACTOR, Env:FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS -ErrorAction SilentlyContinue
    foreach ($step in $steps) {
        $isUi = $step.name.StartsWith('ui-')
        if ($isUi) {
            $env:FLOATPASTE_UI_SNAPSHOTS = '1'
            $env:SLINT_SCALE_FACTOR = $step.name.Substring(3)
        }
        $step.status = 'running'
        $report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $reportPath -Encoding utf8
        $logPath = Join-Path $runDir $step.log
        New-Item -ItemType File -Path $logPath -ErrorAction Stop | Out-Null
        Write-Host "[$($step.name)] $($step.program) $($step.arguments -join ' ')"
        $program = $step.program
        $commandArgs = $step.arguments
        $allowHostDesktopTests = $isUi -or ($NoSandbox -and $step.name -eq 'rust-tests')
        if ($allowHostDesktopTests) { $env:FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS = '1' }
        & $program @commandArgs 2>&1 | Tee-Object -FilePath $logPath | ForEach-Object { Write-Host $_ }
        $step.exit_code = $LASTEXITCODE
        if ($allowHostDesktopTests) { Remove-Item Env:FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS }
        $logLines = @(Get-Content -LiteralPath $logPath)
        $report.coverage_notes += @($logLines | Where-Object {
            $_ -match '::warning::|跳过.*(焦点|前台)|(焦点|前台).*未覆盖|^test .* \.\.\. ignored'
        } | ForEach-Object { "[$($step.name)] $_" })
        $failure = if ($step.exit_code -ne 0) { "检查 $($step.name) 失败，退出码 $($step.exit_code)。" }
        if ($step.name -eq 'sandbox') {
            try {
                $submission = $logLines | Select-String '^已提交 E2E，报告目录 (.+)$' | Select-Object -Last 1
                if (!$submission) { throw 'sandbox.log 未提供沙盒报告目录。' }
                $sandboxDir = [IO.Path]::GetFullPath($submission.Matches[0].Groups[1].Value, $repoRoot)
                $sandbox.result = Join-Path $sandboxDir 'result.json'
                $sandbox.host = Join-Path $sandboxDir 'host.json'
                foreach ($path in $sandbox.result, $sandbox.host) {
                    if (!(Test-Path -LiteralPath $path -PathType Leaf)) { throw "沙盒报告文件不存在：$path" }
                }
                $guestReport = Get-Content -LiteralPath $sandbox.result -Raw | ConvertFrom-Json
                $hostReport = Get-Content -LiteralPath $sandbox.host -Raw | ConvertFrom-Json
                $sandbox.exit_code = $guestReport.ExitCode
                $sandbox.unit_exit_code = $guestReport.UnitExitCode
                $sandbox.focus_passed = $guestReport.FocusPassed
                $sandbox.picker_paste_passed = $guestReport.PickerPastePassed
                $sandbox.search_paste_passed = $guestReport.SearchPastePassed
                $sandbox.reused = $hostReport.Reused
                $sandbox.foreground_at_submit = $hostReport.ForegroundAtSubmit
                $sandbox.kept_in_background = $hostReport.KeptInBackground
                $missingChecks = @('focus_passed', 'picker_paste_passed', 'search_paste_passed' | Where-Object {
                    $sandbox[$_] -isnot [bool] -or !$sandbox[$_]
                })
                if ($missingChecks.Count -gt 0) {
                    throw "沙盒报告缺少通过记录：$($missingChecks -join ', ')。"
                }
            }
            catch {
                $failure = (@($failure, $_.Exception.Message) | Where-Object { $_ }) -join ' '
            }
        }
        if ($failure) { throw $failure }
        $step.status = 'passed'
    }
    $report.status = 'passed'
    $exitCode = 0
}
catch {
    $report.status = 'failed'
    $report.error = $_.Exception.Message
    foreach ($step in $steps) {
        if ($step.status -eq 'running') { $step.status = 'failed' }
    }
    Write-Host $report.error -ForegroundColor Red
}
finally {
    foreach ($name in $savedEnv.Keys) {
        [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process')
    }
    try {
        $report.source_end = Get-SourceSnapshot
        $report.source_changed = ($report.source_start | ConvertTo-Json -Compress) -cne ($report.source_end | ConvertTo-Json -Compress)
        if ($report.source_changed) {
            $report.status = 'failed'
            $report.error = (@($report.error, '执行期间源码状态发生变化，需按影响重新验证。') | Where-Object { $_ }) -join ' '
            $exitCode = 1
        }
        $report.finished_at = [DateTimeOffset]::Now.ToString('o')
        $report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $reportPath -Encoding utf8
        Write-Host "检查结果：$($report.status)；报告：$reportPath"
    }
    catch {
        $exitCode = 1
        Write-Host "无法保存验证报告：$($_.Exception.Message)" -ForegroundColor Red
    }
    [Console]::OutputEncoding = $savedConsoleEncoding
    $OutputEncoding = $savedOutputEncoding
    Pop-Location
}
exit $exitCode
