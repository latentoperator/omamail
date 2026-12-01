// Save one message out as a private `.eml` file, and say where it went.
//
// The Qt client's MessageActions.exportEmlFor rules, kept: the owner is read
// before anything can wait (the folder dialog), the request names that account
// rather than whichever one the window shows when the dialog answers, and the
// owner, its capability and the message's account are checked again afterwards.
// The backend makes the same refusal itself (`ExportRequest.account` is read
// from the registry and never falls back to the active account), so the two
// agree; this module's job is to not ask at all when the answer is known.
//
// The Saved card is this module's notice (`showSavedCard`): the ui Toaster's
// success toast, which the shell lifts over the reader's bottom bar, naming the
// file the backend actually wrote — it can carry a " (2)" the subject did not —
// and the folder, in plain text. A failure is the same toast as an error, with
// the sentence saying what happened, so neither state rests on colour alone.
import { dismissToast, toast } from "../../ui";
import { app } from "../../app/store";
import { call } from "../../backend/client";
import { capabilitiesOf } from "../list/providers/facts";
import { errorCode } from "../list/providers/shared";
import { chooseExportFolder, openExportFolder } from "./folder";

/** The message to save, and the account that owned it when the action began. */
export interface ExportTarget {
  /** The account that owned the message: read before the first async step. */
  accountId: string;
  /** That account's own id for the message (a UID and folder, a JMAP id, ...). */
  sourceId: string;
  /** The subject, for the filename hint. Sender-controlled: Rust reduces it. */
  suggestedName?: string;
  /** The mailbox incarnation (IMAP UIDVALIDITY) the selected message was read
   * under: the row's own observation, never a newer folder record. IMAP export
   * requires it; other providers ignore it. */
  incarnation?: string;
}

/** What the backend wrote (`mail.exportEml`'s result). */
export interface ExportResult {
  path: string;
  filename: string;
  directory: string;
  bytes: number;
  /** Opaque, unguessable name for the live references the writer pinned; the
   * only thing Open folder accepts. Never shown to the person. */
  exportToken?: string;
}

/** What the action did: the file, a cancel, or why nothing was saved. */
export type ExportOutcome =
  | { status: "saved"; result: ExportResult }
  | { status: "cancelled" }
  | { status: "refused"; code: string; message: string };

export interface ExportOptions {
  /** Ask for the folder first; a cancel saves nothing at all. */
  chooseFolder: boolean;
}

/** `mail.exportEml`'s params, as core's `ExportRequest` reads them. */
export interface ExportRequestParams {
  account: string;
  id: string;
  suggestedName: string;
  /** A chosen folder; left out, the backend writes to Downloads. */
  directory?: string;
  /** The selected message's mailbox incarnation (IMAP requires it). */
  incarnation?: string;
}

/** The accounts the window has now, read-only. */
export interface ExportAccounts {
  /** The account by id now, or null when it is no longer set up. */
  find(id: string): { id: string; provider: string } | null;
  /** A merged list keeps every account's ids valid; a single-account window does not. */
  unified(): boolean;
  /** The account the window shows now ("" in a merged list). */
  current(): string;
}

/** Everything the action touches outside itself, in the shape a test stands in for. */
export interface ExportDeps {
  accounts: ExportAccounts;
  /** E4's picker: the chosen absolute folder, or null when the user cancelled. */
  pickFolder(): Promise<string | null>;
  /** One `mail.exportEml` call. */
  exportEml(params: ExportRequestParams): Promise<ExportResult>;
  /** What the person is told: the Saved card, or the sentence a failure needs. */
  reporter: { saved(result: ExportResult): void; refused(message: string, code: string): void };
}

const PRODUCTION: ExportDeps = {
  accounts: {
    find: (id) => {
      const account = app.accounts().find((one) => one.id === id);
      return account ? { id: account.id, provider: account.provider } : null;
    },
    unified: () => app.unified(),
    current: () => app.accountId(),
  },
  pickFolder: chooseExportFolder,
  exportEml: (params) => call<ExportResult>("mail.exportEml", params),
  reporter: {
    saved: (result) => showSavedCard(result),
    refused: (message, code) => showExportFailure(message, code),
  },
};

