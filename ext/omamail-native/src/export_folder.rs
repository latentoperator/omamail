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
//! Opening is narrower than picking. The backend writer pins the very objects
//! it published — an `O_PATH` descriptor to the file inode and one to the
//! verified destination directory — and hands them to this module's bounded
//! registry at the moment the non-replacing `linkat` succeeds. From then on
//! the file's inode cannot be recycled, so a later same-owner file at the same
//! path cannot pass a check that only compares device and inode numbers. Each
//! pin is named by an opaque token in the `mail.exportEml` reply; opening
//! resolves that token, opens the recorded directory path as a handle
//! (`O_PATH | O_DIRECTORY | O_NOFOLLOW`), compares its identity with the pinned
//! directory, looks the file up through that handle without following links,
//! and compares it with the pinned file plus regular type and owner. An unknown
//! or evicted token, a gone file and any mismatch refuse; nothing starts.

#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::{
    collections::VecDeque,
    ffi::{CString, OsStr, OsString},
    os::fd::{AsRawFd, OwnedFd},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

use nsh_core::file_dialog::OpenDialog;
use nsh_core::prelude::*;

/// How many exports this process pins: a session's saves, bounded so a long
/// run does not grow without limit and does not hold an unbounded number of
/// descriptors. The oldest goes first; an evicted token opens nothing.
#[cfg(target_os = "linux")]
const REMEMBERED: usize = 32;

const UNAVAILABLE: &str = "export_folder_unavailable";
const DIALOG_FAILED: &str = "export_folder_dialog_failed";
const INVALID: &str = "export_folder_invalid";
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

    /// Opens the folder holding the file named by an earlier successful
    /// `mail.exportEml` reply's `exportToken`. Rejects with
    /// `export_folder_unavailable` off a Linux desktop, `export_refused` for a
    /// token this process did not pin or has since evicted and for a file or
    /// folder that is no longer the object the export pinned (a link, a
    /// replacement file, a recycled inode, a replacement folder),
    /// `export_missing` once the file is gone, and `open_failed` when the
    /// desktop opened nothing. Nothing starts unless every check passes.
    pub async fn open_export_folder(token: String) -> Result<(), String> {
        if !DESKTOP {
            return Err(UNAVAILABLE.to_owned());
        }
        let folder = verify_pinned(&token).map_err(str::to_owned)?;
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

/// Register the backend writer's publication sink once, at startup, so every
/// successful export hands its live file and directory references here.
pub(crate) fn install() {
    #[cfg(target_os = "linux")]
    omamail::mail::set_export_pin_sink(publish);
}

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

/// One export's live references: the directory and file name that were
/// published, and descriptors to the very inode and directory the writer
/// linked. Holding the descriptors is what keeps the inode from being
/// recycled; it is never resolved from the path again.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Pinned {
    directory: PathBuf,
    name: OsString,
    file: OwnedFd,
    dir: OwnedFd,
}

/// One export's pinned references, shared: a check keeps them alive after it
/// stops holding the registry lock, and past the pin being evicted.
#[cfg(target_os = "linux")]
type Shared = Arc<Pinned>;

/// The exports this process pinned, oldest first, by token.
#[cfg(target_os = "linux")]
type Pins = VecDeque<(String, Shared)>;

/// The pin registry. A selected pin is cloned out by shared ownership, so the
/// filesystem checks that follow never hold this process-wide lock: a slow
/// mount delays its own open, not an unrelated export's handoff.
#[cfg(target_os = "linux")]
fn registry() -> MutexGuard<'static, Pins> {
    static PINS: OnceLock<Mutex<Pins>> = OnceLock::new();
    PINS.get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The writer's publication sink: the non-replacing `linkat` succeeded, so
/// these are the objects the name now refers to. Called on the blocking writer
/// thread; the oldest pin is dropped once the registry is full.
#[cfg(target_os = "linux")]
pub(crate) fn publish(token: &str, directory: &Path, name: &OsStr, file: OwnedFd, dir: OwnedFd) {
    let pinned = Arc::new(Pinned {
        directory: directory.to_path_buf(),
        name: name.to_os_string(),
        file,
        dir,
    });
    let evicted = {
        let mut pins = registry();
        let evicted = match pins.len() >= REMEMBERED {
            true => pins.pop_front(),
            false => None,
        };
        pins.push_back((token.to_owned(), pinned));
        evicted
    };
    // Closing the evicted pin's descriptors is filesystem work: it happens
    // here, after the registry lock is released, never under it.
    drop(evicted);
}

