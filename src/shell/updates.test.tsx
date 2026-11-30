// Updates in this private build: nsh.json has no "updater" block, the app
// never asks NSH's updater, and no "Check for Updates..." row is offered in
// the app menu or Settings (updates.ts). The updater is a stand-in that
// records each call; nothing is downloaded.
import { expect, open, test } from "nsh/test";
import { guardNative } from "../testing/previewGuard";
import { UPDATES_ENABLED } from "./updates";

type Prompt = { quiet?: boolean | null } | null | undefined;

function updater(prompts: Prompt[]) {
  return { "nsh/updater": { promptForUpdate: (options: Prompt) => void prompts.push(options) } };
}

function backend() {
  return {
    "omamail-native": {
      "Backend.request": (method: string) =>
        method === "accounts.read"
          ? { result: { revision: "r1", registry: { version: 1, accounts: [], activeId: "" } } }
          : { result: null },
      "Backend.nextEvent": () => null,
      "Backend.shutdown": () => undefined,
      "Backend.os": () => "linux",
      "Backend.launchMailto": null,
      "Backend.readConfig": (name: string) => name === "analytics.json" ? "false" : null,
      "Backend.writeConfig": () => undefined,
    },
  };
}

test("the private build has updates switched off", () => {
  expect(UPDATES_ENABLED).toBe(false);
});

test("the app does not look for an update at launch", async () => {
  const prompts: Prompt[] = [];
  const app = await open("../../App.tsx", { modules: { ...backend(), ...updater(prompts) }, width: 1280, height: 820 });
  await app.waitFor("status-bar");
  expect(prompts.length).toBe(0);
});

test("the desktop app menu offers no Check for Updates...", async () => {
  const prompts: Prompt[] = [];
  const guard = guardNative();
  const app = await open("./fixtures/MenuApp.tsx", {
    width: 800,
    height: 600,
    platform: "linux",
    modules: { ...guard.modules, ...updater(prompts) },
  });
  await app.press("label:Menu");
  // Quit is desktop-only too: its row shows this is the desktop menu.
  await app.waitFor("id:app-menu-quit");
  expect(app.shows("id:app-menu-updates")).toBe(false);
  expect(prompts.length).toBe(0);
  guard.assertNoCalls();
});

test("Settings shows the version and says the build does not update itself", async () => {
  const prompts: Prompt[] = [];
  const app = await open("../../App.tsx", { modules: { ...backend(), ...updater(prompts) }, width: 1280, height: 820 });
  await app.waitFor("status-bar");
  await app.press("label:Menu");
  await app.press("id:app-menu-settings");
  await app.waitFor("id:settings-version-label");
  expect(app.shows("id:settings-check-updates")).toBe(false);
  expect(app.shows("text:This private build does not update itself; new versions come from rebuilding it.")).toBe(true);
  expect(prompts.length).toBe(0);
});
