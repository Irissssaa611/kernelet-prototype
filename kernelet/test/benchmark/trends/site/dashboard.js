// SPDX-License-Identifier: MPL-2.0
import {
  $,
  systems,
  suiteNames,
  fmt,
  symbol,
  read,
  relativeScore,
  ratio,
} from "./shared.js?v=storage-labels";
const query = new URLSearchParams(location.search);
const visible = new Set(
  systems
    .map((s) => s[0])
    .filter(
      (key) =>
        !query.has("systems") || query.get("systems").split(",").includes(key),
    ),
);
let history,
  catalog,
  series,
  selectedRun,
  windowEnd,
  selectedSystem =
    systems.find(([key]) => key === query.get("system"))?.[0] || "kernelet",
  points = [];
let windowSize = [7, 14, 21, 28].includes(+query.get("window"))
  ? +query.get("window")
  : 14;
let generation = 0;
const date = (r) =>
  new Date(r.time).toLocaleDateString("en-US", {
    month: "short",
    day: "numeric",
    timeZone: "UTC",
  });
const current = () => history[selectedRun];
const definition = () => catalog[$("work").value].metrics[$("metric").value];
const isMean = () => suiteNames.has($("work").value);
const displayValue = (point) =>
  point.value == null
    ? "N/A"
    : fmt(point.value) + (isMean() ? "×" : " " + point.unit);
