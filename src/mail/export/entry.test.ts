// Where Save as .eml is offered: the provider's bytes and the desktop that
// writes the file, in one table (src/mail/export/entry.ts).
import { expect, test } from "nsh/test";
import { exportEntryAllowed, exportsWritable } from "./entry";

test("Save as .eml is offered for IMAP and Outlook, and for no other provider", () => {
  for (const provider of ["imap", "outlook", "IMAP", "Outlook"]) {
    expect(exportEntryAllowed(provider, "linux", true, false)).toBe(true);
  }
  // Gmail, JMAP, HEY, Microsoft 365's Graph path and an unknown provider all
  // lack exact server bytes, so the row must not appear at all.
  for (const provider of ["gmail", "jmap", "hey", "m365", "graph", ""]) {
    expect(exportEntryAllowed(provider, "linux", true, false)).toBe(false);
  }
  expect(exportEntryAllowed("gmail", "linux", true, false)).toBe(false);
});

test("Save as .eml is offered only on a Linux desktop that is not touch", () => {
  for (const os of ["macos", "windows", "ios", "android", "web"]) {
    expect(exportsWritable(os, true, false)).toBe(false);
    expect(exportEntryAllowed("imap", os, true, false)).toBe(false);
  }
  // A Linux phone reports itself as a desktop; the touch screen still hides it.
  expect(exportsWritable("linux", true, true)).toBe(false);
  expect(exportsWritable("linux", false, false)).toBe(false);
  expect(exportsWritable("linux", true, false)).toBe(true);
});