/// A descriptor this module opened, closed on every path out of the check.
#[cfg(target_os = "linux")]
struct Opened(libc::c_int);

#[cfg(target_os = "linux")]
impl Drop for Opened {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a descriptor this module opened and closes once.
        unsafe {
            libc::close(self.0);
        }
    }
}

/// The device and inode `stat` reported, widened for comparison.
#[cfg(target_os = "linux")]
// `dev_t` and `ino_t` are already 64-bit on the Linux targets this app ships;
// the widening is a no-op there and keeps any narrower target correct.
#[allow(clippy::useless_conversion)]
fn identity_of(stat: &libc::stat) -> (u64, u64) {
    (u64::from(stat.st_dev), u64::from(stat.st_ino))
}

/// The directory to open for `token`: the recorded path, re-opened as a
/// handle and compared with the pinned directory, and the file looked up by
/// name through that handle and compared with the pinned file. A pin is the
/// live reference, so a recycled inode cannot satisfy it.
///
/// The registry lock is released as soon as the pin is selected: the checks
/// below reach the filesystem, and a slow mount must not also delay an
/// unrelated export's handoff. The cloned pin keeps its descriptors, and
/// therefore the inode, alive for the whole check even if it is evicted.
/// Membership is what authorizes the open, so once the checks pass the
/// registry is asked again: a token evicted while they ran is refused.
#[cfg(target_os = "linux")]
fn verify_pinned(token: &str) -> Result<PathBuf, &'static str> {
    verify_pinned_around(token, &mut || {})
}

/// [`verify_pinned`], with `between` run after the filesystem checks and
/// before the registry is asked again: the seam tests use to evict a token
/// while its check is in flight. Production passes a no-op.
#[cfg(target_os = "linux")]
fn verify_pinned_around(token: &str, between: &mut dyn FnMut()) -> Result<PathBuf, &'static str> {
    let pin = selected(token)?;
    let folder = check_pinned(&pin)?;
    between();
    match still_pinned(token, &pin) {
        true => Ok(folder),
        false => Err(REFUSED),
    }
}

/// The pin `token` names now, cloned out so the lock is held only for the
/// lookup.
#[cfg(target_os = "linux")]
fn selected(token: &str) -> Result<Shared, &'static str> {
    let pins = registry();
    pins.iter()
        .rev()
        .find(|(name, _)| name == token)
        .map(|(_, pin)| Arc::clone(pin))
        .ok_or(REFUSED)
}

/// Whether `token` still names this very pin (the same shared object, not
/// merely the same path). A brief lookup; no filesystem work under the lock.
#[cfg(target_os = "linux")]
fn still_pinned(token: &str, pin: &Shared) -> bool {
    let pins = registry();
    pins.iter()
        .rev()
        .find(|(name, _)| name == token)
        .is_some_and(|(_, current)| Arc::ptr_eq(current, pin))
}

