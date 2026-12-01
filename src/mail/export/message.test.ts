// The Save as .eml action, with the accounts, the desktop's picker and the
// backend stood in for: the owner is captured before the dialog and never
// replaced by the account on screen, a cancel saves nothing, one export per
// account runs at a time, and every code becomes a sentence.
import { expect, test } from "nsh/test";
import { exportErrorText, exportMessage, useExportDeps, type ExportDeps, type ExportResult, type ExportTarget } from "./message";

const ALLOWED = { "imap:jane@example.org": "imap", "outlook:jane@example.org": "outlook" };

const TARGET: ExportTarget = { accountId: "imap:jane@example.org", sourceId: "7:INBOX", suggestedName: "Note", incarnation: "42" };

const RESULT: ExportResult = {
  path: "/home/jane/Downloads/Note.eml",
  filename: "Note.eml",
  directory: "/home/jane/Downloads",
  bytes: 128,
};

interface World {
  /** Account id to provider, as the registry holds them now. */
  accounts: Record<string, string>;
  unified: boolean;
  current: string;
}

function harness(world: World, answers: { pick?: string | null | Error; result?: ExportResult | Error } = {}) {
  const calls: unknown[] = [];
  const refused: string[] = [];
  const saved: ExportResult[] = [];
  const state = { picks: 0 };
  const deps: ExportDeps = {
    accounts: {
      find: (id) => (world.accounts[id] ? { id, provider: world.accounts[id] } : null),
      unified: () => world.unified,
      current: () => world.current,
    },
    pickFolder: async () => {
      state.picks += 1;
      if (answers.pick instanceof Error) throw answers.pick;
      return answers.pick === undefined ? null : answers.pick;
    },
    exportEml: async (params) => {
      calls.push(params);
      if (answers.result instanceof Error) throw answers.result;
      return answers.result ?? RESULT;
    },
    reporter: { saved: (result) => saved.push(result), refused: (message) => refused.push(message) },
  };
  useExportDeps(deps);
  return { deps, world, state, calls, refused, saved };
}

function merged(accounts: Record<string, string>, current = ""): World {
  return { accounts: { ...accounts }, unified: true, current };
}

function single(accounts: Record<string, string>, current: string): World {
  return { accounts: { ...accounts }, unified: false, current };
}

test("a save names the captured account and its message, exactly once", async () => {
  const h = harness(merged(ALLOWED));
  const outcome = await exportMessage(TARGET, { chooseFolder: false });
  expect(outcome).toEqual({ status: "saved", result: RESULT });
  expect(h.calls).toEqual([{ account: "imap:jane@example.org", id: "7:INBOX", suggestedName: "Note", incarnation: "42" }]);
  expect(h.saved).toEqual([RESULT]);
  expect(h.refused).toEqual([]);
});

test("the selected row's incarnation travels with the request", async () => {
  const h = harness(merged(ALLOWED));
  await exportMessage({ ...TARGET, incarnation: "42" }, { chooseFolder: false });
  expect(h.calls).toEqual([
    { account: "imap:jane@example.org", id: "7:INBOX", suggestedName: "Note", incarnation: "42" },
  ]);
});

test("an IMAP target without an incarnation asks for nothing, not even a folder", async () => {
  // Core refuses an IMAP export it cannot tie to the selected mailbox, so the
  // app must not ask at all: the same message without its incarnation is inert.
  const h = harness(merged(ALLOWED), { pick: "/home/jane/Exports" });
  for (const chooseFolder of [false, true]) {
    const outcome = await exportMessage(
      { accountId: "imap:jane@example.org", sourceId: "7:INBOX", suggestedName: "Note" },
      { chooseFolder },
    );
    expect(outcome).toMatchObject({ status: "refused", code: "mail_export_message_stale" });
  }
  // The Outlook account rides the same IMAP transport, so it needs one too.
  const outlook = await exportMessage(
    { accountId: "outlook:jane@example.org", sourceId: "9:INBOX" },
    { chooseFolder: false },
  );
  expect(outlook).toMatchObject({ status: "refused", code: "mail_export_message_stale" });
  expect(h.calls).toEqual([]);
  expect(h.state.picks).toBe(0);
  expect(h.refused).toEqual([
    "That message's mailbox has changed since it was read, so nothing was saved",
    "That message's mailbox has changed since it was read, so nothing was saved",
    "That message's mailbox has changed since it was read, so nothing was saved",
  ]);
});

