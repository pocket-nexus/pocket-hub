// The npm packages of Pocket Hub: `pocket-hub`, a launcher, and one package
// per platform with the two programs in it.
//
//   bun npm/build.ts                          this computer's platform
//   bun npm/build.ts darwin-arm64 linux-x64   these
//   bun npm/build.ts --launcher               the launcher alone
//
// Writes `npm/dist/<name>-<version>.tgz`. A macOS program is built on a Mac. A
// Linux one is linked statically with musl: with musl-gcc (musl-tools) on a
// Linux of its architecture, with cargo-zigbuild from anywhere else.

import { $ } from "bun";
import { chmod, copyFile, mkdir, rm } from "node:fs/promises";
import { join } from "node:path";

const root = join(import.meta.dir, "..");
const dist = join(import.meta.dir, "dist");

const PLATFORMS: Record<string, { target: string; os: string; cpu: string }> = {
  "darwin-arm64": { target: "aarch64-apple-darwin", os: "darwin", cpu: "arm64" },
  "darwin-x64": { target: "x86_64-apple-darwin", os: "darwin", cpu: "x64" },
  "linux-arm64": { target: "aarch64-unknown-linux-musl", os: "linux", cpu: "arm64" },
  "linux-x64": { target: "x86_64-unknown-linux-musl", os: "linux", cpu: "x64" },
};

const cargo = Bun.TOML.parse(await Bun.file(join(root, "Cargo.toml")).text()) as { workspace: { package: { version: string; license: string; repository: string } } };
const { version, license, repository } = cargo.workspace.package;
const common = { version, license, repository: { type: "git", url: `git+${repository}.git` }, homepage: "https://hub.pocket.nexus" };

async function pack(name: string, manifest: object, files: { from: string; to: string; run?: boolean }[]) {
  const folder = join(dist, "packages", name);
  await rm(folder, { recursive: true, force: true });
  for (const { from, to, run } of [...files, { from: join(root, "LICENSE"), to: "LICENSE", run: false }]) {
    await mkdir(join(folder, to, ".."), { recursive: true });
    await copyFile(from, join(folder, to));
    if (run) await chmod(join(folder, to), 0o755);
  }
  await Bun.write(join(folder, "package.json"), `${JSON.stringify({ name, ...common, ...manifest }, null, 2)}\n`);
  await $`npm pack --silent --pack-destination ${dist}`.cwd(folder);
}

async function platform(name: string) {
  const { target, os, cpu } = PLATFORMS[name];
  const build = os === "linux" && name !== `${process.platform}-${process.arch}` ? "zigbuild" : "build";
  await $`cargo ${build} --release --locked -p pocket-hubd -p pocket-hub-cli --target ${target}`.cwd(root);
  const programs = ["pocket-hub", "pocket-hubd"].map((program) => ({ from: join(root, "target", target, "release", program), to: `bin/${program}`, run: true }));
  await pack(`@pocketjs/hub-${name}`, { description: `Pocket Hub's programs for ${name}. Install pocket-hub, which brings them.`, os: [os], cpu: [cpu] }, programs);
}

async function launcher() {
  await pack(
    "pocket-hub",
    {
      description: "Pocket Hub: the daemon that connects Pocket devices to this computer and runs their applets' services.",
      bin: { "pocket-hub": "launcher.cjs" },
      engines: { node: ">=18" },
      optionalDependencies: Object.fromEntries(Object.keys(PLATFORMS).map((name) => [`@pocketjs/hub-${name}`, version])),
    },
    [
      { from: join(import.meta.dir, "launcher.cjs"), to: "launcher.cjs", run: true },
      { from: join(import.meta.dir, "README.md"), to: "README.md" },
    ],
  );
}

if (import.meta.main) {
  const asked = process.argv.slice(2);
  const names = asked.filter((name) => name !== "--launcher");
  const unknown = names.find((name) => !(name in PLATFORMS));
  if (unknown) {
    console.error(`${unknown} is not one of ${Object.keys(PLATFORMS).join(", ")}, --launcher.`);
    process.exit(2);
  }
  await mkdir(dist, { recursive: true });
  for (const name of asked.length ? names : [`${process.platform}-${process.arch}`]) await platform(name);
  if (!asked.length || asked.includes("--launcher")) await launcher();
  for await (const file of new Bun.Glob("*.tgz").scan(dist)) console.log(join(dist, file));
}