/// The filesystem half of [`verify_pinned`]: the recorded folder and file are
/// still the objects `pin` holds. Runs without the registry lock.
#[cfg(target_os = "linux")]
fn check_pinned(pin: &Pinned) -> Result<PathBuf, &'static str> {
    use std::os::unix::ffi::OsStrExt;

    // The recorded directory path, opened as the directory itself, never a
    // link that takes its name.
    let directory = CString::new(pin.directory.as_os_str().as_bytes()).map_err(|_| REFUSED)?;
    // SAFETY: `directory` is a NUL-terminated absolute path; the descriptor is
    // owned by `Opened` from here on.
    let dir_fd = unsafe {
        libc::open(
            directory.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_fd < 0 {
        return Err(REFUSED);
    }
    let opened = Opened(dir_fd);
    // SAFETY: `stat` fills zeroed storage from a live descriptor.
    let mut opened_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(opened.0, &mut opened_stat) } != 0 {
        return Err(REFUSED);
    }
    let mut pinned_dir_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(pin.dir.as_raw_fd(), &mut pinned_dir_stat) } != 0 {
        return Err(REFUSED);
    }
    // The same directory the writer verified, not a replacement in its place.
    if identity_of(&opened_stat) != identity_of(&pinned_dir_stat) {
        return Err(REFUSED);
    }
    // The file by its name inside that handle, the link itself never followed.
    let name = CString::new(pin.name.as_bytes()).map_err(|_| REFUSED)?;
    // SAFETY: `name` is NUL-terminated, `stat` is zeroed storage, and
    // `opened.0` is a live directory descriptor.
    let mut file_stat: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            opened.0,
            name.as_ptr(),
            &mut file_stat,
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
    let mut pinned_file_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(pin.file.as_raw_fd(), &mut pinned_file_stat) } != 0 {
        return Err(REFUSED);
    }
    // A regular file, the same inode the writer published (so a same-name
    // replacement or a recycled identity fails), owned by this user.
    // SAFETY: getuid has no preconditions.
    if (file_stat.st_mode & libc::S_IFMT) != libc::S_IFREG
        || identity_of(&file_stat) != identity_of(&pinned_file_stat)
        || file_stat.st_uid != unsafe { libc::getuid() }
    {
        return Err(REFUSED);
    }
    Ok(pin.directory.clone())
}

/// Off Linux this app has no desktop opener at all (`DESKTOP` is false), and
/// the pin registry is Linux-only; no token opens anything.
#[cfg(not(target_os = "linux"))]
fn verify_pinned(_: &str) -> Result<PathBuf, &'static str> {
    Err(REFUSED)
}

/// Validates and then opens, through the `start` given: the shape tests use
/// to prove that a refusal starts nothing. The bridge's own opener
/// [`open_path`] runs after the same validation.
#[cfg(all(test, target_os = "linux"))]
fn open_recorded(
    token: &str,
    start: &mut dyn FnMut(&Path) -> Result<(), &'static str>,
) -> Result<PathBuf, &'static str> {
    open_recorded_around(token, &mut || {}, start)
}