let deps: ExportDeps | null = null;

/** Points the action at stand-ins (tests only, like `useExportFolderNative`). */
export function useExportDeps(standIn: ExportDeps | null): void {
  deps = standIn;
}

/** Accounts with an export running: one at a time, as the backend also holds. */
const inFlight = new Set<string>();

/**
 * Saves one message as `.eml`, optionally into a folder the person picks.
 *
 * The account is captured before the folder dialog opens and every request
 * names it, so a switch while the dialog is open can only refuse — never send
 * another account's message. Nothing is saved when the dialog is cancelled,
 * when the account is gone, when it no longer holds this message, when an IMAP
 * target carries no mailbox incarnation, or when it cannot export (a provider
 * without `emlExport`, a desktop this cannot write on). A second trigger for
 * the same account reports that it is already saving rather than starting a
 * second file.
 */
export async function exportMessage(target: ExportTarget, options: ExportOptions): Promise<ExportOutcome> {
  const where = deps ?? PRODUCTION;
  const accountId = String(target?.accountId ?? "");
  const sourceId = String(target?.sourceId ?? "");
  const incarnation = String(target?.incarnation ?? "").trim();
  // A missing owner is a missing mailbox, not a bad message.
  if (accountId === "") return refuse(where, "mail_account_unknown");
  if (sourceId === "") return refuse(where, "mail_export_message_invalid");
  // Read now, before the dialog can wait.
  const owner = where.accounts.find(accountId);
  if (!owner) return refuse(where, "mail_account_unknown");
  if (!capabilitiesOf(owner.provider).emlExport) return refuse(where, "mail_export_unsupported");
  // IMAP proves the fetched UID still names the message the person selected by
  // comparing the mailbox incarnation the row or read observed. Without one
  // there is nothing to compare, so nothing is asked — not even the folder.
  if (capabilitiesOf(owner.provider).emlIncarnation && incarnation === "") {
    return refuse(where, "mail_export_message_stale");
  }
  if (inFlight.has(accountId)) return refuse(where, "mail_export_in_flight");
  inFlight.add(accountId);
  try {
    let directory: string | undefined;
    if (options?.chooseFolder === true) {
      try {
        const picked = await where.pickFolder();
        // A cancel is not a failure and starts nothing.
        if (picked === null) return { status: "cancelled" };
        directory = picked;
      } catch (error) {
        return refuse(where, codeOf(error));
      }
      // The dialog waited: read the registry again rather than trusting the
      // capture. A removed account, a moved message or a withdrawn capability
      // refuses here, and no other account takes its place.
      const still = where.accounts.find(accountId);
      if (!still) return refuse(where, "mail_account_unknown");
      if (!where.accounts.unified() && where.accounts.current() !== accountId) return refuse(where, "export_message_stale");
      if (!capabilitiesOf(still.provider).emlExport) return refuse(where, "mail_export_unsupported");
    }
    try {
      const result = await where.exportEml({
        account: accountId,
        id: sourceId,
        // The hint only names a file; a subject with a control character would
        // make the backend refuse the whole request, so it is cleaned here.
        suggestedName: hint(target?.suggestedName),
        ...(incarnation === "" ? {} : { incarnation }),
        ...(directory === undefined ? {} : { directory }),
      });
      where.reporter.saved(result);
      return { status: "saved", result };
    } catch (error) {
      return refuse(where, codeOf(error), directory ?? "");
    }
  } finally {
    inFlight.delete(accountId);
  }
}

/** The Saved card's toast id: a second save replaces the first, never stacks. */
export const SAVED_CARD_ID = "eml-saved";
/** How long the card stays: long enough to read a path and reach Open folder. */
export const SAVED_CARD_TIMEOUT = 8000;

