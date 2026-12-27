// The store's documents: <data>/<applet>/<name>.json, each written whole.

import { mkdir, readdir, rename, unlink } from "node:fs/promises";
import { join } from "node:path";

const NAME_CHARS = 128;
/** What one applet may keep: 4,096 documents, each as large as a request's body can be. */
const DOCUMENTS = 4096;
const SUFFIX = ".json";

export class StoreError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/** A name as one path component: `encodeURIComponent` leaves `.` and the characters no file system minds. */
function component(name: string): string {
  const text = encodeURIComponent(name);
  return text.replace(/^\./, "%2E");
}

function fileOf(name: string): string {
  if (name.length === 0 || name.length > NAME_CHARS) throw new StoreError(400, `a document's name has 1 to ${NAME_CHARS} characters`);
  const file = component(name);
  if (file.length + SUFFIX.length > 250) throw new StoreError(400, "the document's name is too long");
  return file + SUFFIX;
}

export class Documents {
  private serial = 0;

  constructor(private readonly data: string) {}

  private folder(applet: string): string {
    if (applet.length === 0) throw new StoreError(400, "the request names no applet");
    return join(this.data, component(applet));
  }

  async get(applet: string, name: string): Promise<unknown> {
    const file = Bun.file(join(this.folder(applet), fileOf(name)));
    return (await file.exists()) ? await file.json() : null;
  }

  async set(applet: string, name: string, text: string): Promise<void> {
    try {
      JSON.parse(text);
    } catch {
      throw new StoreError(400, "the document is not JSON");
    }
    const folder = this.folder(applet);
    const target = join(folder, fileOf(name));
    await mkdir(folder, { recursive: true, mode: 0o700 });
    if (!(await Bun.file(target).exists()) && (await this.names(applet)).length >= DOCUMENTS) throw new StoreError(507, `an applet keeps ${DOCUMENTS} documents at most`);
    // Written beside it and renamed: a reader finds the old document or the new one.
    const temporary = join(folder, `.${process.pid}-${this.serial++}`);
    await Bun.write(temporary, text, { mode: 0o600 });
    await rename(temporary, target);
  }

  async delete(applet: string, name: string): Promise<boolean> {
    try {
      await unlink(join(this.folder(applet), fileOf(name)));
      return true;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return false;
      throw error;
    }
  }

  async names(applet: string): Promise<string[]> {
    let files: string[];
    try {
      files = await readdir(this.folder(applet));
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return [];
      throw error;
    }
    return files
      .filter((file) => file.endsWith(SUFFIX) && !file.startsWith("."))
      .map((file) => decodeURIComponent(file.slice(0, -SUFFIX.length)))
      .sort();
  }
}
