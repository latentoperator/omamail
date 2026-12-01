// A window with one message's context menu open (RowMenu.tsx) and no list
// under it: the stale-menu case, where the message the menu was opened for is
// no longer in the list. The target comes from storage `rowMenu.target`, and
// the account provider from `rowMenu.provider` (default IMAP). Synthetic rows,
// no backend.
import { mount, signal, Storage, View } from "nsh";
import { Window } from "nsh/desktop";
import { app } from "../../../app/store";
import { hydrateSummary, type Summary } from "../../../mail/listModel";
import { ControlledContextMenu, Toaster } from "../../../ui";
import { listStore } from "../store";
import { RowMenu } from "../RowMenu";

const ROWS: Summary[] = ["m1", "m2"].map((id) =>
  hydrateSummary({ id, subject: "Subject " + id, labelIds: ["INBOX"], incarnation: "1" }, new Date()));

mount(() => {
  const target = signal("m1");
  void Storage.getItem("rowMenu.target").then((value) => {
    if (value) target.set(value);
  }).catch(() => {});
  void Storage.getItem("rowMenu.provider").then((provider) => {
    if (provider) app.setAccounts([{ id: "fixture", email: "jane@example.com", provider, label: "Jane" }]);
  }).catch(() => {});
  app.setAccounts([{ id: "fixture", email: "jane@example.com", provider: "imap", label: "Jane" }]);
  app.openAccount("fixture");
  listStore.preview({ fixture: ROWS });
  return (
    <Window id="main" title="Row menu" defaultSize={{ width: 420, height: 480 }}>
      {() => (
        <View class="flex-1">
          <ControlledContextMenu
            open={listStore.menuTarget() !== ""}
            onOpenChange={(open) => listStore.setMenuTarget(open ? target() : "")}
            menu={<RowMenu />}
          >
            <View testID="row-menu-area" class="w-40 h-10" />
          </ControlledContextMenu>
          <Toaster />
        </View>
      )}
    </Window>
  );
});