/**
 * Says that a save finished and where the file went: the name the backend
 * wrote, then its folder, both plain text. "Open folder..." asks E4's opener
 * for this export's own path (never a directory the card invents) and then the
 * card goes; the close button dismisses it, and eight seconds take it away
 * unless the pointer is holding it.
 */
export function showSavedCard(result: ExportResult): string {
  const path = String(result?.path ?? "");
  const saved = splitPath(path);
  const name = String(result?.filename ?? "").trim() || saved.name;
  const folder = String(result?.directory ?? "").trim() || saved.folder;
  // The token names the writer's live references; the path is only shown.
  const token = String(result?.exportToken ?? "");
  // A failure from an earlier attempt is no longer true.
  dismissToast(FAILURE_CARD_ID);
  return toast({
    id: SAVED_CARD_ID,
    kind: "success",
    title: "Saved " + (name !== "" ? name : "the message as .eml"),
    description: folder !== "" ? "in " + folder : undefined,
    timeout: SAVED_CARD_TIMEOUT,
    action: token !== "" ? { label: "Open folder...", onAction: () => void openSavedFolder(token) } : undefined,
  });
}

/** The failure notice's toast id: a later failure replaces the one before it. */
const FAILURE_CARD_ID = "eml-export-failed";

/**
 * Says why nothing was saved, in the words the code means. A refusal the person
 * can simply retry past ("already saving", a message that has since left the
 * screen) is a warning that goes by itself; a real failure stays until it is
 * read and dismissed.
 */
export function showExportFailure(message: string, code = ""): string {
  const retryable = code === "mail_export_in_flight" || code === "export_message_stale";
  return toast({ id: FAILURE_CARD_ID, title: message, kind: retryable ? "warning" : "error" });
}

/** Opens the folder of the file this export wrote, or says why it could not. */
async function openSavedFolder(token: string): Promise<void> {
  try {
    await openExportFolder(token);
  } catch (error) {
    showExportFailure(exportErrorText(codeOf(error)));
  }
}

/**
 * A short, accurate sentence for each code the backend and the desktop report.
 * The codes are stable (`core/src/mail/export.rs`, `export_folder.rs`); an
 * unknown one is the plain failure, never the code itself.
 */
const EXPORT_ERRORS: Record<string, string> = {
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
  // The JSON-RPC layer's own refusal of the params: after the name hint is
  // cleaned above, the chosen folder is the only thing left that can cause it.
  invalid_params: "That folder is not one this can save to",
};

/** The sentence for `code`; `directory` names the folder a write failed into. */
export function exportErrorText(code: string, directory = ""): string {
  const key = String(code ?? "");
  if (key === "mail_export_write_failed") {
    return directory !== "" ? "Could not write the .eml file to " + directory : "Could not write the .eml file to Downloads";
  }
  return EXPORT_ERRORS[key] ?? "Could not save the message as .eml";
}

function refuse(where: ExportDeps, code: string, directory = ""): ExportOutcome {
  const message = exportErrorText(code, directory);
  where.reporter.refused(message, code);
  return { status: "refused", code, message };
}

/** The stable code a rejection carries, as the transport reports it. */
function codeOf(error: unknown): string {
  const code = errorCode(error).trim();
  // The JSON-RPC layer words a params refusal itself ("Invalid params"); the
  // export codes pass through unchanged.
  if (/^invalid params$/i.test(code)) return "invalid_params";
  return code !== "" ? code : "mail_export_fetch_failed";
}

/** A sender-controlled subject as a filename hint: one line, no controls. */
function hint(subject: unknown): string {
  return String(subject ?? "").replace(/[\u0000-\u001f\u007f]+/g, " ").trim();
}

function splitPath(path: string): { name: string; folder: string } {
  const at = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  return at > 0 ? { name: path.substring(at + 1), folder: path.substring(0, at) } : { name: path, folder: "" };
}
