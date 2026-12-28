// SPDX-License-Identifier: MPL-2.0
export const $ = (id) => document.getElementById(id);
export const systems = [
  ["kernelet", "Kernelet", "#008566"],
  ["asterinas", "Standalone Asterinas", "#4166b2"],
  ["linux", "Linux", "#9a6126"],
  ["gvisor", "gVisor", "#945b9f"],
];

export const suiteNames = new Map([
  ["lmbench", "LMbench"],
  ["lmbench-ext2", "LMbench · ext2 only"],
  ["lmbench-no-ext2", "LMbench · excluding ext2"],
  ["sqlite", "SQLite"],
  ["sqlite-ext2", "SQLite · ext2 only"],
  ["sqlite-no-ext2", "SQLite · excluding ext2"],
  ["vsock", "Vsock"],
  ["fio", "fio"],
  ["fio-ext2", "fio · ext2 only"],
  ["fio-raw", "fio · raw block"],
]);

export const fmt = (n) =>
  new Intl.NumberFormat("en-US", { maximumSignificantDigits: 5 }).format(n);

export function relativeScore(value, baseline, higher) {
  if (!(baseline > 0 && value > 0)) return null;
  const score = higher ? value / baseline : baseline / value;
  return score > 0 && Number.isFinite(score) ? score : null;
}

export function ratio(value) {
  if (value == null) return "N/A";
  return (
    (value < 0.01 || value >= 1000 ? value.toPrecision(2) : value.toFixed(2)) +
    "×"
  );
}

export function symbol(index) {
  const icon = document.createElement("i");
  icon.setAttribute("aria-hidden", "true");
  icon.className = "swatch shape" + index;
  icon.style.setProperty("--tone", systems[index][2]);
  return icon;
}

export async function read(url) {
  const response = await fetch(url);
  if (!response.ok) throw new Error("Could not load " + url);
  return response.json();
}
