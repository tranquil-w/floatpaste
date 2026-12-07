import assert from "node:assert/strict";
import { spawnSync, execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";

const script = fileURLToPath(new URL("./check.ps1", import.meta.url));
const sandboxScript = fileURLToPath(new URL("./test-sandbox.ps1", import.meta.url));

// 只替换外部命令，在真实 Git 临时仓库和 PowerShell 子进程验证调度与失败语义。
function fixture(t) {
  // Windows runner 的 TEMP 可能采用 8.3 短路径，统一真实路径后核对目录恢复。
  const root = realpathSync.native(mkdtempSync(join(tmpdir(), "floatpaste-check-")));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const repo = join(root, "repo");
  const bin = join(root, "bin");
  mkdirSync(join(repo, "scripts"), { recursive: true });
  mkdirSync(bin);
  copyFileSync(script, join(repo, "scripts/check.ps1"));
  writeFileSync(join(repo, ".gitignore"), ".artifacts/\n");
  writeFileSync(join(repo, "tracked.txt"), "original\n");
  writeFileSync(join(repo, "未跟踪 中文.txt"), "snapshot includes UTF-8 filenames\n");
  const git = (...args) => execFileSync("git", args, { cwd: repo, stdio: "pipe" }).toString().trim();
  git("init", "-q");
  git("add", "--", ".gitignore", "tracked.txt", "scripts/check.ps1");
  git("-c", "user.name=Check Test", "-c", "user.email=check@example.invalid", "commit", "-qm", "fixture");
  const stub = join(root, "stub.mjs");
  writeFileSync(stub, `
import { appendFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
const [program, ...args] = process.argv.slice(2);
const filter = args.indexOf('l2_headless_ui_contracts');
const ui = filter >= 0 && filter < args.indexOf('--');
const sandboxScale = args.includes('-SnapshotScale') ? args[args.indexOf('-SnapshotScale') + 1] : null;
const phase = program === 'pwsh' ? 'sandbox' : ui ? 'ui' : args[0];
appendFileSync(process.env.CHECK_CALLS, JSON.stringify({ program, args, phase,
  cwd: process.cwd(), strict: process.env.FLOATPASTE_E2E_STRICT,
  keep: process.env.FLOATPASTE_E2E_KEEP, scale: process.env.SLINT_SCALE_FACTOR ?? null,
  snapshots: process.env.FLOATPASTE_UI_SNAPSHOTS ?? null,
  snapshotDir: process.env.FLOATPASTE_UI_SNAPSHOT_DIR ?? null,
  exe: process.env.FLOATPASTE_E2E_EXE ?? null,
  allowDesktop: process.env.FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS ?? null }) + '\\n');
if (program === 'node' && process.env.CHECK_MUTATE) {
  const name = process.env.CHECK_MUTATE === 'untracked' ? 'new.txt' : 'tracked.txt';
  writeFileSync(join(process.cwd(), name), 'changed during validation');
}
if (program === 'node' && process.env.CHECK_WARNING) console.log('::warning::焦点还原未覆盖');
if (phase !== process.env.CHECK_SILENT) console.log(program + ' ' + args.join(' '));
if (ui && process.env.CHECK_SANDBOX_REPORT !== 'no-png') {
  mkdirSync(process.env.FLOATPASTE_UI_SNAPSHOT_DIR, { recursive: true });
  writeFileSync(join(process.env.FLOATPASTE_UI_SNAPSHOT_DIR, 'fixture.png'), 'fixture');
}
if (phase === 'sandbox' && process.env.CHECK_SANDBOX_REPORT !== 'no-directory') {
  const dir = sandboxScale ? join(process.env.CHECK_SANDBOX_DIR, sandboxScale) : process.env.CHECK_SANDBOX_DIR;
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, 'result.json'), JSON.stringify({
    ExitCode: 0, UnitExitCode: 0, FocusPassed: true, PickerPastePassed: true,
    SearchPastePassed: process.env.CHECK_SANDBOX_REPORT !== 'missing-pass',
    SnapshotScale: sandboxScale, SnapshotCount: 1,
  }));
  if (sandboxScale && process.env.CHECK_SANDBOX_REPORT !== 'no-png') {
    mkdirSync(join(dir, 'snapshots'));
    writeFileSync(join(dir, 'snapshots', 'fixture.png'), 'fixture');
  }
  if (process.env.CHECK_SANDBOX_REPORT !== 'no-host') {
    writeFileSync(join(dir, 'host.json'), JSON.stringify({
      Reused: true, ForegroundAtSubmit: false, KeptInBackground: process.env.CHECK_SANDBOX_REPORT !== 'interrupted',
    }));
  }
  console.log('沙盒报告目录 ' + dir);
}
if (phase === process.env.CHECK_FAIL) { console.error('fixture failure evidence'); process.exit(23); }
`);
  for (const name of ["cargo", "node", "pwsh"]) {
    writeFileSync(join(bin, `${name}.cmd`), `@"%CHECK_NODE%" "%CHECK_STUB%" ${name} %*\r\n@exit /b %errorlevel%\r\n`);
  }
  const wrapper = join(root, "wrapper.ps1");
  writeFileSync(wrapper, `
$env:PATH = "$env:CHECK_BIN;$env:PATH"
if ((Get-Command pwsh -ErrorAction Stop).Source -ne (Join-Path $env:CHECK_BIN 'pwsh.cmd')) {
    throw '夹具未能替换沙盒步骤的 pwsh。'
}
$originalEncoding = [Console]::OutputEncoding.CodePage
$scriptError = $null
try {
    & $env:CHECK_SCRIPT @args
    $code = $LASTEXITCODE
}
catch {
    # 报错经标准错误流输出时随控制台代码页编码，测试要断言的文本经文件按 UTF-8 读取。
    $scriptError = $_.Exception.Message
    Write-Error -ErrorRecord $_ -ErrorAction Continue
    $code = 1
}
@{ cwd = (Get-Location).Path; strict = $env:FLOATPASTE_E2E_STRICT; keep = $env:FLOATPASTE_E2E_KEEP;
   snapshots = $env:FLOATPASTE_UI_SNAPSHOTS; scale = $env:SLINT_SCALE_FACTOR; exe = $env:FLOATPASTE_E2E_EXE;
   snapshotDir = $env:FLOATPASTE_UI_SNAPSHOT_DIR; allowDesktop = $env:FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS; error = $scriptError;
   encoding_restored = ([Console]::OutputEncoding.CodePage -eq $originalEncoding) } |
    ConvertTo-Json | Set-Content -LiteralPath $env:CHECK_RESTORED
exit $code
`);
  const sandboxDir = join(repo, ".artifacts", "沙盒 报告");
  function run(args = [], extraEnv = {}, expectReport = true) {
    const callsPath = join(root, "calls.jsonl");
    const restoredPath = join(root, "restored.json");
    const env = {
      ...process.env, CHECK_BIN: bin, CHECK_NODE: process.execPath,
      CHECK_STUB: stub, CHECK_SCRIPT: join(repo, "scripts/check.ps1"),
      CHECK_CALLS: callsPath, CHECK_RESTORED: restoredPath,
      FLOATPASTE_E2E_STRICT: "original-strict", FLOATPASTE_E2E_KEEP: "original-keep",
      FLOATPASTE_UI_SNAPSHOTS: "original-snapshots", SLINT_SCALE_FACTOR: "2", FLOATPASTE_E2E_EXE: "old-release.exe",
      FLOATPASTE_UI_SNAPSHOT_DIR: "original-snapshot-dir",
      FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS: "1", CHECK_SANDBOX_DIR: sandboxDir, CHECK_SANDBOX_REPORT: "",
      CHECK_FAIL: "", CHECK_MUTATE: "", CHECK_WARNING: "", CHECK_SILENT: "", ...extraEnv,
    };
    const result = spawnSync("pwsh", ["-NoProfile", "-File", wrapper, ...args], {
      cwd: root, env, encoding: "utf8", timeout: 30_000, windowsHide: true,
    });
    assert.ifError(result.error);
    const checksDir = join(repo, ".artifacts/checks");
    if (!expectReport) {
      assert.equal(existsSync(checksDir), false);
      assert.equal(existsSync(callsPath), false);
      const { error } = JSON.parse(readFileSync(restoredPath, "utf8").replace(/^\uFEFF/, ""));
      return { ...result, error };
    }
    const reports = readdirSync(checksDir);
    assert.equal(reports.length, 1, result.stdout + result.stderr);
    const reportDir = join(repo, ".artifacts/checks", reports[0]);
    const report = JSON.parse(readFileSync(join(reportDir, "result.json"), "utf8").replace(/^\uFEFF/, ""));
    const calls = readFileSync(callsPath, "utf8").trim().split("\n").map(JSON.parse);
    const restored = JSON.parse(readFileSync(restoredPath, "utf8").replace(/^\uFEFF/, ""));
    const { encoding_restored, error, ...restoredEnv } = restored;
    assert.equal(encoding_restored, true);
    assert.equal(error, null);
    assert.deepEqual(restoredEnv, {
      cwd: root, strict: "original-strict", keep: "original-keep",
      snapshots: "original-snapshots", scale: "2", exe: "old-release.exe",
      snapshotDir: "original-snapshot-dir",
      allowDesktop: extraEnv.FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS ?? "1",
    });
    return { ...result, report, calls, reportDir };
  }
  return { run, repo, git, sandboxDir };
}

test("完整入口串行执行现有门槛、绑定源码并恢复调用环境", (t) => {
  const f = fixture(t);
  const { status, report, calls, reportDir } = f.run([], { CHECK_SILENT: "fmt" });
  assert.equal(status, 0);
  assert.equal(report.status, "passed");
  assert.equal(report.desktop_mode, "sandbox");
  assert.equal(report.source_changed, false);
  assert.equal(report.source_start.head, f.git("rev-parse", "HEAD"));
  assert.match(report.source_start.content_sha256, /^[A-F0-9]{64}$/);
  assert.deepEqual(report.steps.map((s) => s.name), ["scripts", "fmt", "rust-tests", "native-build", "sandbox"]);
  assert.deepEqual(report.sandbox, {
    result: join(f.sandboxDir, "result.json"), host: join(f.sandboxDir, "host.json"),
    exit_code: 0, unit_exit_code: 0, focus_passed: true, picker_paste_passed: true,
    search_paste_passed: true, reused: true, foreground_at_submit: false, kept_in_background: true,
  });
  assert.ok(report.steps.every((s) => s.status === "passed" && s.exit_code === 0));
  assert.equal(readFileSync(join(reportDir, "fmt.log"), "utf8"), "");
  assert.deepEqual(calls.map((c) => c.phase), ["--test", "fmt", "test", "build", "sandbox"]);
  assert.deepEqual(calls[2].args.slice(-4), ["--skip", "l2_headless_ui_contracts", "--skip", "app_e2e_smoke_flow"]);
  assert.deepEqual(calls[4].args, ["-NoProfile", "-File", "scripts/test-sandbox.ps1"]);
  assert.equal(calls[4].program, "pwsh");
  assert.ok(calls.every((c) => c.allowDesktop === null));
  assert.ok(calls.every((c) => c.cwd === f.repo && c.strict === "1" && c.keep === "1" && c.scale === null && c.snapshots === null && c.snapshotDir === null && c.exe === null));
  assert.ok(calls.filter((c) => ["test", "build"].includes(c.args[0])).every((c) => c.args.includes("--locked")));
});

test("失败保留原始退出码与日志，后续步骤保持未运行", (t) => {
  const { status, report, calls, reportDir } = fixture(t).run([], { CHECK_FAIL: "test" });
  assert.notEqual(status, 0);
  assert.equal(report.status, "failed");
  assert.deepEqual(report.steps.map((s) => s.status), ["passed", "passed", "failed", "not_run", "not_run"]);
  assert.equal(report.steps[2].exit_code, 23);
  assert.equal(calls.length, 3);
  assert.match(readFileSync(join(reportDir, report.steps[2].log), "utf8"), /fixture failure evidence/);
  assert.equal(report.source_changed, false);
});

test("沙盒失败保留报告和退出码，宿主不补跑桌面测试", (t) => {
  const f = fixture(t);
  const { status, report, calls } = f.run(["-UiSnapshots"], { CHECK_FAIL: "sandbox" });
  assert.notEqual(status, 0);
  assert.equal(report.status, "failed");
  assert.match(report.error, /sandbox.*退出码 23/);
  assert.equal(report.steps[4].status, "failed");
  assert.equal(report.steps[4].exit_code, 23);
  assert.ok(report.steps.slice(5).every((s) => s.status === "not_run"));
  assert.equal(report.sandbox.result, join(f.sandboxDir, "result.json"));
  assert.deepEqual(calls.map((c) => c.phase), ["--test", "fmt", "test", "build", "sandbox"]);
  assert.deepEqual(calls[2].args.slice(-4), ["--skip", "l2_headless_ui_contracts", "--skip", "app_e2e_smoke_flow"]);
  assert.ok(calls.every((c) => c.allowDesktop === null));
});

for (const [defect, error] of [
  ["no-directory", /未提供沙盒报告目录/],
  ["no-host", /沙盒报告文件不存在.*host\.json/],
  ["missing-pass", /缺少通过记录.*search_paste_passed/],
  ["interrupted", /缺少后台运行记录/],
]) {
  test(`沙盒入口退出成功但报告不完整时检查失败（${defect}）`, (t) => {
    const { status, report } = fixture(t).run(["-Scope", "Rust"], { CHECK_SANDBOX_REPORT: defect });
    assert.notEqual(status, 0);
    assert.equal(report.status, "failed");
    assert.match(report.error, error);
    assert.equal(report.steps[3].status, "failed");
    assert.equal(report.steps[3].exit_code, 0);
  });
}

test("-NoSandbox 仅为完整 Rust 测试步骤放行当前会话", (t) => {
  const { status, report, calls } = fixture(t).run(["-NoSandbox"], { FLOATPASTE_ALLOW_HOST_DESKTOP_TESTS: "original-opt-in" });
  assert.equal(status, 0);
  assert.equal(report.desktop_mode, "host");
  assert.equal(report.sandbox, null);
  assert.deepEqual(report.steps.map((s) => s.name), ["scripts", "fmt", "rust-tests", "native-build"]);
  assert.deepEqual(calls.map((c) => c.phase), ["--test", "fmt", "test", "build"]);
  assert.deepEqual(calls.map((c) => c.allowDesktop), [null, null, "1", null]);
  assert.deepEqual(calls[2].args, ["test", "--locked", "-p", "floatpaste-core", "-p", "floatpaste-native", "--", "--nocapture"]);
});

test("-NoDesktop 保留非桌面门槛并记录跳过的覆盖", (t) => {
  const { status, report, calls } = fixture(t).run(["-Scope", "Rust", "-NoDesktop"]);
  assert.equal(status, 0);
  assert.equal(report.desktop_mode, "none");
  assert.equal(report.sandbox, null);
  assert.match(report.coverage_notes[0], /跳过 L2 和 L3/);
  assert.deepEqual(calls.map((c) => c.phase), ["fmt", "test", "build"]);
  assert.deepEqual(calls[1].args.slice(-4), ["--skip", "l2_headless_ui_contracts", "--skip", "app_e2e_smoke_flow"]);
  assert.ok(calls.every((c) => c.allowDesktop === null));
});

test("-NoDesktop 拒绝同时请求桌面测试", (t) => {
  const { status, error } = fixture(t).run(["-NoDesktop", "-UiSnapshots"], {}, false);
  assert.notEqual(status, 0);
  assert.match(error, /-NoDesktop 不能与/);
});

test("-ReuseOnly 透传给沙盒入口", (t) => {
  const { status, calls } = fixture(t).run(["-Scope", "Rust", "-ReuseOnly"]);
  assert.equal(status, 0);
  assert.deepEqual(calls[3].args, ["-NoProfile", "-File", "scripts/test-sandbox.ps1", "-ReuseOnly"]);
});

test("-NoSandbox 和 -ReuseOnly 不能同时使用", (t) => {
  const { status, error } = fixture(t).run(["-NoSandbox", "-ReuseOnly"], {}, false);
  assert.notEqual(status, 0);
  assert.equal(error, "-NoSandbox 与 -ReuseOnly 不能同时使用。");
});

for (const mutation of ["tracked", "untracked"]) {
  test(`执行期间${mutation === "tracked" ? "已有" : "新增未跟踪"}源码变化不得计为通过`, (t) => {
    const { status, report } = fixture(t).run(["-Scope", "Scripts"], { CHECK_MUTATE: mutation });
    assert.notEqual(status, 0);
    assert.equal(report.status, "failed");
    assert.equal(report.source_changed, true);
    assert.notEqual(report.source_start.content_sha256, report.source_end.content_sha256);
    assert.match(report.error, /源码状态发生变化/);
    assert.equal(report.steps[0].status, "passed");
  });
}

test("默认截图三档经沙盒执行，宿主从未获准使用桌面", (t) => {
  const { status, report, calls } = fixture(t).run(["-Scope", "Rust", "-UiSnapshots"]);
  assert.equal(status, 0);
  assert.equal(report.scope, "Rust");
  assert.equal(report.ui_snapshots, true);
  assert.deepEqual(report.steps.map((s) => s.name), ["fmt", "rust-tests", "native-build", "sandbox", "ui-1", "ui-1.25", "ui-1.5"]);
  assert.deepEqual(calls.slice(4).map((c) => c.args.slice(-2)), [["-SnapshotScale", "1"], ["-SnapshotScale", "1.25"], ["-SnapshotScale", "1.5"]]);
  assert.ok(calls.slice(4).every((c) => c.program === "pwsh"));
  assert.ok(calls.every((c) => c.allowDesktop === null && c.snapshots === null));
  assert.deepEqual(Object.values(report.snapshots).map((entry) => entry.count), [1, 1, 1]);
});

test("无沙盒截图仅在显式放行的会话执行，产物按缩放档留存", (t) => {
  const { status, report, calls } = fixture(t).run(["-Scope", "Scripts", "-NoSandbox", "-UiSnapshots"]);
  assert.equal(status, 0);
  const ui = calls.filter((c) => c.phase === "ui");
  assert.deepEqual(ui.map((c) => c.scale), ["1", "1.25", "1.5"]);
  assert.ok(ui.every((c) => c.snapshots === "1" && c.allowDesktop === "1" && c.args.includes("--locked")));
  assert.deepEqual(ui.map((c) => c.snapshotDir), Object.values(report.snapshots).map((entry) => entry.directory));
});

test("沙盒只返回截图成功记录但文件缺失时拒绝通过", (t) => {
  const { status, report } = fixture(t).run(["-Scope", "Scripts", "-UiSnapshots"], { CHECK_SANDBOX_REPORT: "no-png" });
  assert.notEqual(status, 0);
  assert.match(report.error, /snapshots|截图/);
  assert.deepEqual(report.steps.map((s) => s.status), ["passed", "failed", "not_run", "not_run"]);
});

test("脚本范围不冒充完整验收，焦点覆盖缺失进入报告", (t) => {
  const { status, report, calls } = fixture(t).run(["-Scope", "Scripts"], { CHECK_WARNING: "1" });
  assert.equal(status, 0);
  assert.equal(report.scope, "Scripts");
  assert.equal(report.steps.length, 1);
  assert.equal(report.sandbox, null);
  assert.equal(calls[0].program, "node");
  assert.deepEqual(report.coverage_notes, ["[scripts] ::warning::焦点还原未覆盖"]);
});

for (const [state, message] of [
  ["missing-feature", /Windows Sandbox 不可用/],
  ["closed", /没有正在运行的 FloatPaste 测试沙盒/],
  ["foreign", /已有其他 Windows Sandbox/],
  ["stale", /测试运行器未就绪或版本已变化/],
]) {
  test(`默认沙盒入口在 ${state} 时停在提交前`, (t) => {
    const root = mkdtempSync(join(tmpdir(), "floatpaste-sandbox-check-"));
    t.after(() => rmSync(root, { recursive: true, force: true }));
    mkdirSync(join(root, "scripts"));
    copyFileSync(sandboxScript, join(root, "scripts/test-sandbox.ps1"));
    writeFileSync(join(root, "scripts/test-sandbox-guest.ps1"), "fixture");
    const wrapper = join(root, "test.ps1");
    mkdirSync(join(root, "caller-job"));
    writeFileSync(join(root, "caller-job/keep.txt"), "caller-owned");
    writeFileSync(wrapper, `
$job = Join-Path $PSScriptRoot 'caller-job'
function Test-Path($LiteralPath, $PathType) {
    if ($LiteralPath -like '*System32\\WindowsSandbox.exe') { return $env:CHECK_SANDBOX_STATE -ne 'missing-feature' }
    Microsoft.PowerShell.Management\\Test-Path @PSBoundParameters
}
function Get-CimInstance($ClassName, $Filter) {
    if ($env:CHECK_SANDBOX_STATE -eq 'foreign') { return @{ CommandLine = 'WindowsSandbox.exe "C:\\another.wsb"' } }
    if ($env:CHECK_SANDBOX_STATE -eq 'stale') {
        return @{ CommandLine = 'WindowsSandbox.exe "' + (Join-Path $PSScriptRoot '.artifacts/sandbox-channel/FloatPaste-E2E.wsb').Replace('/', '\\') + '"' }
    }
}
function Start-Process { throw 'unexpected launch' }
try { & (Join-Path $PSScriptRoot 'scripts/test-sandbox.ps1'); exit 0 }
catch { [IO.File]::WriteAllText((Join-Path $PSScriptRoot 'error.txt'), $_.Exception.Message); exit 1 }
`);
    const result = spawnSync("pwsh", ["-NoProfile", "-File", wrapper], {
      env: { ...process.env, CHECK_SANDBOX_STATE: state }, encoding: "utf8", timeout: 30_000, windowsHide: true,
    });
    assert.ifError(result.error);
    assert.equal(result.status, 1, result.stdout + result.stderr);
    assert.match(readFileSync(join(root, "error.txt"), "utf8"), message);
    assert.equal(existsSync(join(root, ".artifacts/sandbox-channel/input/request-v3.txt")), false);
    assert.equal(readFileSync(join(root, "caller-job/keep.txt"), "utf8"), "caller-owned");
  });
}
