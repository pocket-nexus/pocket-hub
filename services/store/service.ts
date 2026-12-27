// The store: JSON documents an applet keeps on the computer, by name.
//
//   GET  https://companion.pocket/store/get?name=<name>     {"value": <the document, or null>}
//   POST https://companion.pocket/store/set?name=<name>     the body is the document: {"ok": true}
//   POST https://companion.pocket/store/delete?name=<name>  {"ok": <whether there was one>}
//   GET  https://companion.pocket/store/list                {"names": [<name>, …]}
//
// Each applet has its own names: Hub says which applet asks, and another
// applet's documents are not found. Devices share them, so a setting made on
// one is there on the other.

import { type Service, type ServiceFactory, serve } from "@pocketjs/service";
import { Documents, StoreError } from "./documents.ts";

const store: ServiceFactory = ({ data }): Service => {
  const documents = new Documents(data);
  return {
    async fetch(request, { applet }) {
      const url = new URL(request.url);
      const name = url.searchParams.get("name") ?? "";
      const route = `${request.method} ${url.pathname}`;
      try {
        switch (route) {
          case "GET /get":
            return Response.json({ value: await documents.get(applet, name) });
          case "POST /set":
            await documents.set(applet, name, await request.text());
            return Response.json({ ok: true });
          case "POST /delete":
            return Response.json({ ok: await documents.delete(applet, name) });
          case "GET /list":
            return Response.json({ names: await documents.names(applet) });
          default:
            return Response.json({ error: `the store has no ${route}` }, { status: 404 });
        }
      } catch (error) {
        if (error instanceof StoreError) return Response.json({ error: error.message }, { status: error.status });
        throw error;
      }
    },
  };
};

export default store;
if (import.meta.main) await serve(store);
