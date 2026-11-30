// The bridge contract of Save as .eml's folder capabilities, with the
// desktop stood in for: a picked folder comes back as itself, a cancel is
// null and starts nothing, a refusal keeps its code, and Open folder asks
// for exactly the path an export returned.
import { expect, test } from "nsh/test";
import {
  ExportFolderError,
  chooseExportFolder,
  openExportFolder,
  useExportFolderNative,
} from "./folder";

/** A stand-in desktop: records every open, and answers the pick as told. */
function desktop(answer: string | null | Error) {
  const opened: string[] = [];
  return {
    opened,
    native: {
      pickExportFolder: async () => {
        if (answer instanceof Error) throw answer;
        return answer;
      },
      openExportFolder: async (path: string) => {
        opened.push(path);
      },
    },
  };
}

async function refusal(run: () => Promise<unknown>): Promise<string> {
  try {
    await run();
  } catch (error) {
    expect(error instanceof ExportFolderError).toBe(true);
    return (error as ExportFolderError).code;
  }
  throw new Error("expected a refusal");
}

test("a picked folder is the folder, and nothing opens", async () => {
  const stand = desktop("/home/jane/Documents/Exports");
  useExportFolderNative(stand.native);
  expect(await chooseExportFolder()).toBe("/home/jane/Documents/Exports");
  expect(stand.opened).toEqual([]);
});

test("a cancel is null, never a folder and never an export", async () => {
  const stand = desktop(null);
  useExportFolderNative(stand.native);
  expect(await chooseExportFolder()).toBe(null);
  expect(stand.opened).toEqual([]);
});

test("a desktop that cannot ask is a refusal with its code", async () => {
  for (const code of ["export_folder_unavailable", "export_folder_dialog_failed", "export_folder_invalid"]) {
    const stand = desktop(new Error(code));
    useExportFolderNative(stand.native);
    expect(await refusal(() => chooseExportFolder())).toBe(code);
    expect(stand.opened).toEqual([]);
  }
});

test("Open folder asks for exactly the exported path", async () => {
  const stand = desktop(null);
  useExportFolderNative(stand.native);
  await openExportFolder("/home/jane/Downloads/Quarterly report.eml");
  expect(stand.opened).toEqual(["/home/jane/Downloads/Quarterly report.eml"]);
});

test("a refused open keeps its code and starts nothing", async () => {
  const stand = {
    opened: [] as string[],
    native: {
      pickExportFolder: async () => null,
      openExportFolder: async () => {
        throw new Error("export_refused");
      },
    },
  };
  useExportFolderNative(stand.native);
  expect(await refusal(() => openExportFolder("/home/jane/Downloads/other.eml"))).toBe("export_refused");
  expect(stand.opened).toEqual([]);
});

test("an empty path is refused without asking the desktop", async () => {
  const stand = desktop(null);
  useExportFolderNative(stand.native);
  expect(await refusal(() => openExportFolder(""))).toBe("export_not_recorded");
  expect(stand.opened).toEqual([]);
});
