// Ctrl+Shift+S in the list acts on a row the list is showing, and nothing else.
//
// A single-account window's message ids are unqualified, so an id the list no
// longer holds cannot name a message on its own. Two states leave one behind:
// the reader's selection and cursor survive `u` and a registry refresh even
// when the account that owned them is gone, and a reload keeps a cursor whose
// row has left while that selection still points at it. Resolving such an id
// against the account that is current now would let a surviving mailbox's
// same-named UID be saved under the departed message's subject.
//
// Both tests arrange exactly that, put a message at the survivor's same folder
// and UID at the backend, and assert that the shortcut sends no export request
// at all. On the old code both send one.
import { expect, open, test } from "nsh/test";

const JANE = { id: "imap:jane@example.com", email: "jane@example.com", provider: "imap", label: "Jane" };
const SAM = { id: "imap:sam@example.net", email: "sam@example.net", provider: "imap", label: "Sam" };
const NOW = Date.now();

function row(n: number, subject = "Subject " + n) {
  return {
    id: `${n}:INBOX`, subject, snippet: subject, dateMs: NOW - n * 60000,
    from: { name: "Sender", email: "sender@example.com" }, unread: false, labelIds: ["INBOX"],
    incarnation: "1",
  };
}

type Call = { method: string; params: any };

function backend(options: { janeRows: number[]; samRows: number[] }) {
  const log: Call[] = [];
  const events: any[] = [];
  const state = { janeSetUp: true, reads: 0 };
  const registry = () => ({
    version: 1,
    activeId: state.janeSetUp ? JANE.id : SAM.id,
    accounts: state.janeSetUp ? [JANE, SAM] : [SAM],
  });
  // The survivor wants no results, but it does hold a message at Jane's same
  // folder and UID: a request that fell back to it would have something to save.
  const rowsFor = (accountId: string) => {
    if (accountId === JANE.id) return options.janeRows.map((n) => row(n));
    if (accountId === SAM.id) return options.samRows.map((n) => row(n, "Sam subject"));
    return [];
  };
  const modules = {
    "omamail-native": {
      "Backend.request": (method: string, params: any) => {
        log.push({ method, params });
        switch (method) {
          case "accounts.read":
            state.reads++;
            return { result: { revision: state.janeSetUp ? "r1" : "r2", registry: registry() } };
          case "imap.list": {
            const rows = rowsFor(String(params?.accountId ?? ""));
            return { result: { page: { ids: rows.map((r) => r.id), nextPageToken: "", estimate: rows.length } } };
          }
          case "imap.messages": {
            const rows = rowsFor(String(params?.accountId ?? ""));
            return { result: { messages: rows.filter((r) => params.ids.includes(r.id)) } };
          }
          case "message.summaries":
            return { result: { summaries: params.messages } };
          case "reader.open":
            return {
              result: {
                nativeContent: { body: { text: "Body", source: "text", bodyDirection: "ltr" }, attachments: [] },
                nativeSummary: { subject: "Subject 1", incarnation: "1" },
                nativeRender: null,
                hasHtml: false,
              },
            };
          case "mail.exportEml": {
            const filename = String(params?.suggestedName ?? "message") + ".eml";
            const directory = String(params?.directory ?? "/home/jane/Downloads/");
            return { result: { path: directory + filename, filename, directory, bytes: 12 } };
          }
          default:
            return { result: null };
        }
      },
      "Backend.nextEvent": () => (events.length > 0 ? events.shift() : null),
      "Backend.shutdown": () => undefined,
      "Backend.os": () => "linux",
      "Backend.readConfig": (name: string) => (name === "analytics.json" ? "false" : null),
      "Backend.writeConfig": () => undefined,
      "pickExportFolder": () => null,
      "openExportFolder": () => undefined,
    },
  };
  return {
    modules,
    log,
    reads: () => state.reads,
    /** Jane is removed: Sam survives and becomes the account the window shows. */
    removeJane() {
      state.janeSetUp = false;
      events.push({ method: "accounts.changed", params: { revision: "r2" } });
    },
  };
}

