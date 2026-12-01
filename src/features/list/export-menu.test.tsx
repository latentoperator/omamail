// "Save as .eml" in the message list: the row menu's two rows and Ctrl+Shift+S.
// A stand-in backend holds one IMAP mailbox; what the app asks it to export is
// what these tests read, so nothing here touches a real account or a real file.
// The last three tests open the row menu alone (fixture/RowMenuFixture.tsx),
// where a target that has left the list can be arranged exactly.
import { expect, open, test } from "nsh/test";

const ACCOUNT = { email: "jane@example.com", provider: "imap", label: "Jane" };
const NOW = Date.now();

function resource(n: number) {
  return {
    id: `${n}:INBOX`, subject: `Subject ${n}`, snippet: `Snippet ${n}`, dateMs: NOW - n * 60000,
    from: { name: `Sender ${n}`, email: `s${n}@example.com` }, unread: false, labelIds: ["INBOX"],
    incarnation: "1",
  };
}

type Call = { method: string; params: any };

/** What the stand-in backend has been asked. */
interface Fake {
  log: Call[];
  /** The folder the picker answers with; null cancels. */
  folder: string | null;
}

function backend(fake: Fake) {
  const rows = [1, 2, 3].map(resource);
  return {
    modules: {
      "omamail-native": {
        "Backend.request": (method: string, params: any) => {
          fake.log.push({ method, params });
          switch (method) {
            case "accounts.read":
              return { result: { revision: "r1", registry: { version: 1, accounts: [ACCOUNT], activeId: "" } } };
            case "imap.list":
              return { result: { page: { ids: rows.map((r) => r.id), nextPageToken: "", estimate: rows.length } } };
            case "imap.messages":
              return { result: { messages: rows.filter((r) => params.ids.includes(r.id)) } };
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
        "Backend.nextEvent": () => null,
        "Backend.shutdown": () => undefined,
        "Backend.os": () => "linux",
        "Backend.readConfig": (name: string) => (name === "analytics.json" ? "false" : null),
        "Backend.writeConfig": () => undefined,
        // E4's two desktop capabilities: the folder the test chose, no dialog.
        "pickExportFolder": () => fake.folder,
        "openExportFolder": () => undefined,
      },
    },
  };
}

type Options = { platform?: "linux" | "macos" };

async function start(options: Options = {}) {
  const fake: Fake = { log: [], folder: null };
  const { modules } = backend(fake);
  const app = await open("../../../App.tsx", {
    modules, width: 1280, height: 820, platform: options.platform ?? "linux",
  });
  await app.waitFor("text:Subject 3");
  return { app, fake, log: fake.log };
}

const exported = (log: Call[]) => log.filter((c) => c.method === "mail.exportEml");

// ------------------------------------------------------------ the whole list

test("the row menu saves the right-clicked message, never the ticked rows", async () => {
  const { app, log } = await start();
  // Cursor on Subject 1 (j opens it; Escape comes back to the list) and ticked.
  await app.keyboard.press("j");
  await app.keyboard.press("escape");
  await app.keyboard.press("x");
  await app.waitFor("text:1 selected");
  // Right-click another row: the menu is about that one message only.
  await app.rightClick("id:message-row-1");
  await app.waitFor("text:Save as .eml");
  await app.press("text:Save as .eml");
  await app.waitUntil(() => exported(log).length === 1);
  expect(exported(log)[0].params).toEqual({ account: "imap:jane@example.com", id: "2:INBOX", suggestedName: "Subject 2", incarnation: "1" });
});

test("a ticked selection gets no export row, since one press could only save one message", async () => {
  const { app, log } = await start();
  await app.keyboard.press("ctrl+a");
  await app.waitFor("text:3 selected");
  await app.rightClick("id:message-row-1");
  await app.waitFor("text:Move to trash");
  expect(app.shows("text:Save as .eml")).toBe(false);
  expect(app.shows("text:Save as .eml to folder...")).toBe(false);
  expect(exported(log).length).toBe(0);
});

test("Save as .eml to folder... asks for a folder and writes there", async () => {
  const { app, fake, log } = await start();
  fake.folder = "/home/jane/Exports";
  await app.rightClick("id:message-row-0");
  await app.waitFor("text:Save as .eml to folder...");
  await app.press("text:Save as .eml to folder...");
  await app.waitUntil(() => exported(log).length === 1);
  expect(exported(log)[0].params).toEqual({
    account: "imap:jane@example.com", id: "1:INBOX", suggestedName: "Subject 1", incarnation: "1", directory: "/home/jane/Exports",
  });
});

test("cancelling the folder dialog saves nothing", async () => {
  const { app, fake, log } = await start();
  fake.folder = null;
  await app.rightClick("id:message-row-0");
  await app.press("text:Save as .eml to folder...");
  await app.wait(200);
  expect(exported(log).length).toBe(0);
});

test("Ctrl+Shift+S in the list saves the cursor's message", async () => {
  const { app, log } = await start();
  await app.keyboard.press("j");
  await app.keyboard.press("escape");
  await app.keyboard.press("ctrl+shift+s");
  await app.waitUntil(() => exported(log).length === 1);
  expect(exported(log)[0].params).toEqual({ account: "imap:jane@example.com", id: "1:INBOX", suggestedName: "Subject 1", incarnation: "1" });
});

test("Ctrl+Shift+S in the reader saves the message it shows", async () => {
  const { app, log } = await start();
  await app.press("id:message-row-0");
  await app.waitFor("id:reader-actions");
  await app.keyboard.press("ctrl+shift+s");
  await app.waitUntil(() => exported(log).length === 1);
  expect(exported(log)[0].params).toEqual({ account: "imap:jane@example.com", id: "1:INBOX", suggestedName: "Subject 1", incarnation: "1" });
});

test("Ctrl+Shift+S back in the list saves the cursor's row, not the retained reader", async () => {
  // Open row 1, then `u`: the reader stays mounted beside the list (the split
  // view) but the keyboard is back in the list. Shift-click row 2, which is
  // the cursor and a different message from the one the reader retains.
  // Escape is not this path: it clears the retained selection, and the bug
  // needs a reader that is still showing a message the list no longer follows.
  const { app, log } = await start();
  await app.press("id:message-row-0");
  await app.waitFor("id:reader-actions");
  // The reader is the view: the list's own hints (Space selects a row) are not
  // offered. `u` goes back, and the keyboard is in the list again.
  expect(app.shows("text:select")).toBe(false);
  await app.keyboard.press("u");
  await app.waitFor("text:select");
  await app.keyboard.down("shift");
  await app.press("id:message-row-1");
  await app.keyboard.up("shift");
  await app.keyboard.press("ctrl+shift+s");
  await app.waitUntil(() => exported(log).length === 1);
  expect(exported(log)[0].params).toEqual({ account: "imap:jane@example.com", id: "2:INBOX", suggestedName: "Subject 2", incarnation: "1" });
  // The card names the file the backend wrote, so the wrong message would show here too.
  await app.waitFor("text:Saved Subject 2.eml");
});

test("on macOS the row menu offers no Save as .eml", async () => {
  const { app, log } = await start({ platform: "macos" });
  await app.rightClick("id:message-row-0");
  await app.waitFor("text:Move to trash");
  expect(app.shows("text:Save as .eml")).toBe(false);
  expect(app.shows("text:Save as .eml to folder...")).toBe(false);
  expect(exported(log).length).toBe(0);
});

test("on macOS Ctrl+Shift+S refuses before asking the backend for anything", async () => {
  const { app, log } = await start({ platform: "macos" });
  await app.keyboard.press("j");
  await app.keyboard.press("escape");
  await app.keyboard.press("cmd+shift+s");
  await app.waitFor("text:Saving messages as .eml is only available on Linux");
  expect(exported(log).length).toBe(0);
});

// ------------------------------------------------------------ the menu alone

async function openMenu(target: string, provider = "imap") {
  const log: Call[] = [];
  const app = await open("./fixture/RowMenuFixture.tsx", {
    modules: {
      "omamail-native": {
        "Backend.request": (method: string, params: any) => {
          log.push({ method, params });
          if (method === "mail.exportEml") {
            return { result: { path: "/home/jane/Downloads/x.eml", filename: "x.eml", directory: "/home/jane/Downloads/", bytes: 4 } };
          }
          return { result: null };
        },
        "Backend.nextEvent": () => null,
        "Backend.shutdown": () => undefined,
        "Backend.os": () => "linux",
        "pickExportFolder": () => null,
        "openExportFolder": () => undefined,
      },
    },
    width: 420, height: 480, platform: "linux", storage: { "rowMenu.target": target, "rowMenu.provider": provider },
  });
  await app.rightClick("id:row-menu-area");
  return { app, log };
}

test("a menu whose message left the list is inert", async () => {
  // The menu opened for "gone", which the list does not hold: every row is
  // disabled and says why, so a press can save nothing (and never a neighbour).
  const { app, log } = await openMenu("gone");
  await app.waitFor("text:This message is no longer in the list");
  expect(app.shows("text:Save as .eml")).toBe(true);
  // Disabled, as every other row of a stale menu is: a press never lands.
  let pressed = false;
  try {
    await app.press("text:Save as .eml");
    pressed = true;
  } catch {
    pressed = false;
  }
  expect(pressed).toBe(false);
  await app.wait(200);
  expect(exported(log).length).toBe(0);
});

test("the menu alone saves the one message it was opened for", async () => {
  const { app, log } = await openMenu("m1");
  await app.waitFor("text:Save as .eml");
  await app.press("text:Save as .eml");
  await app.waitUntil(() => exported(log).length === 1);
  expect(exported(log)[0].params).toEqual({ account: "fixture", id: "m1", suggestedName: "Subject m1", incarnation: "1" });
});

test("the menu alone offers no export on a provider that cannot serve it", async () => {
  const { app, log } = await openMenu("m1", "gmail");
  await app.waitFor("text:Move to trash");
  expect(app.shows("text:Save as .eml")).toBe(false);
  expect(exported(log).length).toBe(0);
});
