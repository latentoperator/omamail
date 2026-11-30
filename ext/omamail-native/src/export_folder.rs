//! The desktop capabilities the Save as .eml flow needs beyond the backend:
//! choosing an existing folder for an export, and opening the folder that
//! holds a file this run exported.
//!
//! Both are Linux desktops': elsewhere they report `export_folder_unavailable`
//! and start nothing. The picker is the system's own folder dialog
//! ([`pick_paths`] with [`OpenDialog::folders`]), so the folder is the user's
//! answer; no portal means a refusal (`export_folder_dialog_failed`), never a
//! silently different folder.
//!
//! Opening is narrower than picking. The only paths it accepts are those a
//! successful `mail.exportEml` reply carried through
//! [`crate::Backend::request`] in this process: the bridge records each one
//! as it passes. Before anything starts, the recorded file must still exist,
//! still be a regular file owned by this user, and still resolve inside the
//! folder the reply named; a made-up path, a URL, a program name, another
//! file in the same folder, a replaced file and a swapped folder are all
//! refused. What starts is the platform's file manager on that folder — a
//! fixed program with one argument, never a shell.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use nsh_core::JsonValue;
use nsh_core::file_dialog::OpenDialog;
use nsh_core::prelude::*;

/// The public method whose replies make a folder openable.
const EXPORT_METHOD: &str = "mail.exportEml";
/// How many exports this process remembers: a session's saves, bounded so a
/// long run does not grow without limit. The oldest goes first.
const REMEMBERED: usize = 64;

const UNAVAILABLE: &str = "export_folder_unavailable";
const DIALOG_FAILED: &str = "export_folder_dialog_failed";
const INVALID: &str = "export_folder_invalid";
const NOT_RECORDED: &str = "export_not_recorded";
const MISSING: &str = "export_missing";
const REFUSED: &str = "export_refused";
const OPEN_FAILED: &str = "open_failed";

#[module]
pub struct ExportFolder;

#[module(flat)]
impl ExportFolder {
    /// Shows the system's folder dialog and resolves with the absolute folder
    /// the user chose, or null when they cancelled (a cancel never starts an
    /// export). Rejects with `export_folder_unavailable` off a Linux desktop,
    /// `export_folder_dialog_failed` when the desktop could not show a dialog
    /// (no file chooser portal), and `export_folder_invalid` when the answer
    /// was not one existing absolute folder. The folder is never created.
    pub async fn pick_export_folder() -> Result<Option<String>, String> {
        if !DESKTOP {
            return Err(UNAVAILABLE.to_owned());
        }
        let answer = pick_paths(OpenDialog::folders().multiple(false))
            .await
            .map_err(|_| DIALOG_FAILED.to_owned());
        let Some(folder) = chosen_folder(answer)? else {
            return Ok(None);
        };
        folder
            .into_os_string()
            .into_string()
            .map(Some)
            .map_err(|_| INVALID.to_owned())
    }

    /// Opens the folder holding a file an earlier successful `mail.exportEml`
    /// reply in this process wrote. Rejects with `export_folder_unavailable`
    /// off a Linux desktop, `export_not_recorded` for any path no export
    /// replied with, `export_missing` once the file is gone,
    /// `export_refused` when it, or the folder around it, is no longer what
    /// the export left (a link, another owner, a swapped folder), and
    /// `open_failed` when the desktop opened nothing. Nothing starts unless
    /// every check passes.
    pub async fn open_export_folder(path: String) -> Result<(), String> {
        if !DESKTOP {
            return Err(UNAVAILABLE.to_owned());
        }
        let folder = {
            let catalog = catalog();
            catalog.folder_to_open(&path).map_err(str::to_owned)?
        };
        open_path(folder).await.map_err(|_| OPEN_FAILED.to_owned())
    }
}

/// Whether this build has the desktop's dialogs and file manager: Linux
/// desktops run this app; on every other target both functions refuse.
const DESKTOP: bool = cfg!(target_os = "linux");