/// [`open_recorded`], with `between` run while the check is in flight (after
/// the filesystem checks, before the registry is asked again).
#[cfg(all(test, target_os = "linux"))]
fn open_recorded_around(
    token: &str,
    between: &mut dyn FnMut(),
    start: &mut dyn FnMut(&Path) -> Result<(), &'static str>,
) -> Result<PathBuf, &'static str> {
    let folder = verify_pinned_around(token, between)?;
    start(&folder)?;
    Ok(folder)
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_os = "linux"))]
    use super::ExportFolder;
    use super::chosen_folder;
    use std::{fs, path::PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omamail-export-folder-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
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
        let file = dir.join("not-a-folder.eml");
        fs::write(&file, b"From: sender@example.com\r\n\r\n").unwrap();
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

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn opening_an_export_folder_is_unavailable_off_linux() {
        // `DESKTOP` is false, so the desktop methods refuse before any check.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(
            runtime.block_on(ExportFolder::open_export_folder("opaque-token".to_owned())),
            Err("export_folder_unavailable".to_owned())
        );
        assert_eq!(
            runtime.block_on(ExportFolder::pick_export_folder()),
            Err("export_folder_unavailable".to_owned())
        );
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::super::{
            REMEMBERED, install, open_recorded, open_recorded_around, publish, registry,
        };
        use std::{
            fs,
            io::Write,
            os::unix::fs::{MetadataExt, OpenOptionsExt},
            path::{Path, PathBuf},
            sync::{Mutex, MutexGuard},
        };

        /// The pin registry is process-wide, so the tests that add to it take
        /// turns: one filling or evicting it would otherwise pull a
        /// neighbouring test's token out from under its checks.
        static PINS: Mutex<()> = Mutex::new(());

        fn pins() -> MutexGuard<'static, ()> {
            PINS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn scratch(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "omamail-export-pinned-{}-{name}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// A private regular file, as an export publishes one.
        fn exported(dir: &Path, name: &str) -> PathBuf {
            let file = dir.join(name);
            let mut handle = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file)
                .unwrap();
            handle
                .write_all(b"From: sender@example.com\r\nSubject: test\r\n\r\n")
                .unwrap();
            drop(handle);
            file
        }

        /// A same-owner, mode-0600 regular file at `path`, as a later writer
        /// can create after the export is gone.
        fn replacement(path: &Path) {
            let mut handle = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)
                .unwrap();
            handle
                .write_all(b"From: other@example.com\r\nSubject: replaced\r\n\r\n")
                .unwrap();
            drop(handle);
        }

        /// Pin `path` under `token`, exactly as the writer's sink does. The
        /// fixture keeps no descriptor of its own afterwards: the registry is
        /// the only live reference to the inode.
        fn pin(token: &str, path: &Path) {
            let file = fs::File::open(path).unwrap().into();
            let dir = fs::File::open(path.parent().unwrap()).unwrap().into();
            publish(
                token,
                path.parent().unwrap(),
                path.file_name().unwrap(),
                file,
                dir,
            );
        }

        /// What opened, with a stub launcher: the desktop is never asked.
        fn try_open(token: &str) -> (Result<PathBuf, &'static str>, Vec<PathBuf>) {
            let mut started = Vec::new();
            let result = open_recorded(token, &mut |folder| {
                started.push(folder.to_owned());
                Ok(())
            });
            (result, started)
        }

        #[test]
        fn an_untouched_export_opens_its_folder_once() {
            let _pins = pins();
            let dir = scratch("untouched");
            let file = exported(&dir, "Quarterly report.eml");
            pin("untouched", &file);
            let (result, started) = try_open("untouched");
            assert_eq!(result, Ok(dir.clone()));
            assert_eq!(started, vec![dir.clone()]);
            fs::remove_dir_all(dir).unwrap();
        }

        /// The whole handoff, from the writer's reply to this module's check:
        /// the core writer stages, pins and publishes a file and reports a
        /// token, the sink startup registers hands the live references to this
        /// registry, and that token opens exactly the folder that was
        /// published. The writer's suite checks the token it reports and this
        /// suite checks a pin it built itself, so a break in the handoff
        /// between them would fail neither.
        #[test]
        fn a_token_from_the_writer_opens_the_folder_it_published() {
            let _pins = pins();
            let dir = scratch("writer-handoff");
            // Register the registry as the process's sink, as startup does.
            install();
            let bytes = b"From: sender@example.com\r\nSubject: handoff\r\n\r\nbody";
            let token = omamail::mail::write_export_for_test(&dir, "handoff.eml", bytes).unwrap();
            assert_eq!(
                fs::read(dir.join("handoff.eml")).unwrap(),
                bytes,
                "the writer published the bytes it reported"
            );
            let (result, started) = try_open(&token);
            assert_eq!(result, Ok(dir.clone()), "the writer's token opens");
            assert_eq!(started, vec![dir.clone()]);
            // A token one digit away is not this export's: the registry, not
            // the token's shape, is what opens a folder.
            let mut neighbour = token.clone();
            neighbour.replace_range(
                0..1,
                match token.starts_with('0') {
                    true => "1",
                    false => "0",
                },
            );
            let (result, started) = try_open(&neighbour);
            assert_eq!(result, Err("export_refused"));
            assert!(started.is_empty(), "an unregistered token opened a folder");
            fs::remove_dir_all(dir).unwrap();
        }

        /// The round-2 finding: after the export is deleted and a same-owner
        /// 0600 file takes its name, the pinned inode cannot be recycled, so
        /// the replacement fails the identity check and nothing launches.
        #[test]
        fn a_recycled_file_inode_is_refused_and_nothing_opens() {
            let _pins = pins();
            let dir = scratch("recycled-file");
            let file = exported(&dir, "invoice.eml");
            pin("recycled-file", &file);
            // The registry's descriptor is the only thing keeping the inode
            // alive; the fixture does not rename it aside.
            let exported_ino = fs::metadata(&file).unwrap().ino();
            fs::remove_file(&file).unwrap();
            replacement(&file);
            let (result, started) = try_open("recycled-file");
            assert!(started.is_empty(), "a replacement file opened a folder");
            assert_eq!(result, Err("export_refused"));
            assert_ne!(
                fs::metadata(&file).unwrap().ino(),
                exported_ino,
                "the pinned inode was not reused"
            );
            fs::remove_dir_all(dir).unwrap();
        }

        /// The same for the folder: removing and recreating the recorded
        /// basename yields a different directory inode, so nothing opens.
        #[test]
        fn a_recreated_folder_is_refused_and_nothing_opens() {
            let _pins = pins();
            let dir = scratch("recreated-folder");
            let file = exported(&dir, "invoice.eml");
            pin("recreated-folder", &file);
            fs::remove_file(&file).unwrap();
            fs::remove_dir(&dir).unwrap();
            fs::create_dir(&dir).unwrap();
            replacement(&dir.join("invoice.eml"));
            let (result, started) = try_open("recreated-folder");
            assert!(started.is_empty(), "a recreated folder opened");
            assert_eq!(result, Err("export_refused"));
            fs::remove_dir_all(dir).unwrap();
        }

        /// A gone file is its own answer; still nothing opens.
        #[test]
        fn a_removed_export_is_missing_and_nothing_opens() {
            let _pins = pins();
            let dir = scratch("removed");
            let file = exported(&dir, "invoice.eml");
            pin("removed", &file);
            fs::remove_file(&file).unwrap();
            let (result, started) = try_open("removed");
            assert_eq!(result, Err("export_missing"));
            assert!(started.is_empty());
            fs::remove_dir_all(dir).unwrap();
        }

        /// A token this process never pinned, or one already evicted, opens
        /// nothing.
        #[test]
        fn an_unknown_or_evicted_token_is_refused_and_nothing_opens() {
            let _pins = pins();
            let dir = scratch("evicted");
            let file = exported(&dir, "invoice.eml");
            let (result, started) = try_open("never-pinned");
            assert_eq!(result, Err("export_refused"));
            assert!(started.is_empty());
            // Fill the registry and then one more: the first is evicted.
            for n in 0..=REMEMBERED {
                pin(&format!("bound-{n}"), &file);
            }
            let (result, started) = try_open("bound-0");
            assert_eq!(result, Err("export_refused"));
            assert!(started.is_empty());
            let (result, started) = try_open(&format!("bound-{REMEMBERED}"));
            assert_eq!(result, Ok(dir.clone()));
            assert_eq!(started.len(), 1);
            fs::remove_dir_all(dir).unwrap();
        }

        /// A check that starts while its token is pinned but finishes after
        /// the token was evicted is refused: the cloned pin keeps the objects
        /// alive, but only membership authorizes the open. The control (no
        /// eviction in flight) opens once.
        #[test]
        fn a_token_evicted_while_its_check_runs_is_refused_and_nothing_opens() {
            let _pins = pins();
            let dir = scratch("evicted-in-flight");
            let file = exported(&dir, "statement.eml");
            pin("in-flight", &file);
            let mut started = Vec::new();
            let result = open_recorded_around(
                "in-flight",
                &mut || {
                    for n in 0..REMEMBERED {
                        pin(&format!("in-flight-later-{n}"), &file);
                    }
                },
                &mut |folder| {
                    started.push(folder.to_owned());
                    Ok(())
                },
            );
            assert_eq!(result, Err("export_refused"));
            assert!(started.is_empty(), "an evicted token opened {started:?}");

            pin("in-flight-control", &file);
            let mut started = Vec::new();
            let result = open_recorded_around("in-flight-control", &mut || {}, &mut |folder| {
                started.push(folder.to_owned());
                Ok(())
            });
            assert_eq!(result, Ok(dir.clone()));
            assert_eq!(started, vec![dir.clone()]);
            fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn the_registry_is_bounded_to_the_latest_exports() {
            let _pins = pins();
            let dir = scratch("bounded");
            for n in 0..=REMEMBERED {
                let file = exported(&dir, &format!("export-{n}.eml"));
                pin(&format!("bounded-{n}"), &file);
            }
            assert_eq!(
                registry().len(),
                REMEMBERED,
                "the registry keeps only the latest exports"
            );
            // The oldest, long past, no longer opens; the newest does.
            let (result, started) = try_open("bounded-0");
            assert_eq!(result, Err("export_refused"));
            assert!(started.is_empty());
            let newest = dir.join(format!("export-{REMEMBERED}.eml"));
            let (result, started) = try_open(&format!("bounded-{REMEMBERED}"));
            assert_eq!(result, Ok(dir.clone()));
            assert_eq!(started, vec![dir.clone()]);
            assert!(newest.exists());
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