const exported = (log: Call[]) => log.filter((c) => c.method === "mail.exportEml");

test("the list shortcut asks for nothing when the retained cursor's account is gone", async () => {
  const fake = backend({ janeRows: [1], samRows: [] });
  const app = await open("../../../App.tsx", {
    modules: fake.modules, width: 1280, height: 820, platform: "linux",
    storage: { "omamail.settings": JSON.stringify({ unifiedMailboxes: false }) },
  });
  await app.waitFor("text:Subject 1");
  // Open the result, then `u` back to the list: the selection, and with it the
  // cursor, stays on Jane's `1:INBOX`.
  await app.press("id:message-row-0");
  await app.waitFor("id:reader-actions");
  await app.keyboard.press("u");
  await app.waitFor("text:select");

  // A registry refresh removes Jane; Sam is current and the same query lists
  // nothing there.
  const reads = fake.reads();
  fake.removeJane();
  await app.keyboard.press("f5");
  await app.waitUntil(() => fake.reads() > reads);
  await app.waitUntil(() => fake.log.some((c) => c.method === "imap.list" && c.params.accountId === SAM.id));
  await app.waitFor("text:Nothing here");

  await app.keyboard.press("ctrl+shift+s");
  await app.wait(500);
  // Sam's mailbox does hold `1:INBOX` (the fake answers it), so a request would
  // have saved Sam's mail; there is none. Nor is anything said: the list has no
  // row to save, so it neither asks nor reports a refusal.
  expect(exported(fake.log)).toEqual([]);
  expect(app.texts().some((text) => text.includes("mailbox has changed") || text.includes("Could not save"))).toBe(false);
});

test("the list shortcut asks for nothing when the cursor's row has left the list", async () => {
  const rows = [1, 2, 3];
  let fresh: number[] = rows;
  const fake = backend({ janeRows: rows, samRows: [] });
  // The reload answers without the opened row, as a message filed elsewhere does.
  const inner = fake.modules["omamail-native"]["Backend.request"];
  fake.modules["omamail-native"]["Backend.request"] = (method: string, params: any) => {
    if (method === "imap.list") {
      const ids = fresh.map((n) => `${n}:INBOX`);
      fake.log.push({ method, params });
      return { result: { page: { ids, nextPageToken: "", estimate: ids.length } } };
    }
    if (method === "imap.messages") {
      fake.log.push({ method, params });
      const kept = fresh.map((n) => row(n)).filter((r) => params.ids.includes(r.id));
      return { result: { messages: kept } };
    }
    return inner(method, params);
  };

  const app = await open("../../../App.tsx", {
    modules: fake.modules, width: 1280, height: 820, platform: "linux",
    storage: { "omamail.settings": JSON.stringify({ unifiedMailboxes: false }) },
  });
  await app.waitFor("text:Subject 1");
  await app.press("id:message-row-0");
  await app.waitFor("id:reader-actions");
  await app.keyboard.press("u");
  await app.waitFor("text:select");

  // The list reloads without the opened row. The selection still names it, so
  // the cursor keeps pointing at an id no row holds.
  const lists = fake.log.filter((c) => c.method === "imap.list").length;
  fresh = [2, 3];
  await app.keyboard.press("f5");
  await app.waitUntil(() => fake.log.filter((c) => c.method === "imap.list").length > lists);
  await app.waitFor("text:Subject 2");

  await app.keyboard.press("ctrl+shift+s");
  await app.wait(500);
  // Not row 2 (the row that slid under the cursor) and not the gone row; and
  // no refusal is shown, because the list has nothing to act on.
  expect(exported(fake.log)).toEqual([]);
  expect(app.texts().some((text) => text.includes("mailbox has changed") || text.includes("Could not save"))).toBe(false);
});