/// The folder a dialog answer names: exactly one absolute path that is an
/// existing directory (given canonically), or `Ok(None)` when the user picked
/// nothing. A dialog never makes a folder, so a path that is not one now is
/// not a folder the user chose.
fn chosen_folder(answer: Result<Option<Vec<PathBuf>>, String>) -> Result<Option<PathBuf>, String> {
    let Some(picked) = answer? else {
        return Ok(None);
    };
    let [path] = picked.as_slice() else {
        // A cancel, or a platform that answered with several where the
        // dialog allows one: neither names a folder to export to.
        return match picked.is_empty() {
            true => Ok(None),
            false => Err(INVALID.to_owned()),
        };
    };
    if !path.is_absolute() {
        return Err(INVALID.to_owned());
    }
    let folder = std::fs::canonicalize(path).map_err(|_| INVALID.to_owned())?;
    match std::fs::metadata(&folder).is_ok_and(|meta| meta.is_dir()) {
        true => Ok(Some(folder)),
        false => Err(INVALID.to_owned()),
    }
}

/// An export this process made: held in memory, for this run only.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Export {
    /// The reply's `path`, as the backend spelled it: the only path that
    /// opens this export.
    path: PathBuf,
    /// The file canonically, as the reply was recorded.
    file: PathBuf,
    /// The folder around it, canonically: the only folder that opens.
    directory: PathBuf,
}

/// The exports one process made, oldest first.
#[derive(Debug, Default)]
struct Catalog {
    exports: Vec<Export>,
}

impl Catalog {
    /// Records a reply as it passes through the bridge: `mail.exportEml`'s
    /// success is the one answer that makes a folder openable; every other
    /// method records nothing.
    fn note_reply(&mut self, method: &str, reply: &JsonValue) {
        if method == EXPORT_METHOD {
            self.note(reply);
        }
    }

    /// Remembers the export `reply` reports, if it reports one: a success
    /// whose `path` is absolute and sits directly in the `directory` it also
    /// names, and that still exists. Anything else leaves nothing to open.
    fn note(&mut self, reply: &JsonValue) {
        let Some(result) = reply.get("result") else {
            return;
        };
        let (Some(path), Some(directory)) = (
            result.get("path").and_then(JsonValue::as_str),
            result.get("directory").and_then(JsonValue::as_str),
        ) else {
            return;
        };
        let path = PathBuf::from(path);
        if !path.is_absolute() || path.parent() != Some(Path::new(directory)) {
            return;
        }
        let (Ok(file), Ok(directory)) = (
            std::fs::canonicalize(&path),
            std::fs::canonicalize(directory),
        ) else {
            return;
        };
        if file.parent() != Some(directory.as_path()) {
            return;
        }
        let export = Export {
            path,
            file,
            directory,
        };
        if self.exports.last() == Some(&export) {
            return;
        }
        if self.exports.len() == REMEMBERED {
            self.exports.remove(0);
        }
        self.exports.push(export);
    }

    /// The folder `path` opens: only an export's own path, and only while the
    /// file and the folder are still what that export left behind.
    fn folder_to_open(&self, path: &str) -> Result<PathBuf, &'static str> {
        let Some(export) = self
            .exports
            .iter()
            .rev()
            .find(|export| export.path == Path::new(path))
        else {
            return Err(NOT_RECORDED);
        };
        // The file is still there as a plain file of this user's: an export
        // is written 0600, and a link is never what the backend wrote.
        let file = std::fs::symlink_metadata(&export.file).map_err(|_| MISSING)?;
        if !file.is_file() || file.file_type().is_symlink() || !owned_by_user(&file) {
            return Err(REFUSED);
        }
        // It is still in the folder the export named, and that folder is
        // still a real folder rather than a link to one.
        if export.file.parent() != Some(export.directory.as_path()) {
            return Err(REFUSED);
        }
        let folder = std::fs::symlink_metadata(&export.directory).map_err(|_| REFUSED)?;
        if !folder.is_dir() || folder.file_type().is_symlink() {
            return Err(REFUSED);
        }
        // The recorded paths still resolve where they did: a folder swapped
        // for a link elsewhere no longer canonicalizes to the record.
        match std::fs::canonicalize(&export.file) {
            Ok(file) if file == export.file => Ok(export.directory.clone()),
            _ => Err(REFUSED),
        }
    }
}

