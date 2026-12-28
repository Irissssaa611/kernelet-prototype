// SPDX-License-Identifier: MPL-2.0
import {
  $,
  systems,
  suiteNames,
  subgroupNames,
  fmt,
  symbol,
  read,
  relativeScore,
  ratio,
} from "./shared.js?v=storage-labels";

const linux = systems.findIndex(([key]) => key === "linux");
const labels = systems.map(([key, label]) =>
  key === "asterinas" ? "Asterinas" : label,
);
const visible = new Set(systems.map(([key]) => key));
let run,
  runIndex,
  catalog,
  suiteScores,
  rows = [],
  suites = new Map(),
  scoreGroups = new Map();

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
function metricRows(record, catalog) {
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
              record.interruption ||
              "Measurement did not complete.",
        };
      });
      const baseline = samples[linux].value;
      const scores = samples.map(({ value }) =>
        relativeScore(value, baseline, definition.higher),
      );
      result.push({
        workload,
        group,
        subgroup: catalog[workload].group,
        metric,
        definition,
        samples,
        scores,
        shared: systems.every(
          ([key], i) =>
            !suiteScores[group].participants.includes(key) || scores[i] != null,
        ),
      });
    }
  }
  return result;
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
          ? "Included in this suite’s geometric mean."
          : "Excluded from this suite’s geometric mean."),
    ),
    explanation,
    link("View this metric in Trends →", "trends/?" + params),
  );
}
function coverageDetails(group) {
  const groups = [element("ul"), element("ul")];
  for (const row of scoreGroups.get(group))
    groups[Number(row.shared)].append(
      element("li", row.workload + " · " + row.metric),
    );
  showDialog(
    suiteLabel(group) + " score coverage",
    element("h3", "Excluded metrics"),
    groups[0],
    element("h3", "Included metrics"),
    groups[1],
  );
}

function scoreButton(group) {
  const label = subgroupNames.get(group) || suiteLabel(group);
  const button = element("button", label, "suite-name");
  button.setAttribute("aria-label", suiteLabel(group));
  return button;
}

function coverageCount(included, total, unit) {
  const label = total === 1 ? unit : unit + "s";
  return element("span", included + "/" + total + " " + label);
}

function drawScores() {
  const table = element("table", undefined, "suite-scores");
  table.setAttribute("aria-label", "Geometric mean performance by suite");
  const header = table.createTHead().insertRow();
  ["Suite / coverage", ...labels].forEach((label) => {
    const th = element("th", label);
    th.scope = "col";
    header.append(th);
  });
  let body;
  for (const [group, metrics] of scoreGroups) {
    const heading = element("th");
    if (subgroupNames.has(group)) {
      heading.className = "subgroup";
    } else {
      body = table.createTBody();
      body.setAttribute("aria-label", suiteLabel(group));
    }
    const total = suiteScores[group];
    const row = body.insertRow();
    heading.scope = "row";
    const coverage = scoreButton(group);
    coverage.title =
      "View included and excluded " + suiteLabel(group) + " metrics";
    coverage.onclick = () => coverageDetails(group);
    heading.append(coverage);
    if (suiteNames.has(group)) {
      const params = new URLSearchParams({ workload: group, run: run.id });
      const trend = link("Mean trend →", "trends/?" + params);
      trend.setAttribute("aria-label", "Mean trend for " + suiteLabel(group));
      heading.append(trend);
    }
    const workloads = new Set(metrics.map((metric) => metric.workload)).size;
    const counts = element("small");
    counts.append(
      coverageCount(total.workloadCount, workloads, "workload"),
      coverageCount(total.shared, metrics.length, "metric"),
    );
    heading.append(counts);
    row.append(heading);
    for (const [key] of systems) {
      const score = total.scores[key];
      const cell = row.insertCell();
      cell.textContent = ratio(score);
      if (score == null)
        cell.title = total.participants.includes(key)
          ? "No metrics shared by the participating systems."
          : "This system does not participate in this suite.";
    }
  }
  $("scores").replaceChildren(table);
}

