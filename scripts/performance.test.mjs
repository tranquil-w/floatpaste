import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { aggregate, collect, compare } from "./performance.mjs";

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), "floatpaste-perf-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const put = (name, data) => writeFileSync(join(dir, name), typeof data === "string" ? data : JSON.stringify(data));
  put("host.json", { Release: false });
  put("result.json", { ExitCode: 0, UnitExitCode: 0, FocusPassed: true, PickerPastePassed: true, SearchPastePassed: true });
  put("stderr.log", "resource_benchmark scenario=search-cycle n=10 private_kib=54321 growth_kib=-1024 handles=2 gdi=1 user=0 idle_cpu_pct=0.75\r\n");
  return { dir, put };
}

test("资源基线保留负增长，按独立单位判断回归", t => {
  const { dir } = fixture(t);
  const base = collect(dir);
  const current = collect(dir);
  assert.equal(base.metrics["resource/growth_kib"].value, -1024);
  current.metrics["resource/gdi"].value += 5;
  current.metrics["resource/private_kib"].value += 9000;
  assert.deepEqual(compare(base, current).filter(r => r.regression).map(r => r.key), ["resource/gdi"]);
});

test("中断、残缺或不可比较的报告不能通过", t => {
  const { dir, put } = fixture(t);
  const base = collect(dir);
  assert.throws(() => compare({ ...base, build: "release" }, base), /构建/);
  assert.throws(() => compare({ ...base, metrics: {} }, base), /指标集合/);
  const bad = collect(dir);
  bad.metrics["resource/user"].n++;
  assert.throws(() => compare(base, bad), /样本数/);
  put("stderr.log", "");
  assert.throws(() => collect(dir), /资源样本/);
  put("host.json", { Release: false, DesktopInterruption: "interrupted" });
  assert.throws(() => collect(dir), /完整通过/);
});

test("搜索基准要求全部场景，只有同时超过比例和绝对余量才报告回归", t => {
  const { dir, put } = fixture(t);
  put("result.json", { ExitCode: 0, UnitExitCode: 0, FocusPassed: true, PickerPastePassed: true, SearchPastePassed: true, SearchBenchmarkExitCode: 0 });
  let log = "";
  for (const rows of [1000, 10000]) {
    for (const name of ["recent","keyword-broad","favorite-links","keyword-deep-page","keyword-paced-200ms"]) {
      log += "search_benchmark rows=" + rows + " case=" + name + " n=21 p95_ms=20.00\r\n";
    }
    log += "search_benchmark rows=" + rows + " overlapping_launches=0\r\n";
  }
  const complete = log + "search_benchmark complete\r\n";
  put("search-benchmark.log", log);
  assert.throws(() => collect(dir), /未完成/);
  put("search-benchmark.log", complete.replace("n=21", "n=20"));
  assert.throws(() => collect(dir), /不完整/);
  put("search-benchmark.log", complete);
  const base = collect(dir);
  put("search-benchmark.log", complete.replace("20.00", "26.00"));
  assert.ok(compare(base, collect(dir)).every(row => !row.regression));
  put("search-benchmark.log", complete.replace("20.00", "26.01"));
  assert.equal(compare(base, collect(dir)).find(row => row.regression).key, "search/1000/recent");
});

test("交互计时忽略逐次记录，深分页接受实际轮数，拒绝缺项", t => {
  const { dir, put } = fixture(t);
  put("result.json", { ExitCode: 0, UnitExitCode: 0, FocusPassed: true, PickerPastePassed: true, SearchPastePassed: true, LatencyBenchmarkExitCode: 0 });
  const names = [
    "picker-summon", "search-summon", "picker-paste-enter", "search-paste",
    "picker-paste-double-click", "search-paste-double-click", "search-first-page-10k",
    "search-close-10k", "search-deep-page-10k", "search-close-after-deep-page-10k",
    "search-deep-page-idle-10k", "search-close-idle-after-deep-page-10k", "frame-read"
  ];
  const log = "latency_benchmark scenario=picker-summon sample=0 ms=45.00\n" +
    names.map(name => "latency_benchmark scenario=" + name + " n=12 p95_ms=40.00\n").join("") +
    "latency_benchmark complete\n";
  put("latency-benchmark.log", log);
  const base = collect(dir);
  put("latency-benchmark.log", log.replace("deep-page-10k n=12", "deep-page-10k n=154"));
  assert.ok(compare(base, collect(dir)).every(row => !row.regression));
  put("latency-benchmark.log", log.replace("scenario=frame-read", "scenario=other"));
  assert.throws(() => collect(dir), /缺少交互样本/);
});

test("三轮逐项取中位数，保留报告来源，拒绝重复与混合构建", t => {
  const a = fixture(t), b = fixture(t), c = fixture(t);
  const dirs = [a.dir, b.dir, c.dir];
  b.put("stderr.log", "resource_benchmark scenario=search-cycle n=10 private_kib=60000 growth_kib=0 handles=1 gdi=0 user=-1 idle_cpu_pct=0");
  c.put("stderr.log", "resource_benchmark scenario=search-cycle n=10 private_kib=90000 growth_kib=8000 handles=8 gdi=2 user=-2 idle_cpu_pct=1");
  const summary = aggregate(dirs);
  assert.equal(summary.reports.length, 3);
  assert.equal(summary.metrics["resource/private_kib"].value, 60000);
  assert.equal(summary.metrics["resource/handles"].value, 2);
  assert.equal(summary.metrics["resource/user"].value, -1);
  assert.throws(() => aggregate([a.dir, b.dir, a.dir]), /不同的报告/);
  b.put("host.json", { Release: true });
  assert.throws(() => aggregate(dirs), /构建/);
});
