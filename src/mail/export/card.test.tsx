// The Saved card, on the real Toaster: it names the file and folder the
// backend wrote, stays above the reader's bottom toolbar, opens the folder of
// that exact file, and replaces, dismisses or times out (holding while the
// pointer rests on it).
import { expect, open, test } from "nsh/test";

const APP = "./fixtures/SavedCardApp.tsx";
const OPTIONS = { width: 720, height: 480, platform: "macos" as const, clock: {} };
const CARD = "id:toast-eml-saved";

test("a save names the file and the folder, above the reader's toolbar", async () => {
  const app = await open(APP, OPTIONS);
  await app.press("id:save-one");
  await app.waitFor("text:Saved Project update (2).eml");
  // The name the backend wrote, not the subject, and the folder beside it.
  expect(app.count("text:in /home/jane/Downloads")).toBe(1);
  const card = app.layout(CARD)!;
  const toolbar = app.layout("id:reader-toolbar")!;
  expect(card.y + card.height <= toolbar.y).toBe(true);
  expect(card.y >= 0 && card.x >= 0).toBe(true);
  // The state is said in words, not only drawn in a colour.
  expect(app.texts().some((text) => text.startsWith("Saved "))).toBe(true);
});

test("a second save replaces the first card", async () => {
  const app = await open(APP, OPTIONS);
  await app.press("id:save-one");
  await app.waitFor("text:Saved Project update (2).eml");
  await app.press("id:save-two");
  await app.waitFor("text:Saved Note.eml");
  await app.clock!.runFor(500);
  expect(app.count("text:Saved Project update (2).eml")).toBe(0);
  expect(app.count("text:in /home/jane/Documents/Exports")).toBe(1);
});

test("dismiss and Open folder both close it, and the token asked for is the export's", async () => {
  const app = await open(APP, OPTIONS);
  await app.press("id:save-one");
  await app.waitFor(CARD);
  await app.press("id:toast-eml-saved-close");
  await app.clock!.runFor(500);
  expect(app.shows(CARD)).toBe(false);

  await app.press("id:save-two");
  await app.waitFor(CARD);
  await app.press("id:toast-eml-saved-action");
  await app.clock!.runFor(500);
  // Open folder names the reference the backend pinned, never the shown path.
  expect(app.texts()).toContain("token-two");
  expect(app.texts()).not.toContain("/home/jane/Documents/Exports/Note.eml");
  expect(app.shows(CARD)).toBe(false);
});

test("an evicted token says the folder cannot be opened and opens nothing", async () => {
  const app = await open(APP, OPTIONS);
  await app.press("id:save-evicted");
  await app.waitFor(CARD);
  await app.press("id:toast-eml-saved-action");
  // The existing refusal sentence, not a code, and no launcher call: the
  // desktop's stand-in records only the opens it accepted, so no token shows.
  await app.waitFor("text:That folder could not be opened");
  await app.clock!.runFor(500);
  expect(app.texts().some((text) => text.includes("token-"))).toBe(false);
  expect(app.shows(CARD)).toBe(false);
});

test("it stays eight seconds, and the pointer holds it", async () => {
  const app = await open(APP, OPTIONS);
  await app.press("id:save-one");
  await app.waitFor(CARD);
  await app.hover(CARD);
  await app.clock!.runFor(9000);
  expect(app.shows(CARD)).toBe(true);
  await app.hover("id:save-one");
  // Still there at 7.9 seconds (a default six-second toast would be gone).
  await app.clock!.runFor(7900);
  expect(app.shows(CARD)).toBe(true);
  await app.clock!.runFor(400);
  expect(app.shows(CARD)).toBe(false);
});
