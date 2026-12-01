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
//! as it passes, with the device and inode the writer held for the file and
//! for the folder. Before anything starts, the folder is opened as a handle
//! (`O_PATH | O_DIRECTORY | O_NOFOLLOW`) and its identity compared with the
//! record, and the file is looked up through that handle without following
//! links and compared the same way; a made-up path, a URL, a program name,
//! another file in the same folder, a replacement regular file, a
//! replacement folder and a link in either place are all refused. What
//! starts is the platform's file manager on that folder — a fixed program
//! with one argument, never a shell.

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
    /// `export_refused` when it, or the folder around it, is no longer the
    /// object the export's writer held (a link, a replacement file, a
    /// replacement folder), and `open_failed` when the desktop opened
    /// nothing. Nothing starts unless every check passes.
    pub async fn open_export_folder(path: String) -> Result<(), String> {
        if !DESKTOP {
            return Err(UNAVAILABLE.to_owned());
        }
        let folder = {
            let catalog = catalog();
            catalog.folder_to_open(&path).map_err(str::to_owned)?
        };
        // The launcher is given the folder's path, not the handle the check
        // held: a replacement in the window between this check and the file
        // manager's own lookup would be the one it shows. Closing that window
        // needs a launcher that takes a descriptor (`/proc/self/fd`), which
        // the platform's file manager command does not; the attacker would
        // already have to write as this user. Accepted residual (Dante), and
        // far smaller than the name-only check it replaces.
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

/// One object's identity: the device and inode the writer held. A replacement
/// at the same path is a different inode (or lives on another device), so the
/// name, the owner and the mode alone cannot make it pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
}

impl Identity {
    /// The identity a reply reports as two decimal strings, so a 64-bit inode
    /// survives JSON. A reply without both names nothing to open.
    fn from_reply(result: &JsonValue, dev: &str, ino: &str) -> Option<Self> {
        Some(Self {
            dev: result.get(dev)?.as_str()?.parse().ok()?,
            ino: result.get(ino)?.as_str()?.parse().ok()?,
        })
    }
}

/// An export this process made: held in memory, for this run only.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Export {
    /// The reply's `path`, as the backend spelled it: the only path that
    /// opens this export.
    path: PathBuf,
    /// The folder around it, as the reply named it: the only folder that
    /// opens.
    directory: PathBuf,
    /// The file's identity while the writer held it.
    file_id: Identity,
    /// The folder's identity while the writer held it.
    directory_id: Identity,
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
    /// names, with both objects' writer-verified identities to check it
    /// against later. Nothing is read from disk here: the identities are what
    /// the launch check re-verifies, so a record whose objects changed
    /// meanwhile opens nothing.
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
        let (path, directory) = (PathBuf::from(path), PathBuf::from(directory));
        if !path.is_absolute()
            || !directory.is_absolute()
            || path.file_name().is_none()
            || path.parent() != Some(directory.as_path())
        {
            return;
        }
        let (Some(file_id), Some(directory_id)) = (
            Identity::from_reply(result, "fileDev", "fileIno"),
            Identity::from_reply(result, "directoryDev", "directoryIno"),
        ) else {
            return;
        };
        let export = Export {
            path,
            directory,
            file_id,
            directory_id,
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
    /// folder and the file are still the objects that export's writer held.
    fn folder_to_open(&self, path: &str) -> Result<PathBuf, &'static str> {
        let Some(export) = self
            .exports
            .iter()
            .rev()
            .find(|export| export.path == Path::new(path))
        else {
            return Err(NOT_RECORDED);
        };
        verify_recorded(export)?;
        Ok(export.directory.clone())
    }
}

/// A descriptor this module opened, closed on every path out of the check.
#[cfg(target_os = "linux")]
struct Opened(libc::c_int);

#[cfg(target_os = "linux")]
impl Drop for Opened {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a descriptor this module opened and closes once.
        unsafe { libc::close(self.0) };
    }
}