test("a chosen folder is the only destination the request names", async () => {
  const h = harness(merged(ALLOWED), { pick: "/home/jane/Exports" });
  const outcome = await exportMessage({ accountId: "outlook:jane@example.org", sourceId: "9:INBOX", incarnation: "9" }, { chooseFolder: true });
  expect(outcome.status).toBe("saved");
  expect(h.calls).toEqual([
    { account: "outlook:jane@example.org", id: "9:INBOX", suggestedName: "", incarnation: "9", directory: "/home/jane/Exports" },
  ]);
});

test("a cancelled folder picker saves nothing and says nothing", async () => {
  const h = harness(merged(ALLOWED), { pick: null });
  expect(await exportMessage(TARGET, { chooseFolder: true })).toEqual({ status: "cancelled" });
  expect(h.calls).toEqual([]);
  expect(h.refused).toEqual([]);
  expect(h.saved).toEqual([]);
});

test("an account removed while the picker was open refuses, and nothing is saved", async () => {
  const h = harness(merged(ALLOWED), { pick: "/home/jane/Exports" });
  h.deps.pickFolder = async () => {
    delete h.world.accounts["imap:jane@example.org"];
    return "/home/jane/Exports";
  };
  const outcome = await exportMessage(TARGET, { chooseFolder: true });
  expect(outcome).toMatchObject({ status: "refused", code: "mail_account_unknown" });
  expect(h.calls).toEqual([]);
  expect(h.refused).toEqual(["That mailbox is no longer set up, so nothing was saved"]);
});

test("a one-account window that switched while the picker was open refuses rather than sending the other account's message", async () => {
  const h = harness(single({ ...ALLOWED, "gmail:other@gmail.com": "gmail" }, "imap:jane@example.org"));
  h.deps.pickFolder = async () => {
    h.world.current = "gmail:other@gmail.com";
    return "/home/jane/Exports";
  };
  const outcome = await exportMessage(TARGET, { chooseFolder: true });
  expect(outcome).toMatchObject({ status: "refused", code: "export_message_stale" });
  expect(h.calls).toEqual([]);
});

test("an account that cannot export is refused before the dialog opens", async () => {
  for (const provider of ["gmail", "jmap", "hey", "m365"]) {
    const id = provider + ":jane@example.org";
    const h = harness(merged({ [id]: provider }));
    const outcome = await exportMessage({ accountId: id, sourceId: "7:INBOX" }, { chooseFolder: true });
    expect(outcome).toMatchObject({ status: "refused", code: "mail_export_unsupported" });
    expect(h.state.picks).toBe(0);
    expect(h.calls).toEqual([]);
  }
});

test("a capability withdrawn while the picker was open refuses", async () => {
  const h = harness(merged(ALLOWED), { pick: "/home/jane/Exports" });
  h.deps.pickFolder = async () => {
    h.world.accounts["imap:jane@example.org"] = "gmail";
    return "/home/jane/Exports";
  };
  const outcome = await exportMessage(TARGET, { chooseFolder: true });
  expect(outcome).toMatchObject({ status: "refused", code: "mail_export_unsupported" });
  expect(h.calls).toEqual([]);
});

test("one export per account runs at a time; another account may run beside it", async () => {
  const h = harness(merged(ALLOWED));
  let release!: (result: ExportResult) => void;
  const running = new Promise<ExportResult>((resolve) => (release = resolve));
  h.deps.exportEml = async (params) => {
    h.calls.push(params);
    return params.account === "imap:jane@example.org" ? running : RESULT;
  };
  const first = exportMessage(TARGET, { chooseFolder: false });
  const repeated = await exportMessage({ ...TARGET, sourceId: "8:INBOX" }, { chooseFolder: false });
  expect(repeated).toMatchObject({
    status: "refused",
    code: "mail_export_in_flight",
    message: "Already saving a message as .eml",
  });
  expect(h.refused).toEqual(["Already saving a message as .eml"]);
  expect(await exportMessage({ accountId: "outlook:jane@example.org", sourceId: "9:INBOX", incarnation: "9" }, { chooseFolder: false })).toMatchObject({
    status: "saved",
  });
  release(RESULT);
  expect(await first).toMatchObject({ status: "saved" });
  // The account's slot is free again once its export finished.
  expect((await exportMessage(TARGET, { chooseFolder: false })).status).toBe("saved");
  expect(h.calls.length).toBe(3);
});

