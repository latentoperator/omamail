// Upstream Omamail updates itself from its GitHub releases (nsh.json
// "updater"): each release carries a latest.json, signed with the key whose
// public half is in nsh.json, naming every platform's archive.
//
// This private build does not. Its nsh.json has no "updater" block, so an
// upstream release can never replace it, and UPDATES_ENABLED skips the launch
// check and hides every "Check for Updates..." row rather than offering a
// check that can only fail. New versions arrive by rebuilding from this
// repository.
import { promptForUpdate } from "nsh/updater";
import { app } from "../app/store";

/** False in this private build: no launch check and no "Check for Updates..." rows. */
export const UPDATES_ENABLED = false;

/** The check at launch: silent unless a newer version is out. */
export function checkForUpdatesQuietly(): void {
  if (!UPDATES_ENABLED) return;
  promptForUpdate({ quiet: true }).catch(() => {
    // A check nobody asked for says nothing when it fails; the next launch
    // or "Check for Updates..." tries again.
  });
}

/** "Check for Updates...": the user asked, so every outcome shows. */
export function checkForUpdates(): void {
  if (!UPDATES_ENABLED) return;
  promptForUpdate({ quiet: false }).catch(() => app.setNotice("Could not check for updates"));
}