/// The identity `stat` reported.
#[cfg(target_os = "linux")]
// `dev_t` and `ino_t` are already 64-bit on the Linux targets this app ships;
// the widening is a no-op there and keeps any narrower target correct.
#[allow(clippy::useless_conversion)]
fn identity_of(stat: &libc::stat) -> Identity {
    Identity {
        dev: u64::from(stat.st_dev),
        ino: u64::from(stat.st_ino),
    }
}

/// Whether the folder and the file are still the objects the export's writer
/// held: opens the folder itself as a handle (never a link taking its name),
/// compares its identity, then looks the file up by name through that handle
/// without following links and compares its identity and type. Any mismatch
/// or error refuses; nothing downstream may launch.
#[cfg(target_os = "linux")]
fn verify_recorded(export: &Export) -> Result<(), &'static str> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Some(name) = export.path.file_name() else {
        return Err(REFUSED);
    };
    let directory = CString::new(export.directory.as_os_str().as_bytes()).map_err(|_| REFUSED)?;
    let name = CString::new(name.as_bytes()).map_err(|_| REFUSED)?;
    // O_PATH: a handle to the folder itself, not to its contents. O_NOFOLLOW:
    // the last component must be that folder, never a link to one.
    // SAFETY: `directory` is a NUL-terminated path and the flags are plain
    // integers; the descriptor is owned by `Opened` from here on.
    let dir_fd = unsafe {
        libc::open(
            directory.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_fd < 0 {
        return Err(REFUSED);
    }
    let dir_fd = Opened(dir_fd);
    // SAFETY: `opened` is zeroed storage `fstat` fills, and `dir_fd` is a live
    // descriptor to a directory.
    let mut opened: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir_fd.0, &mut opened) } != 0 {
        return Err(REFUSED);
    }
    if identity_of(&opened) != export.directory_id {
        return Err(REFUSED);
    }
    // The file by its name inside that handle, the link itself never
    // followed: a link in its place is a link, not a regular file.
    // SAFETY: `file` is zeroed storage `fstatat` fills, `name` is
    // NUL-terminated, and `dir_fd` is a live directory descriptor.
    let mut file: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            dir_fd.0,
            name.as_ptr(),
            &mut file,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error();
        return Err(match errno == Some(libc::ENOENT) {
            true => MISSING,
            false => REFUSED,
        });
    }
    if (file.st_mode & libc::S_IFMT) != libc::S_IFREG || identity_of(&file) != export.file_id {
        return Err(REFUSED);
    }
    // The same user the export ran as: only a file this user wrote, opened
    // again by that user.
    // SAFETY: getuid has no preconditions.
    if file.st_uid != unsafe { libc::getuid() } {
        return Err(REFUSED);
    }
    Ok(())
}

