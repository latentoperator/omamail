// The Saved card, on the real Toaster, beside the reader's bottom bars and a
// status line: for card.test.tsx. Buttons show each finish; the folder opener
// records what it was asked to open as text the test reads.
import { Text, View, mount, signal } from "nsh";
import { Window } from "nsh/desktop";
import { Button as BaseButton } from "nsh/base";
import { setThemeMode, startTheme } from "../../../ui/theme";
import { Toaster } from "../../../ui";
import { useExportFolderNative } from "../folder";
import { showSavedCard, type ExportResult } from "../message";

const ONE: ExportResult = {
  path: "/home/jane/Downloads/Project update (2).eml",
  filename: "Project update (2).eml",
  directory: "/home/jane/Downloads",
  bytes: 2048,
  exportToken: "token-one",
};
const TWO: ExportResult = {
  path: "/home/jane/Documents/Exports/Note.eml",
  filename: "Note.eml",
  directory: "/home/jane/Documents/Exports",
  bytes: 10,
  exportToken: "token-two",
};
/** A card whose pin the desktop has since dropped: the opener refuses it. */
const EVICTED: ExportResult = {
  path: "/home/jane/Downloads/Old.eml",
  filename: "Old.eml",
  directory: "/home/jane/Downloads",
  bytes: 8,
  exportToken: "token-evicted",
};

/** What Open folder asked the desktop for, in order. */
const opened = signal<string[]>([]);
useExportFolderNative({
  pickExportFolder: async () => null,
  openExportFolder: async (token) => {
    // The native module's refusal for a token it did not pin or has evicted.
    if (token === "token-evicted") throw new Error("export_refused");
    opened.set(opened().concat([token]));
  },
});

function Act(props: { id: string; label: string; onPress: () => void }) {
  return (
    <BaseButton testID={props.id} accessibilityLabel={props.label} onPress={props.onPress} class="px-2 py-1 border border-border">
      <Text class="text-xs text-foreground">{props.label}</Text>
    </BaseButton>
  );
}

mount(() => {
  setThemeMode("dark");
  startTheme();
  return (
    <Window id="saved-card" title="Saved card" defaultSize={{ width: 720, height: 480 }}>
      {() => (
        <>
          <View class="flex-1 bg-background">
            <View class="flex-row gap-2 p-4">
              <Act id="save-one" label="Save one" onPress={() => showSavedCard(ONE)} />
              <Act id="save-two" label="Save two" onPress={() => showSavedCard(TWO)} />
              <Act id="save-evicted" label="Save evicted" onPress={() => showSavedCard(EVICTED)} />
            </View>
            <View class="flex-1" />
            <Text testID="opened" class="px-4 pb-1 text-xs text-foreground">
              {opened().join(" | ")}
            </Text>
            {/* The reader's bottom action bar and the status line under it, at
                their real heights: a card must clear the bar's controls. */}
            <View testID="reader-toolbar" class="h-11 border-t border-divider" />
            <View testID="status-line" class="h-7 border-t border-divider" />
          </View>
          <Toaster aboveToolbar={() => true} />
        </>
      )}
    </Window>
  );
});