test("a backend refusal is reported as the sentence its code means", async () => {
  const h = harness(merged(ALLOWED), { result: new Error("mail_export_too_large") });
  const outcome = await exportMessage(TARGET, { chooseFolder: false });
  expect(outcome).toEqual({
    status: "refused",
    code: "mail_export_too_large",
    message: "This message is larger than 25 MB, so it was not saved",
  });
  expect(h.refused).toEqual(["This message is larger than 25 MB, so it was not saved"]);
});

test("a page that cannot ask for a folder says so and saves nothing", async () => {
  const h = harness(merged(ALLOWED), { pick: new Error("export_folder_dialog_failed") });
  const outcome = await exportMessage(TARGET, { chooseFolder: true });
  expect(outcome).toMatchObject({ code: "export_folder_dialog_failed", message: "Choosing a folder is not available here" });
  expect(h.calls).toEqual([]);
});

test("an empty account or message is refused without asking anything", async () => {
  const h = harness(merged(ALLOWED));
  expect(await exportMessage({ accountId: "", sourceId: "7:INBOX" }, { chooseFolder: false })).toMatchObject({
    status: "refused",
    code: "mail_account_unknown",
  });
  expect(await exportMessage({ accountId: "imap:jane@example.org", sourceId: "" }, { chooseFolder: false })).toMatchObject({
    status: "refused",
    code: "mail_export_message_invalid",
  });
  expect(h.calls).toEqual([]);
  expect(h.state.picks).toBe(0);
});

test("a sender's control characters are cleaned out of the filename hint", async () => {
  const h = harness(merged(ALLOWED));
  const outcome = await exportMessage(
    { ...TARGET, suggestedName: "Quarterly\nreport\t\u0000final" },
    { chooseFolder: false },
  );
  expect(outcome.status).toBe("saved");
  expect(h.calls).toEqual([{ account: "imap:jane@example.org", id: "7:INBOX", suggestedName: "Quarterly report final", incarnation: "42" }]);
});

test("the transport's own params refusal is said in words, not its raw text", async () => {
  const h = harness(merged(ALLOWED), { pick: "/home/jane/Ex ports", result: new Error("Invalid params") });
  const outcome = await exportMessage(TARGET, { chooseFolder: true });
  expect(outcome).toMatchObject({ code: "invalid_params", message: "That folder is not one this can save to" });
});

test("every code the backend and the desktop report has its own sentence", () => {
  const sentences: Record<string, string> = {
    mail_export_too_large: "This message is larger than 25 MB, so it was not saved",
    mail_export_message_missing: "That message is no longer on the server",
    mail_export_message_invalid: "That message cannot be saved as .eml",
    mail_export_message_stale: "That message's mailbox has changed since it was read, so nothing was saved",
    mail_export_incomplete: "The mail server sent an incomplete message, so nothing was saved",
    mail_export_fetch_failed: "The mail server could not send the message, so nothing was saved",
    mail_export_in_flight: "Already saving a message as .eml",
    mail_export_directory_invalid: "That folder is not one this can save to",
    mail_export_unsupported: "This mailbox cannot save messages as .eml",
    mail_export_platform_unsupported: "Saving messages as .eml is only available on Linux",
    request_cancelled: "Saving the message as .eml was cancelled",
    request_timed_out: "The mail server did not answer in time, so nothing was saved",
    mail_account_unknown: "That mailbox is no longer set up, so nothing was saved",
    export_message_stale: "That message is no longer on screen, so nothing was saved",
    export_folder_unavailable: "Choosing a folder is not available on this platform",
    export_folder_dialog_failed: "Choosing a folder is not available here",
    export_folder_invalid: "That is not an existing folder",
    export_not_recorded: "That folder could not be opened",
    export_missing: "That folder could not be opened",
    export_refused: "That folder could not be opened",
    open_failed: "That folder could not be opened",
    invalid_params: "That folder is not one this can save to",
  };
  for (const [code, sentence] of Object.entries(sentences)) expect(exportErrorText(code)).toBe(sentence);
  // A failed write names the folder it tried when one was chosen.
  expect(exportErrorText("mail_export_write_failed", "/home/jane/Exports")).toBe(
    "Could not write the .eml file to /home/jane/Exports",
  );
  expect(exportErrorText("mail_export_write_failed")).toBe("Could not write the .eml file to Downloads");
  // An unknown code never reaches a person as itself.
  expect(exportErrorText("something_else")).toBe("Could not save the message as .eml");
});
