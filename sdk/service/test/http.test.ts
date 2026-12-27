// The HTTP side of a service (SERVICE-PROTOCOL.md §6): requests on the socket
// Hub names, who sent them, a handler that fails, and the manifest and the
// service disagreeing.

import { expect, test } from "bun:test";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { join } from "node:path";
import { type Service, runService } from "../src/index.ts";
import { MockHub } from "./mock-hub.ts";

async function withHub(service: Service, http: string | undefined, use: (socket: string, hub: MockHub, diags: string[]) => Promise<void>): Promise<number> {
  const folder = mkdtempSync("/tmp/phs");
  const hub = await MockHub.start({});
  const diags: string[] = [];
  const socket = join(folder, http ?? "none");
  const run = runService(service, { ...hub.runOptions(), ...(http ? { http: socket } : {}), log: () => {}, diag: (line) => diags.push(line) });
  try {
    await use(socket, hub, diags);
    hub.stop();
    return await run.done;
  } finally {
    await hub.shutdown();
    rmSync(folder, { recursive: true, force: true });
  }
}

test("a service answers any applet, and knows which one and from which device", async () => {
  const service: Service = {
    async fetch(request, from) {
      return Response.json({ ...from, method: request.method, path: new URL(request.url).pathname, body: await request.text() });
    },
  };
  const code = await withHub(service, "h", async (socket, hub) => {
    // Ready means it listens: Hub sends requests from then on.
    await hub.waitControl();
    const headers = { "pocket-applet": "dev.pocket-nexus.weather", "pocket-device": "0123456789abcdef" };
    const answer = await fetch("http://companion.pocket/set?name=x", { unix: socket, method: "POST", body: "7", headers });
    expect(await answer.json()).toEqual({ applet: "dev.pocket-nexus.weather", device: "0123456789abcdef", method: "POST", path: "/set", body: "7" });
  });
  expect(code).toBe(0);
});

test("a handler that throws is a 500 and a line in the log without the query", async () => {
  const service: Service = {
    fetch(request) {
      if (new URL(request.url).pathname === "/bad") throw new Error("no such thing");
      return new Response("fine");
    },
  };
  await withHub(service, "h", async (socket, hub, diags) => {
    await hub.waitControl();
    const bad = await fetch("http://companion.pocket/bad?token=secret", { unix: socket });
    expect(bad.status).toBe(500);
    expect(await (await fetch("http://companion.pocket/good", { unix: socket })).text()).toBe("fine");
    const line = diags.find((line) => line.includes("no such thing"))!;
    expect(line).toStartWith("GET /bad failed: ");
    expect(diags.join("\n")).not.toContain("secret");
  });
});

test("a request can be held for longer than Bun's own 10 s", async () => {
  const service: Service = {
    async fetch() {
      await Bun.sleep(12_500);
      return new Response("news");
    },
  };
  await withHub(service, "h", async (socket, hub) => {
    await hub.waitControl();
    expect(await (await fetch("http://companion.pocket/wait", { unix: socket })).text()).toBe("news");
  });
}, 20_000);

test("a stopped service answers no more", async () => {
  let at = "";
  await withHub({ fetch: () => new Response("") }, "h", async (socket, hub) => {
    await hub.waitControl();
    at = socket;
    expect(existsSync(socket)).toBe(true);
  });
  expect(fetch("http://companion.pocket/", { unix: at })).rejects.toThrow();
});

test("a manifest and a service that disagree do not start", async () => {
  const start = async (service: Service, http: string | undefined) => {
    const diags: string[] = [];
    const code = await runService(service, { socket: "/tmp/none", token: "0".repeat(32), app: "a", data: "/tmp", ...(http ? { http } : {}), diag: (line) => diags.push(line) }).done;
    return [code, diags[0]?.split("\n")[0]];
  };
  expect(await start({ attach() {} }, "/tmp/unused.http")).toEqual([1, 'the service failed to start: Error: pocket.service.json has an "http" name and the service has no fetch()']);
  expect(await start({ fetch: () => new Response("") }, undefined)).toEqual([1, 'the service failed to start: Error: fetch() needs an "http" name in pocket.service.json']);
});
