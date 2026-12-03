// SPDX-License-Identifier: MPL-2.0
import { $, systems, fmt, symbol, read } from "./shared.js";

const suiteNames = new Map([
  ["lmbench", "LMbench"],
  ["sysbench", "Sysbench"],
  ["hackbench", "Hackbench"],
  ["schbench", "Schbench"],
  ["sqlite", "SQLite"],
  ["boot", "Boot"],
]);
const historical = systems.filter(([key]) => key !== "pvm");
const pvm = systems.findIndex(([key]) => key === "pvm");
const kernelet = systems.findIndex(([key]) => key === "kernelet");
const linux = systems.findIndex(([key]) => key === "linux");
const labels = systems.map(([key, label]) =>
  key === "asterinas" ? "Asterinas" : label,
);
const visible = new Set(systems.map(([key]) => key));
let run,
  rows = [],
  suites = new Map();

function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (className) node.className = className;
  return node;
}
function link(label, href) {
  const node = element("a", label);
  node.href = href;
  return node;
}
function ratio(value) {
  if (value == null) return "N/A";
  return (
    (value < 0.01 || value >= 1000 ? value.toPrecision(2) : value.toFixed(2)) +
    "×"
  );
}

function relativeScore(value, baseline, higher) {
  if (!(baseline > 0 && value > 0)) return null;
  const score = higher ? value / baseline : baseline / value;
  return score > 0 && Number.isFinite(score) ? score : null;
}

function metricRows(record) {
  const result = [];
  for (const [workload, job] of Object.entries(record.workloads).sort(
    ([a], [b]) => a.localeCompare(b),
  )) {
    const group = workload.split("/")[0];
    for (const [metric, definition] of Object.entries(job.metrics)) {
      const samples = systems.map(([system]) => {
        const outcome = job.systems[system];
        const point = outcome?.metrics?.[metric];
        const valid =
          ["ok", "partial"].includes(outcome?.status) &&
          Number.isFinite(point?.value);
        return {
          value: valid ? point.value : null,
          reason: valid
            ? ""
            : point?.reason ||
              outcome?.reason ||
              (system === "pvm" &&
                !record.systems?.includes("pvm") &&
                "PVM was outside this run’s inventory.") ||
              record.interruption ||
              "Measurement did not complete.",
        };
      });
      const scores = samples.map(({ value }) =>
        relativeScore(value, samples[linux].value, definition.higher),
      );
      result.push({
        workload,
        group,
        metric,
        definition,
        samples,
        scores,
        shared: historical.every((_, i) => scores[i] != null),
        pair: relativeScore(
          samples[kernelet].value,
          samples[pvm].value,
          definition.higher,
        ),
      });
    }
  }
  return result;
}
function geometricMean(values) {
  if (!values.length) return null;
  return Math.exp(
    values.reduce((sum, v) => sum + Math.log(v), 0) / values.length,
  );
}
function groupWorkloads(metrics) {
  const workloads = new Map();
  for (const row of metrics) {
    if (!workloads.has(row.workload)) workloads.set(row.workload, []);
    workloads.get(row.workload).push(row);
  }
  return workloads;
}
function aggregate(metrics) {
  const shared = metrics.filter((row) => row.shared);
  const workloads = groupWorkloads(shared);
  const scores = historical.map((_, i) =>
    geometricMean(
      Array.from(workloads.values(), (group) =>
        geometricMean(group.map((row) => row.scores[i])),
      ),
    ),
  );
  return { scores, shared: shared.length, workloadCount: workloads.size };
}
function showDialog(title, ...content) {
  $("heading").textContent = title;
  $("content").replaceChildren(...content);
  $("detail").showModal();
}
function suiteLabel(group) {
  return suiteNames.get(group) || group;
}
function jump(group) {
  const suite = document.getElementById("suite-" + group);
  if (suite) {
    suite.open = true;
    suite.scrollIntoView();
  }
}

function rawDetails(row) {
  const { workload, metric, definition } = row;
  const table = element("table");
  const header = table.createTHead().insertRow();
  ["System", "Raw value", "Relative score"].forEach((title) =>
    header.append(element("th", title)),
  );
  for (const [i, sample] of row.samples.entries()) {
    const tr = table.insertRow();
    tr.insertCell().textContent = systems[i][1];
    tr.insertCell().textContent =
      sample.value == null ? "N/A" : fmt(sample.value) + " " + definition.unit;
    tr.insertCell().textContent = ratio(row.scores[i]);
  }
  const explanation = element("ul");
  if (!(row.samples[linux].value > 0))
    explanation.append(
      element("li", "This metric has no positive Linux baseline."),
    );
  row.samples.forEach(({ value, reason }, i) => {
    if (reason || (value !== null && value <= 0)) {
      explanation.append(
        element(
          "li",
          labels[i] + " — " + (reason || "A ratio requires a positive value."),
        ),
      );
    }
  });
  const params = new URLSearchParams({ run: run.id, workload, metric });
  showDialog(
    definition.title,
    element("p", workload + " · " + metric),
    table,
    element(
      "p",
      (definition.higher
        ? "Score = system / Linux. "
        : "Score = Linux / system. ") +
        (row.shared
          ? "Included in the averages."
          : "Excluded from the four-system averages."),
    ),
    ...(run.systems?.includes("pvm")
      ? [element("p", "Kernelet relative to PVM: " + ratio(row.pair))]
      : []),
    explanation,
    link("View this metric in Trends →", "trends/?" + params),
  );
}
function coverageDetails() {
  const groups = [element("ul"), element("ul")];
  for (const row of rows)
    groups[Number(row.shared)].append(
      element("li", row.workload + " · " + row.metric),
    );
  showDialog(
    "Score coverage",
    element("h3", "Excluded metrics"),
    groups[0],
    element("h3", "Included metrics"),
    groups[1],
  );
}

