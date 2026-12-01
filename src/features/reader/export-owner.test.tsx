// Save as .eml when the account registry changes under the open message.
//
// Two IMAP mailboxes hold the same folder and UID (`1:INBOX`). The fake
// registry drops the first account on an `accounts.changed` notification and
// answers the next `accounts.read` with the survivor only, which is the state
// a removal in Settings leaves behind: `app.setAccounts` then makes the
// survivor current without clearing the selection. An export target that
// resolved the open id again at request time would send the survivor's bytes
// under the first message's subject, so the assertions are that Save asks for
// nothing at all once the owning account is gone — from the button and from
// the shortcut — and that it did ask, for the right account, while it was set
// up.
import { expect, open, test } from "nsh/test";

const JANE = { id: "imap:jane@example.com", email: "jane@example.com", provider: "imap", label: "Jane" };
const SAM = { id: "imap:sam@example.net", email: "sam@example.net", provider: "imap", label: "Sam" };
const NOW = Date.now();

/** The one message each mailbox holds: the same folder and UID in both. */
function row(subject: string) {
  return {
    id: "1:INBOX", subject, snippet: subject, dateMs: NOW - 60000,
    from: { name: "Sender", email: "sender@example.com" }, unread: false, labelIds: ["INBOX"],
    incarnation: "1",
  };
}

type Call = { method: string; params: any };

function backend() {
  const log: Call[] = [];
  const events: any[] = [];
  const state = { janeSetUp: true, reads: 0 };
  const registry = () => ({
    version: 1,
    activeId: state.janeSetUp ? JANE.id : SAM.id,
    accounts: state.janeSetUp ? [JANE, SAM] : [SAM],
  });
  const rowsFor = (accountId: string) => [row(accountId === JANE.id ? "Jane subject" : "Sam subject")];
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
          case "reader.open": {
            const subject = params?.accountId === JANE.id ? "Jane subject" : "Sam subject";
            return {
              result: {
                nativeContent: { body: { text: "Body", source: "text", bodyDirection: "ltr" }, attachments: [] },
                nativeSummary: { subject, incarnation: "1" },
                nativeRender: null,
                hasHtml: false,
              },
            };
          }
          case "mail.exportEml": {
            const filename = String(params?.suggestedName ?? "message") + ".eml";
            const directory = String(params?.directory ?? "/home/jane/Downloads/");
            return { result: { path: directory + filename, filename, directory, bytes: 12 } };
          }
          default:
            return { result: null };
        }
      },
      // The notification pump asks for one event; the test queues the registry
      // change and the next request restarts the pump, as a backend event does.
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
    /** Jane is removed from the registry: Sam survives, with the same UID. */
    removeJane() {
      state.janeSetUp = false;
      events.push({ method: "accounts.changed", params: { revision: "r2" } });
    },
  };
}

const exported = (log: Call[]) => log.filter((c) => c.method === "mail.exportEml");

test("a registry refresh that drops the open message's account leaves Save as .eml inert", async () => {
  const fake = backend();
  const app = await open("../../../App.tsx", {
    modules: fake.modules, width: 1280, height: 820, platform: "linux",
    storage: { "omamail.settings": JSON.stringify({ unifiedMailboxes: false }) },
  });
  await app.waitFor("text:Jane subject");
  await app.press("id:message-row-0");
  await app.waitFor("id:reader-actions");

  // The observer works: while Jane is set up, the button asks for her message.
  await app.press("id:reader-save-eml");
  await app.waitUntil(() => exported(fake.log).length === 1);
  expect(exported(fake.log)[0].params).toEqual({ account: JANE.id, id: "1:INBOX", suggestedName: "Jane subject", incarnation: "1" });

  // A registry refresh removes Jane; Sam (IMAP, the same `1:INBOX`) is current.
  const reads = fake.reads();
  fake.removeJane();
  await app.keyboard.press("f5");
  await app.waitUntil(() => fake.reads() > reads);
  await app.waitUntil(() => fake.log.some((c) => c.method === "imap.list" && c.params.accountId === SAM.id));

  // The reader still shows Jane's message: nothing closed it or moved the list
  // off the id, so only the bound owner can tell the two apart.
  expect(app.shows("id:reader-save-eml")).toBe(true);
  expect(app.shows("text:Jane subject")).toBe(true);

  await app.press("id:reader-save-eml");
  await app.wait(300);
  await app.keyboard.press("ctrl+shift+s");
  await app.wait(300);
  // Neither trigger added a request, and the only request this window made is
  // the one save before the refresh: Jane's message, never the survivor's
  // `1:INBOX` under Jane's subject.
  expect(exported(fake.log).map((c) => c.params)).toEqual([
    { account: JANE.id, id: "1:INBOX", suggestedName: "Jane subject", incarnation: "1" },
  ]);
});

