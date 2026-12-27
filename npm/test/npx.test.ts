// `npx pocket-hub daemon start` as a user runs it: npm takes the packages of
// `npm/dist` from a registry (a small server here), and the daemon goes on
// after npx has ended and its folder is gone. `bun npm/build.ts` comes first.

import { afterAll, beforeAll, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { basename, join } from "node:path";

const dist = join(import.meta.dir, "../dist");
let folder: string;
let registry: ReturnType<typeof Bun.serve>;

async function packument(name: string) {
  const manifest = Bun.file(join(dist, "packages", name, "package.json"));
  if (!(await manifest.exists())) return null;
  const { version, ...rest } = await manifest.json();
  const file = `${name.replace("@", "").replace("/", "-")}-${version}.tgz`;
  const integrity = `sha512-${createHash("sha512").update(await Bun.file(join(dist, file)).bytes()).digest("base64")}`;
  return { name, "dist-tags": { latest: version }, versions: { [version]: { ...rest, name, version, dist: { tarball: new URL(file, registry.url).href, integrity } } } };
}

beforeAll(async () => {
  folder = await mkdtemp("/tmp/phn");
  registry = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(request) {
      const path = decodeURIComponent(new URL(request.url).pathname.slice(1));
      if (path.endsWith(".tgz")) return new Response(Bun.file(join(dist, basename(path))));
      const found = await packument(path);
      return found ? Response.json(found) : new Response("{}", { status: 404 });
    },
  });
});

const environment = () => ({
  PATH: process.env.PATH!,
  HOME: folder,
  POCKET_HUB_HOME: join(folder, "hub"),
  POCKET_HUB_LINK_PORT: "0",
  POCKET_HUB_NO_BEACONS: "1",
  POCKET_HUB_NO_USB: "1",
  POCKET_HUB_NAME: "Test",
  POCKET_HUB_BUN: process.execPath,
  POCKET_HUB_STORE_URL: "http://127.0.0.1:9",
  POCKET_HUB_SHELL_API: "http://127.0.0.1:9",
  npm_config_registry: registry.url.href,
  npm_config_cache: join(folder, "npm"),
  npm_config_update_notifier: "false",
});

async function npx(...args: string[]) {
  const child = Bun.spawn(["npx", "--yes", "pocket-hub", ...args], { cwd: folder, env: environment(), stdout: "pipe", stderr: "pipe" });
  const [stdout, stderr, status] = await Promise.all([child.stdout.text(), child.stderr.text(), child.exited]);
  return { stdout, stderr, status };
}

afterAll(async () => {
  await npx("daemon", "stop");
  registry.stop(true);
  await rm(folder, { recursive: true, force: true });
});

test("one command starts the daemon, and npm's folder may go", async () => {
  const started = await npx("daemon", "start");
  expect(started.stderr).toBe("");
  expect(started.stdout).toStartWith('Pocket Hub started.\nPocket Hub "Test"');
  expect(started.status).toBe(0);

  await rm(join(folder, "npm"), { recursive: true, force: true });
  const status = await npx("--json", "daemon", "status");
  expect(JSON.parse(status.stdout)).toMatchObject({ atLogin: false, status: { name: "Test" } });
  const services = await npx("services");
  expect(services.stdout).toContain("dev.pocket-nexus.hub.store");

  expect((await npx("device", "no-such-command")).status).toBe(2);
  expect((await npx("daemon", "stop")).stdout).toBe("Pocket Hub stopped.\n");
  expect((await npx("daemon", "status")).status).toBe(3);
}, 120_000);