function drawPair() {
  const paired = rows.filter((row) => row.pair != null);
  const workloads = groupWorkloads(paired);
  $("pair").hidden = !run.systems?.includes("pvm");
  $("pair").textContent =
    "Kernelet relative to PVM: " +
    ratio(
      geometricMean(
        Array.from(workloads.values(), (group) =>
          geometricMean(group.map((row) => row.pair)),
        ),
      ),
    ) +
    " · " +
    workloads.size +
    " workloads · " +
    paired.length +
    "/" +
    rows.length +
    " paired metrics";
}
function drawScores() {
  const total = aggregate(rows);
  const max = Math.max(1, ...total.scores.filter((v) => v != null));
  $("scores").replaceChildren(
    ...historical.map((_, i) => {
      const item = element("div", undefined, "score-row");
      const track = element("span", undefined, "bar-track");
      const bar = element("i");
      bar.style.width = ((total.scores[i] ?? 0) / max) * 100 + "%";
      bar.style.background = ["#78d5bb", "#92b5ef", "#f2c775", "#dba4da"][i];
      track.append(bar);
      item.append(
        element("span", labels[i]),
        track,
        element("b", ratio(total.scores[i])),
      );
      return item;
    }),
  );
  $("coverage").textContent =
    total.workloadCount +
    " / " +
    new Set(rows.map((row) => row.workload)).size +
    " workloads · " +
    total.shared +
    " / " +
    rows.length +
    " metrics shared by all four systems";
}