test("a refresh that redelivers the open id under a new incarnation leaves the reader on the one it read", async () => {
  // The reader read this message under incarnation 1. A later list refresh
  // reports the same folder and UID under incarnation 2, as a recreated
  // mailbox does: the reader still shows the bytes read before the reset, so
  // its request must name 1 (core refuses it as stale) and never adopt 2 from
  // the row the list now holds. The list's own shortcut, which acts on the row
  // on screen, names the refreshed row instead.
  const state = { incarnation: "1", servedFresh: 0 };
  const log: Call[] = [];
  const messages = () => [{
    id: "1:INBOX", subject: "Jane subject", snippet: "Jane subject", dateMs: NOW - 60000,
    from: { name: "Sender", email: "sender@example.com" }, unread: false, labelIds: ["INBOX"],
    incarnation: state.incarnation,
  }];
  const modules = {
    "omamail-native": {
      "Backend.request": (method: string, params: any) => {
        log.push({ method, params });
        switch (method) {
          case "accounts.read":
            return { result: { revision: "r1", registry: { version: 1, activeId: JANE.id, accounts: [JANE] } } };
          case "imap.list":
            return { result: { page: { ids: ["1:INBOX"], nextPageToken: "", estimate: 1 } } };
          case "imap.messages": {
            if (state.incarnation === "2") state.servedFresh++;
            return { result: { messages: params.ids.includes("1:INBOX") ? messages() : [] } };
          }
          case "message.summaries":
            return { result: { summaries: params.messages } };
          case "reader.open":
            return {
              result: {
                nativeContent: { body: { text: "Body", source: "text", bodyDirection: "ltr" }, attachments: [] },
                // The read that produced what is on screen: incarnation 1.
                nativeSummary: { subject: "Jane subject", incarnation: "1" },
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
      "Backend.nextEvent": () => null,
      "Backend.shutdown": () => undefined,
      "Backend.os": () => "linux",
      "Backend.readConfig": (name: string) => (name === "analytics.json" ? "false" : null),
      "Backend.writeConfig": () => undefined,
      "pickExportFolder": () => null,
      "openExportFolder": () => undefined,
    },
  };
  const app = await open("../../../App.tsx", {
    modules, width: 1280, height: 820, platform: "linux",
    storage: { "omamail.settings": JSON.stringify({ unifiedMailboxes: false }) },
  });
  await app.waitFor("text:Jane subject");
  await app.press("id:message-row-0");
  await app.waitFor("id:reader-actions");

  // The mailbox is recreated: the same id now carries incarnation 2.
  state.incarnation = "2";
  await app.keyboard.press("f5");
  await app.waitUntil(() => state.servedFresh > 0);
  // The reader still shows the message it read, so only its bound incarnation
  // can tell the two mailboxes apart.
  expect(app.shows("text:Jane subject")).toBe(true);

  await app.press("id:reader-save-eml");
  await app.waitUntil(() => exported(log).length === 1);
  await app.keyboard.press("ctrl+shift+s");
  await app.waitUntil(() => exported(log).length === 2);
  expect(exported(log).map((c) => c.params)).toEqual([
    { account: JANE.id, id: "1:INBOX", suggestedName: "Jane subject", incarnation: "1" },
    { account: JANE.id, id: "1:INBOX", suggestedName: "Jane subject", incarnation: "1" },
  ]);

  // Back in the list, the cursor's row is the refreshed one: the list route
  // names the row the person can see, not the reader's older observation.
  await app.keyboard.press("u");
  await app.keyboard.press("ctrl+shift+s");
  await app.waitUntil(() => exported(log).length === 3);
  expect(exported(log)[2].params).toEqual({
    account: JANE.id, id: "1:INBOX", suggestedName: "Jane subject", incarnation: "2",
  });
});

/** The first fake, with `reader.open` answering the cached read under
 * incarnation 1 and the live read as `live` says (or not at all). */
function cachedThenLive(live: "unversioned" | "fails") {
  const fake = backend();
  const mod = fake.modules["omamail-native"] as any;
  const original = mod["Backend.request"];
  mod["Backend.request"] = (method: string, params: any) => {
    if (method !== "reader.open") return original(method, params);
    fake.log.push({ method, params });
    if (params?.cacheOnly !== true && live === "fails") return { error: { code: -1, message: "offline" } };
    const cached = params?.cacheOnly === true;
    const text = cached ? "Cached body" : "Live body without a version";
    return {
      result: {
        nativeContent: { body: { text, source: "text", bodyDirection: "ltr" }, attachments: [] },
        nativeSummary: cached ? { subject: "Jane subject", incarnation: "1" } : { subject: "Jane subject" },
        nativeRender: null,
        hasHtml: false,
      },
    };
  };
  return fake;
}

test("a live read without an incarnation does not inherit the cached read's", async () => {
  // The cached answer was read under incarnation 1; the live answer that
  // replaces its body observed none. The bytes on screen are the live ones, so
  // there is no incarnation to compare and Save asks for nothing at all, from
  // the button or the shortcut.
  const fake = cachedThenLive("unversioned");
  const app = await open("../../../App.tsx", {
    modules: fake.modules, width: 1280, height: 820, platform: "linux",
    storage: { "omamail.settings": JSON.stringify({ unifiedMailboxes: false }) },
  });
  await app.waitFor("text:Jane subject");
  await app.press("id:message-row-0");
  await app.waitFor("text:Live body without a version");
  expect(fake.log.filter((c) => c.method === "reader.open").map((c) => c.params.cacheOnly)).toEqual([true, false]);

  await app.press("id:reader-save-eml");
  await app.wait(300);
  await app.keyboard.press("ctrl+shift+s");
  await app.wait(300);
  expect(exported(fake.log)).toEqual([]);
});

test("a cached read with an incarnation still saves when the live read fails", async () => {
  // The control for the test above: with the cached bytes on screen and no
  // live answer applied, the cached read's own incarnation travels.
  const fake = cachedThenLive("fails");
  const app = await open("../../../App.tsx", {
    modules: fake.modules, width: 1280, height: 820, platform: "linux",
    storage: { "omamail.settings": JSON.stringify({ unifiedMailboxes: false }) },
  });
  await app.waitFor("text:Jane subject");
  await app.press("id:message-row-0");
  await app.waitFor("text:Cached body");
  await app.waitUntil(() => fake.log.filter((c) => c.method === "reader.open").length === 2);

  await app.press("id:reader-save-eml");
  await app.waitUntil(() => exported(fake.log).length === 1);
  expect(exported(fake.log)[0].params).toEqual({
    account: JANE.id, id: "1:INBOX", suggestedName: "Jane subject", incarnation: "1",
  });
});
