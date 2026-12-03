// SPDX-License-Identifier: MPL-2.0
export const $ = (id) => document.getElementById(id);
export const systems = [
  ["kernelet", "Kernelet", "#008566"],
  ["asterinas", "Standalone Asterinas", "#4166b2"],
  ["linux", "Linux", "#9a6126"],
  ["gvisor", "gVisor", "#945b9f"],
  ["pvm", "PVM", "#b44139"],
];

export const fmt = (n) =>
  new Intl.NumberFormat("en-US", { maximumSignificantDigits: 5 }).format(n);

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
