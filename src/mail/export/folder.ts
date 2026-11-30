// The desktop's two Save as .eml capabilities, as the TSX sees them: choose
// an existing folder, and open the folder of a file this run exported.
//
// Rust owns both (`ext/omamail-native/src/export_folder.rs`): the picker is
// the system's folder dialog, and the opener accepts only a path that a
// successful `mail.exportEml` reply carried through `Backend.request` in
// this process. This module spells that contract for the app — a cancel is
// null, never an export, and a refusal is a code — and holds the stand-in
// the tests use in place of the desktop.
import { openExportFolder as openNative, pickExportFolder as pickNative } from "omamail-native";

/** The native pair, in the shape a test stands in for. */
export interface ExportFolderNative {
  /** The absolute folder the user chose, or null when they cancelled. */
  pickExportFolder(): Promise<string | null>;
  /** Opens the folder holding a file an export in this run wrote. */
  openExportFolder(path: string): Promise<void>;
}

/** Why choosing or opening a folder did not happen: Rust's stable code. */
export class ExportFolderError extends Error {
  readonly code: string;

  constructor(code: string) {
    super(code);
    this.name = "ExportFolderError";
    this.code = code;
  }
}

let native: ExportFolderNative = { pickExportFolder: pickNative, openExportFolder: openNative };

/** Points this module at a stand-in (tests only, like `usePreviewBackend`). */
export function useExportFolderNative(standIn: ExportFolderNative): void {
  native = standIn;
}

function failed(error: unknown): ExportFolderError {
  if (error instanceof ExportFolderError) return error;
  const code =
    typeof error === "string"
      ? error
      : ((error as { code?: string })?.code ?? String((error as Error)?.message ?? error));
  return new ExportFolderError(code);
}

/**
 * The absolute folder the user picked for an export, or null when they
 * cancelled. A cancel is not a failure and starts no export; a desktop that
 * cannot ask (`export_folder_unavailable`, `export_folder_dialog_failed`) or
 * answered with something that is not one existing folder
 * (`export_folder_invalid`) rejects, so the caller can say why. The folder
 * is never created.
 */
export async function chooseExportFolder(): Promise<string | null> {
  try {
    return (await native.pickExportFolder()) ?? null;
  } catch (error) {
    throw failed(error);
  }
}

/**
 * Opens the folder holding `path`, the path a successful export returned in
 * this run. Rust refuses anything else (`export_not_recorded`), a file or
 * folder that changed since the export (`export_missing`, `export_refused`),
 * and a desktop that opened nothing (`open_failed`): on a refusal nothing
 * starts, so an empty path is refused here without asking at all.
 */
export async function openExportFolder(path: string): Promise<void> {
  if (!path) throw new ExportFolderError("export_not_recorded");
  try {
    await native.openExportFolder(path);
  } catch (error) {
    throw failed(error);
  }
}