/// Off Linux this app has no desktop opener at all (`DESKTOP` is false), and
/// the checks above are Linux-only; no record opens here.
#[cfg(not(target_os = "linux"))]
fn verify_recorded(_: &Export) -> Result<(), &'static str> {
    Err(REFUSED)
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

    /// The backend's success reply for `file`: the paths, and the identities
    /// the writer held for the file and for `directory`.
    fn reply(file: &Path, directory: &Path) -> serde_json::Value {
        use std::os::unix::fs::MetadataExt;
        let file_meta = fs::symlink_metadata(file).unwrap();
        let directory_meta = fs::symlink_metadata(directory).unwrap();
        json!({ "result": {
            "path": file.to_str().unwrap(),
            "filename": file.file_name().unwrap().to_str().unwrap(),
            "directory": directory.to_str().unwrap(),
            "bytes": 44,
            "fileDev": file_meta.dev().to_string(),
            "fileIno": file_meta.ino().to_string(),
            "directoryDev": directory_meta.dev().to_string(),
            "directoryIno": directory_meta.ino().to_string(),
        }})
    }

    /// The catalog after the backend's reply for `file`.
    fn exported(file: &Path) -> Catalog {
        let mut catalog = Catalog::default();
        catalog.note(&reply(file, file.parent().unwrap()));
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
        assert_eq!(started.len(), 1);
        assert_eq!(started[0], dir);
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
    fn a_replacement_file_of_the_same_owner_and_mode_is_refused() {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let dir = scratch("replacement-file");
        let file = export(&dir, "invoice.eml");
        let catalog = exported(&file);
        // The export keeps its inode under another name, so the replacement
        // cannot land on it, and a new regular file takes the exported name:
        // same name, same owner, same mode, different object.
        let aside = dir.join("invoice.eml.exported");
        fs::rename(&file, &aside).unwrap();
        let mode = fs::metadata(&aside).unwrap().permissions().mode() & 0o7777;
        let mut replacement = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&file)
            .unwrap();
        replacement
            .write_all(b"From: other@example.com\r\nSubject: replaced\r\n\r\n")
            .unwrap();
        drop(replacement);
        let (result, started) = try_open(file.to_str().unwrap(), &catalog);
        assert!(started.is_empty(), "a replaced file opened a folder");
        assert_eq!(result, Err("export_refused"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn a_replacement_folder_holding_the_same_name_is_refused() {
        let dir = scratch("replacement-folder");
        let file = export(&dir, "invoice.eml");
        let catalog = exported(&file);
        // The exported folder keeps its export under another name, and a new
        // folder takes the recorded one with a same-named file inside.
        let aside = dir.parent().unwrap().join(format!(
            "{}.exported",
            dir.file_name().unwrap().to_str().unwrap()
        ));
        fs::rename(&dir, &aside).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("invoice.eml"),
            b"From: other@example.com\r\nSubject: replaced\r\n\r\n",
        )
        .unwrap();
        let (result, started) = try_open(file.to_str().unwrap(), &catalog);
        assert!(started.is_empty(), "a replaced folder opened");
        assert_eq!(result, Err("export_refused"));
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&aside).unwrap();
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
        let other = dir.join("other");
        let complete = reply(&file, &dir);
        let mut incomplete = vec![
            // An error carries no result.
            json!({ "error": { "code": 1, "message": "mail_export_write_failed" } }),
            // A result without the two paths.
            json!({ "result": { "filename": "invoice.eml", "bytes": 1 } }),
            // A relative path, relative folder.
            json!({ "result": { "path": "invoice.eml", "directory": "." } }),
        ];
        // A path outside the folder the reply names.
        let mut elsewhere = complete.clone();
        elsewhere["result"]["directory"] = json!(other.to_str().unwrap());
        incomplete.push(elsewhere);
        // Without the identities the writer held, there is nothing a launch
        // could check the objects against.
        for field in ["fileDev", "fileIno", "directoryDev", "directoryIno"] {
            let mut without = complete.clone();
            without["result"].as_object_mut().unwrap().remove(field);
            incomplete.push(without);
        }
        let mut catalog = Catalog::default();
        for reply in incomplete {
            catalog.note(&reply);
            assert!(catalog.exports.is_empty(), "{reply}");
        }
        catalog.note(&complete);
        assert_eq!(catalog.exports.len(), 1, "a complete reply is recorded");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_catalog_keeps_the_latest_exports_once_each() {
        let dir = scratch("bounded");
        let mut catalog = Catalog::default();
        let file = export(&dir, "invoice.eml");
        let answer = reply(&file, &dir);
        catalog.note(&answer);
        catalog.note(&answer);
        assert_eq!(catalog.exports.len(), 1, "the same export is held once");
        for n in 0..REMEMBERED {
            let file = export(&dir, &format!("export-{n}.eml"));
            catalog.note(&reply(&file, &dir));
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
        let answer = reply(&file, &dir);
        let mut catalog = Catalog::default();
        catalog.note_reply("mail.read", &answer);
        catalog.note_reply("mail.exportEml", &json!({ "result": null }));
        assert!(catalog.exports.is_empty(), "nothing to open");
        catalog.note_reply("mail.exportEml", &answer);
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