/// The process's catalog, created empty on first use.
fn catalog() -> MutexGuard<'static, Catalog> {
    static CATALOG: OnceLock<Mutex<Catalog>> = OnceLock::new();
    CATALOG
        .get_or_init(|| Mutex::new(Catalog::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records a reply as it passes through the bridge: `mail.exportEml`'s
/// success is the one answer that makes a folder openable.
pub(crate) fn note_reply(method: &str, reply: &JsonValue) {
    catalog().note_reply(method, reply);
}

/// Validates and then opens, through the `start` given: the shape tests use
/// to prove that a refusal starts nothing. The bridge's own opener
/// [`open_path`] runs after the same validation.
#[cfg(test)]
fn open_recorded(
    path: &str,
    catalog: &Catalog,
    start: &mut dyn FnMut(&Path) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let folder = catalog.folder_to_open(path)?;
    start(&folder)
}

/// `file` belongs to the user this app runs as. (Linux and macOS link libc
/// for the check; elsewhere this app has no desktop opener at all.)
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn owned_by_user(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid has no preconditions.
    metadata.uid() == unsafe { libc::getuid() }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn owned_by_user(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{Catalog, REMEMBERED, chosen_folder, open_recorded};
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omamail-export-folder-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn export(dir: &Path, name: &str) -> PathBuf {
        let file = dir.join(name);
        fs::write(&file, b"From: sender@example.com\r\nSubject: test\r\n\r\n").unwrap();
        file
    }

    /// The catalog after the backend's reply for `file`.
    fn exported(file: &Path) -> Catalog {
        let mut catalog = Catalog::default();
        catalog.note(&json!({ "result": {
            "path": file.to_str().unwrap(),
            "filename": file.file_name().unwrap().to_str().unwrap(),
            "directory": file.parent().unwrap().to_str().unwrap(),
            "bytes": 44,
        }}));
        assert_eq!(catalog.exports.len(), 1, "the reply is recorded");
        catalog
    }

    /// What opened, with a stub launcher: the desktop is never asked.
    fn try_open(path: &str, catalog: &Catalog) -> (Result<(), &'static str>, Vec<PathBuf>) {
        let mut started = Vec::new();
        let result = open_recorded(path, catalog, &mut |folder| {
            started.push(folder.to_owned());
            Ok(())
        });
        (result, started)
    }

    #[test]
    fn an_export_opens_the_folder_that_holds_it() {
        let dir = scratch("opens");
        let file = export(&dir, "Quarterly report.eml");
        let catalog = exported(&file);
        let (result, started) = try_open(file.to_str().unwrap(), &catalog);
        assert_eq!(result, Ok(()));
        assert_eq!(started, [fs::canonicalize(&dir).unwrap()]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_path_no_export_named_is_refused_and_nothing_opens() {
        let dir = scratch("not-recorded");
        let file = export(&dir, "invoice.eml");
        // In the same folder, outside it, a program, a URL and nothing.
        let sibling = export(&dir, "other.eml");
        let catalog = exported(&file);
        for path in [
            sibling.to_str().unwrap(),
            dir.to_str().unwrap(),
            "/usr/bin/xdg-open",
            "https://example.com/export.eml",
            "file:///tmp/export.eml",
            "",
        ] {
            let (result, started) = try_open(path, &catalog);
            assert_eq!(result, Err("export_not_recorded"), "{path}");
            assert!(started.is_empty(), "{path} opened something");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn a_replaced_export_target_is_refused_and_nothing_opens() {
        let dir = scratch("replaced");
        let file = export(&dir, "invoice.eml");
        let catalog = exported(&file);
        // The exported file is replaced by a link to another file.
        let elsewhere = scratch("replaced-elsewhere");
        let target = export(&elsewhere, "other.eml");
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        let (result, started) = try_open(file.to_str().unwrap(), &catalog);
        assert_eq!(result, Err("export_refused"));
        assert!(started.is_empty());
        // A directory takes the name next: not a file.
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        let (result, started) = try_open(file.to_str().unwrap(), &catalog);
        assert_eq!(result, Err("export_refused"));
        assert!(started.is_empty());
        // Gone is its own answer, and still opens nothing.
        fs::remove_dir(&file).unwrap();
        let (result, started) = try_open(file.to_str().unwrap(), &catalog);
        assert_eq!(result, Err("export_missing"));
        assert!(started.is_empty());
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(elsewhere).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn a_swapped_folder_does_not_redirect_the_opener() {
        let dir = scratch("swap");
        let folder = dir.join("exports");
        fs::create_dir(&folder).unwrap();
        let file = export(&folder, "invoice.eml");
        let catalog = exported(&file);
        // The folder the export named is moved away and a link to it put in
        // its place: the record still names the real folder, so nothing
        // opens through the link.
        let moved = dir.join("moved");
        fs::rename(&folder, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &folder).unwrap();
        let (result, started) = try_open(file.to_str().unwrap(), &catalog);
        assert_eq!(result, Err("export_refused"));
        assert!(started.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_complete_export_reply_is_recorded() {
        let dir = scratch("reply");
        let file = export(&dir, "invoice.eml");
        let path = file.to_str().unwrap();
        let other = dir.join("other");
        let mut catalog = Catalog::default();
        let replies = [
            // An error carries no result.
            json!({ "error": { "code": 1, "message": "mail_export_write_failed" } }),
            // A result without the two paths.
            json!({ "result": { "filename": "invoice.eml", "bytes": 1 } }),
            // A path outside the folder the reply names.
            json!({ "result": { "path": path, "directory": other.to_str().unwrap() } }),
            // A relative path.
            json!({ "result": { "path": "invoice.eml", "directory": "." } }),
        ];
        for reply in replies {
            catalog.note(&reply);
            assert!(catalog.exports.is_empty(), "{reply}");
        }
        // A name no longer on disk names nothing to open.
        fs::remove_file(&file).unwrap();
        catalog.note(&json!({ "result": {
            "path": path, "directory": dir.to_str().unwrap(),
        }}));
        assert!(catalog.exports.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_catalog_keeps_the_latest_exports_once_each() {
        let dir = scratch("bounded");
        let mut catalog = Catalog::default();
        let file = export(&dir, "invoice.eml");
        let reply = json!({ "result": {
            "path": file.to_str().unwrap(),
            "directory": dir.to_str().unwrap(),
        }});
        catalog.note(&reply);
        catalog.note(&reply);
        assert_eq!(catalog.exports.len(), 1, "the same export is held once");
        for n in 0..REMEMBERED {
            let file = export(&dir, &format!("export-{n}.eml"));
            catalog.note(&json!({ "result": {
                "path": file.to_str().unwrap(),
                "directory": dir.to_str().unwrap(),
            }}));
        }
        assert_eq!(catalog.exports.len(), REMEMBERED);
        // The first, long past, no longer opens; the newest does.
        let (result, started) = try_open(dir.join("invoice.eml").to_str().unwrap(), &catalog);
        assert_eq!(result, Err("export_not_recorded"));
        assert!(started.is_empty());
        let newest = dir.join(format!("export-{}.eml", REMEMBERED - 1));
        let (result, started) = try_open(newest.to_str().unwrap(), &catalog);
        assert_eq!(result, Ok(()));
        assert_eq!(started.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_export_method_records_a_reply() {
        let dir = scratch("method");
        let file = export(&dir, "invoice.eml");
        let reply = json!({ "result": {
            "path": file.to_str().unwrap(),
            "directory": dir.to_str().unwrap(),
        }});
        let mut catalog = Catalog::default();
        catalog.note_reply("mail.read", &reply);
        catalog.note_reply("mail.exportEml", &json!({ "result": null }));
        assert!(catalog.exports.is_empty(), "nothing to open");
        catalog.note_reply("mail.exportEml", &reply);
        assert_eq!(catalog.exports.len(), 1);
        let (result, started) = try_open(file.to_str().unwrap(), &catalog);
        assert_eq!(result, Ok(()));
        assert_eq!(started.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancel_is_not_a_folder() {
        assert_eq!(chosen_folder(Ok(None)), Ok(None));
        assert_eq!(chosen_folder(Ok(Some(Vec::new()))), Ok(None));
        assert_eq!(
            chosen_folder(Err("export_folder_dialog_failed".to_owned())),
            Err("export_folder_dialog_failed".to_owned())
        );
    }

    #[test]
    fn a_dialog_answer_that_is_not_one_existing_folder_is_refused() {
        let dir = scratch("answer");
        let folder = dir.join("chosen");
        fs::create_dir(&folder).unwrap();
        let file = export(&dir, "not-a-folder.eml");
        for answer in [
            // Relative.
            vec![PathBuf::from("Downloads")],
            // Several where one is asked for.
            vec![folder.clone(), dir.clone()],
            // A file.
            vec![file],
            // Gone.
            vec![dir.join("gone")],
        ] {
            assert_eq!(
                chosen_folder(Ok(Some(answer.clone()))),
                Err("export_folder_invalid".to_owned()),
                "{answer:?}"
            );
        }
        assert_eq!(
            chosen_folder(Ok(Some(vec![folder.clone()]))),
            Ok(Some(fs::canonicalize(&folder).unwrap()))
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
