// Where "Save as .eml" may be offered: the two ceilings, in one place.
//
// The provider's is E5's `ListCapabilities.emlExport` (IMAP and Outlook serve
// exact original bytes). The desktop's is this one: only Linux writes an
// export (E4's picker and opener are unix-only), and a touch-sized screen has
// no room for the rows and no folder dialog of its own. The backend refuses
// both again (`mail_export_unsupported`, `mail_export_platform_unsupported`),
// but an entry point that already knows the answer must not ask at all — the
// Qt client's rule, and why the platform gate is here and not in E5.
import { platform } from "nsh";
import { touchUI } from "../../ui";
import { capabilitiesOf } from "../list/providers/facts";
import { exportErrorText, showExportFailure } from "./message";

/** Whether this window can write an export: a Linux desktop, not a touch screen. */
export function exportsWritable(os: string, desktop: boolean, touch: boolean): boolean {
  return os === "linux" && desktop && !touch;
}

/** The same question for the platform this window is running on (reactive: displays move). */
export function exportPlatformWritable(): boolean {
  return exportsWritable(platform.os, platform.desktop, touchUI());
}

/** Whether Save as .eml belongs on screen for `provider`, here and now. */
export function canSaveAsEml(provider: string): boolean {
  return exportEntryAllowed(provider, platform.os, platform.desktop, touchUI());
}

/** `canSaveAsEml` with the platform given, so the whole table is testable. */
export function exportEntryAllowed(provider: string, os: string, desktop: boolean, touch: boolean): boolean {
  return capabilitiesOf(String(provider ?? "")).emlExport && exportsWritable(os, desktop, touch);
}

/** Says this platform cannot save exports, without asking the backend. */
export function refuseExportPlatform(): false {
  const code = "mail_export_platform_unsupported";
  showExportFailure(exportErrorText(code), code);
  return false;
}
