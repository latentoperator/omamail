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
                nativeSummary: { subject },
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
  expect(exported(fake.log)[0].params).toEqual({ account: JANE.id, id: "1:INBOX", suggestedName: "Jane subject" });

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

  const before = exported(fake.log).length;
  await app.press("id:reader-save-eml");
  await app.wait(300);
  expect(exported(fake.log).length).toBe(before);
  // The shortcut routes to the same reader and must be inert too.
  await app.keyboard.press("ctrl+shift+s");
  await app.wait(300);
  expect(exported(fake.log).length).toBe(before);
  // Every request this window made names the account that opened the message:
  // the survivor was never asked for its `1:INBOX`.
  expect(exported(fake.log).map((c) => c.params.account)).toEqual([JANE.id]);
});