function drawPlot() {
  const totals = Array.from(scoreGroups, ([group, metrics]) => ({
    group,
    metrics,
    ...suiteScores[group],
  }));
  const logs = totals.flatMap((total) =>
    Object.values(total.scores)
      .filter((s) => s != null)
      .map(Math.log2),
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
    const button = scoreButton(suite.group);
    if (subgroupNames.has(suite.group)) button.classList.add("subgroup");
    button.onclick = () => {
      if (!suites.has(suite.group)) return coverageDetails(suite.group);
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
      track.append(element("span", "No shared metrics", "no-overlap"));
    systems.forEach(([key], i) => {
      const score = suite.scores[key];
      if (score == null || !visible.has(key)) return;
      const point = symbol(i);
      point.classList.add("point");
      point.style.left = position(Math.log2(score));
      point.style.marginTop = i * 4 - 10 + "px";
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

function resultCount(workloads, metrics) {
  const workLabel = workloads === 1 ? "workload" : "workloads";
  const metricLabel = metrics === 1 ? "metric" : "metrics";
  return `${workloads} ${workLabel} · ${metrics} ${metricLabel}`;
}

function appendResults(table, metrics, label) {
  const body = table.createTBody();
  if (label) {
    const heading = element("th");
    heading.scope = "rowgroup";
    heading.colSpan = systems.length + 1;
    const toggle = element("button", label, "result-group");
    const count = new Set(metrics.map((row) => row.workload)).size;
    toggle.append(element("small", resultCount(count, metrics.length)));
    toggle.setAttribute("aria-expanded", "true");
    toggle.onclick = () => {
      const expanded = toggle.getAttribute("aria-expanded") === "true";
      toggle.setAttribute("aria-expanded", String(!expanded));
      for (const row of body.querySelectorAll("tr + tr")) row.hidden = expanded;
    };
    heading.append(toggle);
    body.insertRow().append(heading);
  }
  for (const row of metrics) {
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
}

function drawResultGroups(table, matching) {
  // Follow the score table's order, even when a workload name omits the filesystem.
  const groups = new Map(Array.from(subgroupNames.keys(), (key) => [key, []]));
  const other = [];
  for (const row of matching) (groups.get(row.subgroup) || other).push(row);
  for (const [key, metrics] of groups) {
    if (metrics.length) appendResults(table, metrics, subgroupNames.get(key));
  }
  if (other.length) {
    const label = other.length === matching.length ? null : "Other workloads";
    appendResults(table, other, label);
  }
}

function drawTables() {
  const search = $("search").value.trim().toLowerCase();
  $("tables").replaceChildren();
  $("jumps").replaceChildren();
  let metricCount = 0,
    workCount = 0;
  for (const [group, all] of suites) {
    const matching = all.filter(
      (r) =>
        subgroupNames.get(r.subgroup)?.startsWith(search) ||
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
    heading.append(element("small", resultCount(count, matching.length)));
    const wrapper = element("div", undefined, "scroll");
    const table = element("table");
    table.setAttribute("aria-label", suiteLabel(group) + " results");
    const header = table.createTHead().insertRow();
    header.append(element("th", "Workload / metric"));
    labels.forEach((label, i) => {
      const th = element("th");
      th.append(symbol(i), " " + label);
      header.append(th);
    });
    drawResultGroups(table, matching);
    wrapper.append(table);
    panel.append(heading, wrapper);
    $("tables").append(panel);
  }
  $("count").textContent = resultCount(workCount, metricCount);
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
    suiteScores = runIndex.get(id).suites;
    rows = metricRows(run, catalog);
    const groups = new Set(rows.map((row) => row.group));
    // Start the results panels from whole suites so each metric appears once.
    scoreGroups = new Map();
    for (const key of new Set([...suiteNames.keys(), ...groups])) {
      if (suiteScores[key])
        scoreGroups.set(key, rows.filter((r) => r.group === key || r.subgroup === key));
    }
    suites = new Map([...scoreGroups].filter(([key]) => groups.has(key)));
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
    drawPlot();
    drawTables();
    $("notice").hidden = true;
    $("summary").hidden = false;
  } catch (error) {
    if ($("run").value === id) notice(error.message);
  }
}

systems.forEach(([key], i) => {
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
$("method").onclick = () =>
  showDialog("How it’s scored", $("methodText").content.cloneNode(true));
$("run").onchange = loadRun;
$("search").oninput = drawTables;
try {
  const { branch, runs, workloads } = await read("index.json?v=storage-labels");
  catalog = workloads;
  runIndex = new Map(runs.map((entry) => [String(entry.id), entry]));
  $("branch").textContent = branch;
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
