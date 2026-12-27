import { afterAll, expect, test } from "bun:test";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { Documents, StoreError } from "./documents.ts";

const data = mkdtempSync("/tmp/phstore");
afterAll(() => rmSync(data, { recursive: true, force: true }));

test("a document is what was set last, and each applet has its own", async () => {
  const documents = new Documents(data);
  expect(await documents.get("app.a", "prefs")).toBeNull();
  await documents.set("app.a", "prefs", '{"units":"f"}');
  await documents.set("app.a", "prefs", '{"units":"c"}');
  expect(await documents.get("app.a", "prefs")).toEqual({ units: "c" });
  expect(await documents.get("app.b", "prefs")).toBeNull();
  expect(await documents.names("app.b")).toEqual([]);
  expect(await new Documents(data).get("app.a", "prefs")).toEqual({ units: "c" });
  expect(await documents.delete("app.a", "prefs")).toBe(true);
  expect(await documents.delete("app.a", "prefs")).toBe(false);
});

test("a name never leaves the applet's folder", async () => {
  const documents = new Documents(data);
  const names = ["../../etc/passwd", "..", ".hidden", "a/b", "城市.0", "x y"];
  for (const name of names) await documents.set("../up", name, JSON.stringify(name));
  for (const name of names) expect(await documents.get("../up", name)).toBe(name);
  expect(await documents.names("../up")).toEqual([...names].sort());
  expect(readdirSync(data).sort()).toEqual(["%2E.%2Fup", "app.a"]);
  expect(readdirSync(join(data, "%2E.%2Fup"))).toHaveLength(names.length);
});

test("what is not a document is refused and changes nothing", async () => {
  const documents = new Documents(data);
  await documents.set("app.c", "n", "1");
  for (const bad of [() => documents.set("app.c", "n", "{"), () => documents.set("app.c", "", "1"), () => documents.set("app.c", "x".repeat(129), "1"), () => documents.get("", "n")]) {
    expect(bad()).rejects.toBeInstanceOf(StoreError);
  }
  expect(await documents.get("app.c", "n")).toBe(1);
  expect(await documents.names("app.c")).toEqual(["n"]);
});
