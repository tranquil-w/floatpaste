// 从已完成的沙盒报告提取可归档的指标，只比较同构建、同场景数据。
import { readFileSync, writeFileSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

function requireValid(condition, message) {
  if (!condition) throw new Error(message);
}

function records(log, prefix) {
  return log.split(/\r?\n/).filter(line => line.startsWith(prefix + " "))
    .map(line => Object.fromEntries(line.split(/\s+/).slice(1).map(field => field.split("="))));
}

function number(value, label, signed = false) {
  requireValid(/^-?\d+(\.\d+)?$/.test(value) && Number.isFinite(+value) && (signed || +value >= 0), "指标无效 " + label);
  return Number(value);
}

export function collect(dir) {
  const read = name => readFileSync(join(dir, name), "utf8").replace(/^\uFEFF/, "");
  const host = JSON.parse(read("host.json"));
  const run = JSON.parse(read("result.json"));
  requireValid(typeof host.Release === "boolean" && !host.Error && !host.DesktopInterruption &&
    run.ExitCode === 0 && run.UnitExitCode === 0 && !run.Error && !run.SnapshotScale &&
    run.FocusPassed && run.PickerPastePassed && run.SearchPastePassed, "需要完整通过的沙盒测试报告");
  const metrics = {};
  const add = (key, value, n, signed = false) => {
    requireValid(!Object.hasOwn(metrics, key), "重复指标 " + key);
    const count = number(n, key);
    requireValid(Number.isInteger(count) && count > 0, "样本数无效 " + key);
    metrics[key] = { value: number(value, key, signed), n: count };
  };
  const resources = records(read("stderr.log"), "resource_benchmark").filter(row => row.scenario === "search-cycle");
  requireValid(resources.length === 1, "缺少唯一的搜索资源样本");
  const row = resources[0];
  requireValid(row.n === "10", "资源测量轮数不一致");
  for (const key of ["private_kib", "growth_kib", "handles", "gdi", "user", "idle_cpu_pct"]) {
    add("resource/" + key, row[key], row.n, !["private_kib","idle_cpu_pct"].includes(key));
  }
  if (run.SearchBenchmarkExitCode != null) {
    const log = read("search-benchmark.log");
    requireValid(run.SearchBenchmarkExitCode === 0 && /^search_benchmark complete\r?$/m.test(log), "搜索基准未完成");
    for (const sample of records(log, "search_benchmark")) {
      if (sample.case) add("search/" + sample.rows + "/" + sample.case, sample.p95_ms, sample.n);
      if (sample.overlapping_launches != null) add("overlap/" + sample.rows, sample.overlapping_launches, 1);
    }
    for (const rows of [1000, 10000]) {
      for (const name of ["recent","keyword-broad","favorite-links","keyword-deep-page","keyword-paced-200ms"]) {
        requireValid(metrics["search/" + rows + "/" + name]?.n === 21, "搜索样本不完整 " + rows + "/" + name);
      }
      requireValid(metrics["overlap/" + rows], "缺少重叠查询数");
    }
  }
  if (run.LatencyBenchmarkExitCode != null) {
    const log = read("latency-benchmark.log");
    requireValid(run.LatencyBenchmarkExitCode === 0 && /^latency_benchmark complete\r?$/m.test(log), "交互基准未完成");
    for (const sample of records(log, "latency_benchmark")) {
      if (sample.n != null) add("latency/" + sample.scenario, sample.p95_ms, sample.n);
    }
    for (const name of [
      "picker-summon", "search-summon", "picker-paste-enter", "search-paste",
      "picker-paste-double-click", "search-paste-double-click", "search-first-page-10k",
      "search-close-10k", "search-deep-page-10k", "search-close-after-deep-page-10k",
      "search-deep-page-idle-10k", "search-close-idle-after-deep-page-10k", "frame-read"
    ]) {
      requireValid(metrics["latency/" + name], "缺少交互样本 " + name);
    }
  }
  return { version: 1, build: host.Release ? "release" : "debug", metrics };
}

// 差值须同时超过比例和绝对余量，避免低耗时场景的小幅波动放大。
const margins = { private_kib: 8192, growth_kib: 8192, handles: 8, gdi: 4, user: 4, idle_cpu_pct: 2 };
export function compare(base, current) {
  requireValid(base.version === current.version && base.build === current.build, "构建或报告版本不一致");
  const keys = Object.keys(current.metrics);
  requireValid(keys.length > 0 && Object.keys(base.metrics).length === keys.length, "指标集合不一致");
  return keys.map(key => {
    const before = base.metrics[key];
    const after = current.metrics[key];
    requireValid(Number.isFinite(before?.value) && Number.isInteger(before.n) && before.n > 0, "基线缺失或无效 " + key);
    // 深分页轮数、帧探测次数由实际加载进度决定。
    if (!/^latency\/(frame-read|search-deep-page)/.test(key)) {
      requireValid(before.n === after.n, "样本数不一致 " + key);
    }
    const [type, name] = key.split("/");
    const floor = type === "resource" ? margins[name] : type === "overlap" ? 0 : 5;
    const limit = +(before.value + Math.max(floor, Math.abs(before.value) * 0.3)).toFixed(3);
    return { key, baseline: before.value, current: after.value, limit, regression: after.value > limit };
  });
}

// 三轮独立报告逐指标取中位数，避免单次调度尖峰决定长期基线。
export function aggregate(dirs) {
  const reports = dirs.map(dir => basename(resolve(dir)));
  requireValid([1, 3].includes(reports.length) && new Set(reports).size === reports.length,
    "请指定一份或三份不同的报告");
  const runs = dirs.map(collect);
  const first = runs[0];
  for (const run of runs.slice(1)) compare(first, run);
  const metrics = {};
  for (const key of Object.keys(first.metrics)) {
    const ordered = runs.map(run => run.metrics[key]).sort((a, b) => a.value - b.value);
    metrics[key] = ordered[Math.floor(ordered.length / 2)];
  }
  return { ...first, reports, metrics };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    const dirs = process.argv.slice(2);
    const [action, path] = dirs.splice(-2);
    requireValid(path && ["--save","--compare"].includes(action),
      "用法 node scripts/performance.mjs <沙盒报告目录> [目录2 目录3] --save|--compare <基线.json>");
    const current = aggregate(dirs);
    if (action === "--save") {
      writeFileSync(path, JSON.stringify(current, null, 2) + "\n", { flag: "wx" });
    } else {
      const rows = compare(JSON.parse(readFileSync(path, "utf8")), current);
      console.table(rows);
      if (rows.some(row => row.regression)) process.exitCode = 1;
    }
  } catch (error) {
    console.error(error.message);
    process.exitCode = 2;
  }
}
