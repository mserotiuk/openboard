// Facts every site version shows. Change them here, not in the pages: each page
// has the same text written in, and this script fills [data-fact] and
// [data-fact-href] elements from it. The Pages workflow sets `version` from
// build.sh on every deploy, so a release needs no edit here.
window.FACTS = {
  name: "OpenBoard",
  version: "0.1.0",
  macos: "macOS 15 or later",
  // Measured on a MacBook Air (M2, 16 GB): the installed app, the agent command inside it included.
  appSize: "4.6 MiB",
  // Idle with sample data, zero linked repos and device sync off: CPU over 30 s starting a minute after launch,
  // memory from `footprint` at the end of that interval.
  idleCpu: "0.07%",
  idleRam: "47 MB",
  accounts: "0",
  repo: "https://github.com/igorsyrbu/openboard",
  // The release workflow attaches a copy without the version to every release, so this never changes.
  dmg: "https://github.com/igorsyrbu/openboard/releases/latest/download/OpenBoard.dmg",
  releases: "https://github.com/igorsyrbu/openboard/releases",
  build: "https://github.com/igorsyrbu/openboard#build-from-source",
  license: "https://github.com/igorsyrbu/openboard/blob/main/LICENSE",
};

(() => {
  const facts = window.FACTS;
  const fill = () => {
    for (const el of document.querySelectorAll("[data-fact]")) {
      const value = facts[el.dataset.fact];
      if (value !== undefined) el.textContent = value;
    }
    for (const el of document.querySelectorAll("[data-fact-href]")) {
      const value = facts[el.dataset.factHref];
      if (value !== undefined) el.setAttribute("href", value);
    }
  };
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", fill);
  else fill();
})();