function drawPlot() {
  const totals = Array.from(suites, ([group, metrics]) => ({
    group,
    metrics,
    ...aggregate(metrics),
  }));
  const logs = totals.flatMap((total) =>
    total.scores.filter((s) => s != null).map(Math.log2),
  );
  const step = Math.max(
    1,
    Math.ceil((Math.max(1, ...logs) - Math.min(-3, ...logs)) / 4),
  );
  const low = Math.floor(Math.min(-3, ...logs) / step) * step;
  const high = Math.ceil(Math.max(1, ...logs) / step) * step;
  const position = (power) => ((power - low) / (high - low)) * 100 + "%";
  const axis = element("div", undefined, "axis");
  const powers = [];
  for (let power = low; power <= high; power += step) {
    powers.push(power);
    const tick = element(
      "span",
      power >= -3 && power < 0
        ? ["⅛×", "¼×", "½×"][power + 3]
        : power < 0
          ? "1/" + fmt(2 ** -power) + "×"
          : fmt(2 ** power) + "×",
    );
    tick.style.left = position(power);
    axis.append(tick);
  }
  $("plot").replaceChildren();
  for (const suite of totals) {
    const button = element("button", suiteLabel(suite.group), "suite-name");
    button.onclick = () => {
      if ($("search").value) {
        $("search").value = "";
        drawTables();
      }
      jump(suite.group);
    };
    const track = element("div", undefined, "track");
    for (const power of powers) {
      const tick = element(
        "i",
        undefined,
        power === 0 ? "tick baseline" : "tick",
      );
      tick.style.left = position(power);
      track.append(tick);
    }
    if (!suite.shared)
      track.append(element("span", "No four-system overlap", "no-overlap"));
    suite.scores.forEach((score, i) => {
      if (score == null || !visible.has(systems[i][0])) return;
      const point = symbol(i);
      point.classList.add("point");
      point.style.left = position(Math.log2(score));
      point.style.top = 2 + i * 4 + "px";
      point.removeAttribute("aria-hidden");
      point.setAttribute("role", "img");
      point.title = labels[i] + " · " + ratio(score);
      point.setAttribute("aria-label", point.title);
      track.append(point);
    });
    const count = element(
      "span",
      suite.shared + "/" + suite.metrics.length,
      "shared-count",
    );
    count.title = "Shared metrics / total metrics";
    $("plot").append(button, track, count);
  }
  $("plot").append(element("span"), axis, element("span"));
}
function drawTables() {
  const search = $("search").value.trim().toLowerCase();
  $("tables").replaceChildren();
  $("jumps").replaceChildren();
  let metricCount = 0,
    workCount = 0;
  for (const [group, all] of suites) {
    const matching = all.filter((r) =>
      [suiteLabel(group), r.workload, r.metric, r.definition.title]
        .join(" ")
        .toLowerCase()
        .includes(search),
    );
    if (!matching.length) continue;
    const count = new Set(matching.map((row) => row.workload)).size;
    metricCount += matching.length;
    workCount += count;
    const panel = element("details", undefined, "card");
    panel.id = "suite-" + group;
    panel.open = true;
    const shortcut = link(suiteLabel(group), "#" + panel.id);
    shortcut.onclick = (event) => {
      event.preventDefault();
      jump(group);
    };
    $("jumps").append(shortcut);
    const heading = element("summary", suiteLabel(group));
    heading.append(
      element("small", count + " workloads · " + matching.length + " metrics"),
    );
    const wrapper = element("div", undefined, "scroll");
    const table = element("table");
    const header = table.createTHead().insertRow();
    header.append(element("th", "Workload / metric"));
    labels.forEach((label, i) => {
      const th = element("th");
      th.append(symbol(i), " " + label);
      header.append(th);
    });
    const body = table.createTBody();
    for (const row of matching) {
      const tr = body.insertRow(),
        button = element("button", row.definition.title, "metric");
      button.append(element("small", row.workload));
      button.onclick = () => rawDetails(row);
      tr.insertCell().append(button);
      row.scores.forEach((value) => {
        const badge = element("span", ratio(value), "badge");
        if (value == null) badge.classList.add("missing");
        else if (value !== 1)
          badge.classList.add(value > 1 ? "above" : "below");
        tr.insertCell().append(badge);
      });
    }
    wrapper.append(table);
    panel.append(heading, wrapper);
    $("tables").append(panel);
  }
  $("count").textContent =
    workCount + " workloads · " + metricCount + " metrics";
  if (!metricCount)
    $("tables").append(element("p", "No matching workload or metric."));
}
function notice(message) {
  $("summary").hidden = true;
  $("notice").hidden = false;
  $("notice").textContent = message;
}
async function loadRun() {
  const id = $("run").value;
  notice("Loading run #" + id + "…");
  const path = "runs/" + encodeURIComponent(id) + ".json";
  try {
    const record = await read(path);
    if ($("run").value !== id) return;
    run = record;
    rows = metricRows(run);
    const groups = new Set(rows.map((row) => row.group));
    suites = new Map(
      [...new Set([...suiteNames.keys(), ...groups])]
        .filter((group) => groups.has(group))
        .map((group) => [group, rows.filter((row) => row.group === group)]),
    );
    const params = new URLSearchParams({ run: id });
    if (
      id !== $("run").options[0].value ||
      new URLSearchParams(location.search).has("run")
    )
      window.history.replaceState(null, "", "?" + params + location.hash);
    $("trends").href = "trends/?" + params;
    $("record").href = path;
    const repository = "https://github.com/" + run.repository;
    $("action").href =
      repository + "/actions/runs/" + id + "/attempts/" + run.attempt;
    $("commit").href = repository + "/commit/" + run.sha;
    $("commit").textContent = "Commit " + run.sha.slice(0, 7);
    $("host").textContent =
      run.machine?.cpuinfo?.["model name"] ||
      run.environment?.cpu ||
      "CPU unrecorded";
    drawScores();
    drawPair();
    drawPlot();
    drawTables();
    $("notice").hidden = true;
    $("summary").hidden = false;
  } catch (error) {
    if ($("run").value === id) notice(error.message);
  }
}

historical.forEach(([key], i) => {
  const toggle = element("button");
  toggle.append(symbol(i), labels[i]);
  toggle.setAttribute("aria-pressed", "true");
  toggle.setAttribute("aria-controls", "plot");
  toggle.onclick = () => {
    if (visible.has(key)) visible.delete(key);
    else visible.add(key);
    toggle.setAttribute("aria-pressed", String(visible.has(key)));
    drawPlot();
  };
  $("legend").append(toggle);
});
$("coverage").onclick = coverageDetails;
$("method").onclick = () =>
  showDialog("How it’s scored", $("methodText").content.cloneNode(true));
$("run").onchange = loadRun;
$("search").oninput = drawTables;
try {
  const { runs } = await read("index.json");
  if (!runs.length) notice("No benchmark runs have been published yet.");
  else {
    const selected = new URLSearchParams(location.search).get("run");
    for (const entry of [...runs].reverse())
      $("run").add(
        new Option(
          entry.time.slice(0, 16).replace("T", " ") + " · #" + entry.id,
          entry.id,
        ),
      );
    if (runs.some((entry) => String(entry.id) === selected))
      $("run").value = selected;
    $("selector").hidden = false;
    await loadRun();
  }
} catch (error) {
  notice(error.message);
}
