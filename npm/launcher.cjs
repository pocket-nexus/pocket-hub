#!/usr/bin/env node
// `pocket-hub` as npm installs it: runs the program of this computer's
// platform, which is a package of its own (`@pocketjs/hub-<platform>`), and
// ends as it ends. `pocket-hub daemon start` leaves `pocket-hubd` running from
// a copy in Hub's home folder, so nothing here outlives the command.
"use strict";
const { spawn } = require("node:child_process");
const { dirname, join } = require("node:path");

const platform = `${process.platform}-${process.arch}`;
let folder;
try {
  folder = dirname(require.resolve(`@pocketjs/hub-${platform}/package.json`));
} catch {
  const { optionalDependencies } = require("./package.json");
  const known = Object.keys(optionalDependencies).map((name) => name.replace("@pocketjs/hub-", ""));
  console.error(
    known.includes(platform)
      ? `pocket-hub: the package @pocketjs/hub-${platform} is not installed. Install pocket-hub again with optional dependencies on.`
      : `pocket-hub: there is no build for ${platform}. There are builds for ${known.join(", ")}.`,
  );
  process.exit(1);
}

const child = spawn(join(folder, "bin", "pocket-hub"), process.argv.slice(2), { stdio: "inherit" });
// The terminal sends Ctrl-C to both processes; this one waits for the other.
process.on("SIGINT", () => {});
for (const signal of ["SIGTERM", "SIGHUP"]) process.on(signal, () => child.kill(signal));
child.on("error", (error) => {
  console.error(`pocket-hub: ${error.message}`);
  process.exit(1);
});
child.on("exit", (code, signal) => {
  if (!signal) process.exit(code);
  process.removeAllListeners(signal);
  process.kill(process.pid, signal);
});