const start = () => Math.max(0, windowEnd - windowSize + 1);
function record(i, key) {
  if (isMean()) {
    const suite = history[i].suites[$("work").value];
    if (!suite) return { reason: "Suite was outside this run’s inventory." };
    if (!suite.participants.includes(key))
      return { status: "unsupported", reason: "This system does not participate in this suite." };
    if (!suite.shared) return { reason: "No shared metrics in this suite." };
    return {
      value: suite.scores[key],
      unit: "×",
      output:
        "Geometric mean relative to the Linux VM (1.00×). Each workload has equal weight.",
    };
  }
  const result = series?.[$("metric").value]?.[history[i].id]?.[key];
  if (!result) return { reason: "Metric was outside this run’s inventory." };
  if (result.unit !== definition().unit)
    return { reason: "Metric unit changed." };
  return result;
}
function keepSelection() {
  const params = new URLSearchParams({
    workload: $("work").value,
    metric: $("metric").value,
    window: windowSize,
    run: current().id,
    systems: [...visible].join(","),
    system: selectedSystem,
  });
  $("summaryLink").href = "../?run=" + encodeURIComponent(current().id);
  window.history.replaceState(null, "", "?" + params);
}
function notice(message) {
  $("notice").textContent = message;
  $("notice").hidden = false;
  $("dashboard").hidden = true;
}
async function loadWorkload(preferred) {
  const request = ++generation;
  const job = catalog[$("work").value];
  const keys = Object.keys(job.metrics).sort();
  $("metric").replaceChildren(
    ...keys.map(
      (k) =>
        new Option(
          isMean() ? "Geometric mean vs. Linux" : job.metrics[k].title,
          k,
        ),
    ),
  );
  if (keys.includes(preferred)) $("metric").value = preferred;
  series = null;
  render();
  if (isMean()) return;
  try {
    const data = await read("../workloads/" + job.file);
    if (request !== generation) return;
    series = data;
    if (!keys.includes(preferred) && !data[$("metric").value]?.[current().id]) {
      const available = keys.find((key) => data[key]?.[current().id]);
      if (available) $("metric").value = available;
    }
    render();
  } catch (e) {
    if (request === generation) notice(e.message);
  }
}
function render() {
  const r = current(),
    definitionNow = definition();
  $("direction").textContent = definitionNow.higher
    ? "↑ Higher is better"
    : "↓ Lower is better";
  $("chartTitle").textContent = definitionNow.title;
  $("branch").textContent = r.branch + " · " + (r.arch || "x86_64");
  $("runDate").textContent =
    date(r) + ", " + r.time.slice(0, 4) + " · " + r.time.slice(11, 19);
  const repo = "https://github.com/" + r.repository;
  $("commit").textContent = r.sha.slice(0, 7) + " ↗";
  $("commit").href = repo + "/commit/" + r.sha;
  $("action").textContent = "#" + r.id + " ↗";
  $("action").href = repo + "/actions/runs/" + r.id + "/attempts/" + r.attempt;
  $("machine").textContent = r.boot ? r.boot.slice(0, 12) : "Unknown";
  $("machine").title = r.kernel || "";
  const suite = r.suites[$("work").value];
  $("coverage").textContent = isMean()
    ? suite
      ? `${suite.workloadCount} workloads · ${suite.shared} / ${suite.metricCount} metrics`
      : "No results for this suite"
    : r.measured + " / " + r.expected + " metric values";
  $("trigger").textContent =
    { schedule: "Nightly", workflow_dispatch: "Manual" }[r.trigger] ||
    r.trigger;
  $("record").href = "../runs/" + encodeURIComponent(r.id) + ".json";
  $("tableDate").textContent = date(r) + " · " + r.sha.slice(0, 7);
  $("rows").replaceChildren();
  const linux = record(selectedRun, "linux");
  systems.forEach(([key, label], i) => {
    const point = key === "linux" ? linux : record(selectedRun, key);
    const row = $("rows").insertRow();
    if (key === selectedSystem) {
      row.className = "activeRow";
      $("rawTitle").textContent =
        label + (isMean() ? " score" : " measurement");
      $("samples").textContent = displayValue(point);
      const config = point.settings;
      $("profile").textContent = config
        ? [
            r.cpu,
            config.host_cpus && "host CPUs " + config.host_cpus.join(", "),
            point.runtime,
            config.vcpus + " vCPU",
            config.memory_mib + " MiB",
            config.disk_backend || config.ext2,
            config.outer_vcpus &&
              "outer VM: " +
                config.outer_vcpus +
                " vCPU / " +
                config.outer_memory_mib +
                " MiB",
          ]
            .filter(Boolean)
            .join(" · ")
        : "";
      $("reason").textContent =
        isMean() || series ? point.reason || point.output || "" : "Loading…";
    }
    const btn = document.createElement("button");
    btn.className = "system rowpick";
    btn.append(symbol(i), label);
    btn.onclick = () => {
      selectedSystem = key;
      render();
    };
    row.insertCell().append(btn);
    const [value, score, status] = Array.from({ length: 3 }, () => {
      const cell = row.insertCell();
      cell.className = "num";
      return cell;
    });
    value.textContent = isMean() ? "—" : displayValue(point);
    const relative = isMean()
      ? point.value
      : relativeScore(point.value, linux.value, definitionNow.higher);
    score.textContent = ratio(relative);
    if (relative != null && relative !== 1)
      score.classList.add(relative > 1 ? "faster" : "slower");
    status.textContent =
      point.value != null
        ? isMean()
          ? "Geometric mean"
          : "Measured"
        : point.status || "Unavailable";
    if (point.reason) status.title = point.reason;
  });
  document
    .querySelectorAll("[data-days]")
    .forEach((b) =>
      b.setAttribute("aria-pressed", +b.dataset.days === windowSize),
    );
  draw();
  keepSelection();
}
function marker(ctx, shape, x, y, radius) {
  ctx.beginPath();
  if (shape === 0) ctx.arc(x, y, radius, 0, Math.PI * 2);
  if (shape === 1) ctx.rect(x - radius, y - radius, radius * 2, radius * 2);
  if (shape >= 2) {
    const sides = shape === 2 ? 4 : 3;
    for (let i = 0; i < sides; i++) {
      const angle = (i * 2 * Math.PI) / sides - Math.PI / 2;
      const px = x + radius * 1.3 * Math.cos(angle),
        py = y + radius * 1.3 * Math.sin(angle);
      if (i === 0) ctx.moveTo(px, py);
      else ctx.lineTo(px, py);
    }
    ctx.closePath();
  }
  ctx.fill();
}
function draw() {
  const canvas = $("chart"),
    w = canvas.clientWidth,
    h = canvas.clientHeight;
  if (!w || !history?.length || !$("metric").value) return;
  const ratio = window.devicePixelRatio || 1;
  canvas.width = w * ratio;
  canvas.height = h * ratio;
  const ctx = canvas.getContext("2d");
  ctx.scale(ratio, ratio);
  const left = 60,
    right = w - 24,
    top = 28,
    bottom = h - 29,
    offset = start(),
    last = windowEnd;
  const x = (i) =>
    last === offset
      ? (left + right) / 2
      : left + ((right - left) * (i - offset)) / (last - offset);
  points = [];
  for (let i = offset; i <= last; i++)
    for (const [key] of systems) {
      const p = record(i, key);
      if (visible.has(key) && p.value != null)
        points.push({ i, key, value: p.value, x: x(i) });
    }
  ctx.font = "11px monospace";
  ctx.fillStyle = "#536b70";
  if (!points.length) {
    ctx.textAlign = "center";
    ctx.fillText(
      !visible.size
        ? "Select a system above to show its trend"
        : isMean() || series
          ? "No comparable measurements"
          : "Loading…",
      w / 2,
      h / 2,
    );
    return;
  }
  const max = Math.max(...points.map((p) => p.value), 0.000001);
  const target = max / (isMean() ? 5 : 4);
  const magnitude = 10 ** Math.floor(Math.log10(target));
  const step =
    [1, 2, 2.5, 5, 10].find((n) => n * magnitude >= target) * magnitude;
  const ticks = isMean() ? Math.ceil(max / step) : 4;
  const y = (v) => bottom - ((bottom - top) * v) / (ticks * step);
  if (!isMean()) ctx.fillText(definition().unit, 4, 13);
  for (let j = 0; j <= ticks; j++) {
    ctx.strokeStyle = "#dde6e2";
    ctx.beginPath();
    ctx.moveTo(left, y(j * step));
    ctx.lineTo(right, y(j * step));
    ctx.stroke();
    ctx.fillText(fmt(step * j) + (isMean() ? "×" : ""), 4, y(j * step) + 4);
  }
  ctx.fillStyle = "#eaf4ef";
  ctx.fillRect(x(selectedRun) - 4, top, 8, bottom - top);
  const labels = Math.min(w < 450 ? 3 : 6, last - offset + 1);
  ctx.textAlign = "center";
  ctx.fillStyle = "#536b70";
  for (let j = 0; j < labels; j++) {
    const i =
      offset + Math.round((j * (last - offset)) / Math.max(1, labels - 1));
    const sameDay =
      history[offset].time.slice(0, 10) === history[last].time.slice(0, 10);
    ctx.fillText(
      sameDay ? history[i].time.slice(11, 19) : date(history[i]),
      x(i),
      h - 7,
    );
  }
  systems.forEach(([key, , color], shape) => {
    if (!visible.has(key)) return;
    ctx.fillStyle = color;
    ctx.strokeStyle = color;
    ctx.lineWidth = shape === 0 ? 2.8 : 1.8;
    const measurements = points.filter((point) => point.key === key);
    ctx.beginPath();
    measurements.forEach((point, index) => {
      point.y = y(point.value);
      if (index === 0) ctx.moveTo(point.x, point.y);
      else ctx.lineTo(point.x, point.y);
    });
    ctx.stroke();
    for (const p of measurements)
      marker(ctx, shape, p.x, p.y, p.i === selectedRun ? 4.5 : 2.8);
  });
}
systems.forEach(([key, name], i) => {
  const label = document.createElement("label"),
    box = document.createElement("input");
  box.type = "checkbox";
  box.checked = visible.has(key);
  box.setAttribute("aria-controls", "chart");
  box.onchange = () => {
    if (box.checked) visible.add(key);
    else visible.delete(key);
    draw();
    keepSelection();
  };
  label.append(box, symbol(i), name);
  $("legend").append(label);
});
document.querySelectorAll("[data-days]").forEach(
  (b) =>
    (b.onclick = () => {
      const oldStart = start();
      windowSize = +b.dataset.days;
      if (windowEnd < history.length - 1)
        windowEnd = Math.min(
          history.length - 1,
          Math.max(selectedRun, oldStart + windowSize - 1),
        );
      selectedRun = Math.max(start(), selectedRun);
      render();
    }),
);
$("chart").onkeydown = (e) => {
  if (!["ArrowLeft", "ArrowRight"].includes(e.key)) return;
  e.preventDefault();
  selectedRun = Math.max(
    start(),
    Math.min(windowEnd, selectedRun + (e.key === "ArrowRight" ? 1 : -1)),
  );
  render();
};
$("chart").onclick = (e) => {
  const first = start(),
    last = windowEnd;
  selectedRun = Math.max(
    first,
    Math.min(
      last,
      first +
        Math.round(
          ((e.offsetX - 60) / ($("chart").clientWidth - 84)) * (last - first),
        ),
    ),
  );
  const near = points
    .filter((p) => p.i === selectedRun)
    .sort((a, b) => Math.abs(a.y - e.offsetY) - Math.abs(b.y - e.offsetY))[0];
  if (near && Math.abs(near.y - e.offsetY) < 18) selectedSystem = near.key;
  render();
};
$("metric").onchange = render;
$("work").onchange = () => loadWorkload();
new ResizeObserver(draw).observe($("chart"));
try {
  const index = await read("../index.json?v=storage-labels");
  history = index.runs;
  catalog = index.workloads;
  const names = Object.keys(catalog).sort();
  for (const [key, label] of [...suiteNames].reverse()) {
    if (!history.some((r) => r.suites[key])) continue;
    catalog[key] = {
      metrics: {
        geomean: { title: label + " geometric mean", unit: "×", higher: true },
      },
    };
    names.unshift(key);
  }
  if (!history.length || !names.length)
    notice("No benchmark runs have been published yet.");
  else {
    $("work").replaceChildren(
      ...names.map(
        (name) =>
          new Option(suiteNames.has(name) ? suiteNames.get(name) + " · Overall" : name, name),
      ),
    );
    const preferred = query.get("workload") || names[0];
    if (names.includes(preferred)) $("work").value = preferred;
    selectedRun = history.findIndex((r) => r.id === query.get("run"));
    windowEnd = history.length - 1;
    if (selectedRun < 0) selectedRun = windowEnd;
    if (selectedRun < start())
      windowEnd = Math.min(windowEnd, selectedRun + windowSize - 1);
    $("notice").hidden = true;
    $("dashboard").hidden = false;
    await loadWorkload(query.get("metric"));
  }
} catch (e) {
  notice(e.message);
}
