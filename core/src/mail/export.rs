//! Save one message's original bytes as a private `.eml` file.
//!
//! The module owns the untrusted filename policy, the destination rules, the
//! handle-anchored writer, and the bounded service that fetches a provider's
//! exact bytes and commits them. Nothing here reads an account or speaks to a
//! server: the backend supplies an adapter, so the service can be exercised
//! without a mailbox.

use super::{ExportRequest, Provider};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

/// The platform refuses to write. Only Linux writes exports; Windows, macOS,
/// iOS and Android report the feature unavailable instead of falling back to a
/// path-based write.
pub(crate) const PLATFORM_UNSUPPORTED: &str = "mail_export_platform_unsupported";

/// Whether this build can write an export at all. `mail.exportEml` consults it
/// before the account registry, credentials or any adapter call, and the
/// writer consults it again. It is a function, not a `cfg`, so the refusal is
/// testable on a supported host.
pub(crate) fn platform_supported() -> bool {
    cfg!(target_os = "linux")
}

/// One committed export: the name that was published, and an opaque token
/// naming the live references the writer pinned at publication. The desktop
/// host's Open-folder check verifies the token instead of trusting a path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Written {
    pub(crate) path: PathBuf,
    pub(crate) export_token: String,
}

/// The desktop host's registry of live publication references: the token, the
/// directory and file name that were published, and `O_PATH` descriptors to
/// the very inode and directory the writer linked. Called once, on the
/// blocking writer thread, after the non-replacing `linkat` succeeded. Holding
/// the descriptors is what keeps the inode from being recycled, so a later
/// same-name replacement cannot satisfy the Open-folder check.
#[cfg(target_os = "linux")]
pub type PinSink =
    fn(&str, &std::path::Path, &std::ffi::OsStr, std::os::fd::OwnedFd, std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
static EXPORT_PIN_SINK: OnceLock<PinSink> = OnceLock::new();

/// Register the process's Open-folder pin registry. The native desktop host
/// calls this once at startup; a build without a host (`omamail serve`) simply
/// keeps no references and its replies' tokens open nothing.
#[cfg(target_os = "linux")]
pub fn set_export_pin_sink(sink: PinSink) {
    let _ = EXPORT_PIN_SINK.set(sink);
}
/// The file itself could not be created or written, or the committed path had
/// no file name. A destination directory that is missing or unsafe is reported
/// separately, because the user can act on that distinction.
const WRITE_REFUSED: &str = "mail_export_write_failed";
/// The named destination is not a folder this process may write into: it is
/// missing, is a symlink, is shared with other users, or cannot be named in
/// the JSON result.
const DIRECTORY_INVALID: &str = "mail_export_directory_invalid";
const UNSUPPORTED: &str = "mail_export_unsupported";
/// A fetch refused for a reason the user cannot act on: a dropped connection,
/// a server error, or a malformed response. The export-specific refusals above
/// keep their own codes.
const FETCH_FAILED: &str = "mail_export_fetch_failed";
const CANCELLED: &str = "request_cancelled";
const TIMED_OUT: &str = "request_timed_out";
/// The product size limit for one exported message: above the 20 MiB
/// attachment ceiling and below the transport's 32 MiB response bound. The
/// IMAP fetch enforces it from the literal's announced length, so an
/// over-limit message is refused before its octets are read into memory. The
/// service checks the returned bytes again before writing them.
pub(crate) const MAX_BYTES: usize = 25 * 1024 * 1024;
/// The fixed admission and retrieval deadline, rechecked before the commit
/// point. After exclusive creation the synchronous write completes.
const EXPORT_DEADLINE: Duration = Duration::from_secs(25);
/// One export per account, at most two overall.
const GLOBAL_INFLIGHT: usize = 2;
const ACCOUNT_INFLIGHT: usize = 1;
/// The longest basename, including `.eml`, in bytes.
const MAX_FILENAME: usize = 240;

/// An in-process cancellation signal, observed before every exclusive create.
/// The service raises it when the request is dropped or its client disconnects,
/// and the same signal stops the provider fetch. The commit point is the
/// exclusive create itself: a cancellation seen before it leaves no file, and
/// one seen after it does not delete a completed save.
#[derive(Clone, Default)]
pub(crate) struct Cancellation {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Cancellation {
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves once [`Cancellation::cancel`] has run, including when it ran
    /// before this future was first polled.
    async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Write `bytes` as a new private file and return its path and identity.
///
/// `downloads` is the platform Downloads folder used when `chosen` is `None`;
/// it is created on first use. A chosen directory must already exist, and is
/// never created. The file is always a new one: an existing name or a symlink
/// is never followed or replaced. The service calls this on a blocking worker
/// with an already reduced filename.
pub(crate) fn write_bytes(
    chosen: Option<&Path>,
    downloads: &Path,
    filename: &str,
    bytes: &[u8],
    deadline: Instant,
    cancel: &Cancellation,
) -> Result<Written, &'static str> {
    if cancel.is_cancelled() {
        return Err(CANCELLED);
    }
    if Instant::now() >= deadline {
        return Err(TIMED_OUT);
    }
    write_platform(chosen, downloads, filename, bytes, deadline, cancel)
}

#[cfg(target_os = "linux")]
fn write_platform(
    chosen: Option<&Path>,
    downloads: &Path,
    filename: &str,
    bytes: &[u8],
    deadline: Instant,
    cancel: &Cancellation,
) -> Result<Written, &'static str> {
    // A chosen folder is opened exactly as named and refused when it is
    // missing or unsafe; only the default Downloads folder may be created.
    let (directory, create) = match chosen {
        Some(chosen) => (chosen, false),
        None => (downloads, true),
    };
    // The descriptor pins the whole ancestor chain, so a rename or symlink swap
    // of the path after this point cannot redirect the write.
    let dir = crate::platform::private_fs::directories(directory, &[], create)
        .map_err(|_| DIRECTORY_INVALID)?
        .ok_or(DIRECTORY_INVALID)?;
    write_unique_in(directory, &dir, filename, bytes, deadline, cancel)
}

#[cfg(not(target_os = "linux"))]
fn write_platform(
    _chosen: Option<&Path>,
    _downloads: &Path,
    _filename: &str,
    _bytes: &[u8],
    _deadline: Instant,
    _cancel: &Cancellation,
) -> Result<Written, &'static str> {
    Err(PLATFORM_UNSUPPORTED)
}

/// A safe `.eml` basename built from the untrusted subject hint. Path
/// separators and control characters never survive, the name never begins with
/// a dot, it is length-bounded, and `.eml` is appended exactly once.
pub(crate) fn export_filename(suggested: &str) -> String {
    let base: String = crate::attachment::safe_filename(suggested)
        .chars()
        .map(|c| match c {
            ':' | '"' | '<' | '>' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect();
    // Downloads is shared with native hosts. A subject must never become a
    // device name or an invalid filename there.
    let device = base.split('.').next().unwrap_or("").to_ascii_uppercase();
    let base = if matches!(
        device.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((device.starts_with("COM") || device.starts_with("LPT"))
        && device.len() == 4
        && matches!(device.as_bytes()[3], b'1'..=b'9'))
    {
        format!("message-{base}")
    } else {
        base
    };
    let base = if base == "attachment" {
        "message".to_owned()
    } else {
        base
    };
    let stem = if base.to_lowercase().ends_with(".eml") {
        &base[..base.len() - 4]
    } else {
        base.as_str()
    };
    // A leading dot would hide the file; a trailing dot or space is invalid on
    // some hosts.
    let stem = stem
        .trim_start_matches(['.', ' '])
        .trim_end_matches([' ', '.']);
    let stem = if stem.is_empty() { "message" } else { stem };
    let mut end = stem.len().min(MAX_FILENAME - 4);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}.eml", &stem[..end])
}

/// Stage the bytes in an unnamed inode of the pinned directory, then publish
/// them under the first free candidate name without replacing anything.
///
/// Nothing is named until the file is validated, written and synced, so a
/// failure before the link owns no directory entry: the descriptor is simply
/// dropped and no cleanup path exists to delete a file. `linkat` refuses to
/// replace, so a name that appears in the meantime is a collision (the next
/// candidate is tried) and a file substituted at a candidate name is never
/// removed or overwritten. A retry rechecks the deadline and the cancellation,
/// so neither can commit a file after the operation ended.
#[cfg(target_os = "linux")]
pub(crate) fn write_unique_in(
    directory: &Path,
    dir: &std::fs::File,
    filename: &str,
    bytes: &[u8],
    deadline: Instant,
    cancel: &Cancellation,
) -> Result<Written, &'static str> {
    use std::{
        ffi::{CString, OsStr},
        fs::File,
        io::Write,
        os::fd::{AsRawFd, FromRawFd},
    };
    if cancel.is_cancelled() {
        return Err(CANCELLED);
    }
    if Instant::now() >= deadline {
        return Err(TIMED_OUT);
    }
    let dir_fd = dir.as_raw_fd();
    // The token names the live references in the desktop host's registry. A
    // failure here is still before any file exists.
    let token = export_token()?;
    // O_TMPFILE creates an unnamed regular file in this directory. Without it
    // there is no private staging step, and this build refuses rather than
    // writing a name first and cleaning it up after a failure.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c".".as_ptr(),
            libc::O_TMPFILE | libc::O_WRONLY | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(WRITE_REFUSED);
    }
    let mut staged = unsafe { File::from_raw_fd(fd) };
    // Ownership, mode and inherited ACLs describe the inode that receives the
    // bytes. A staged inode has no directory entry yet, hence no link count.
    if crate::platform::private_fs::validate_private_file(&staged, 0).is_err()
        || staged
            .write_all(bytes)
            .and_then(|_| staged.sync_all())
            .is_err()
    {
        return Err(WRITE_REFUSED);
    }
    // Pin the staged inode and the verified directory before the link: the
    // descriptors keep either object from being recycled, and a failure here
    // must not leave a published name behind. Only a registered host can ever
    // consult them — a headless build (`omamail serve`, the CLI) keeps its
    // reply's token but would otherwise hold two descriptors per save that
    // nothing can resolve.
    let pins = match EXPORT_PIN_SINK.get() {
        Some(_) => Some((pin_file(fd)?, pin_directory(dir_fd)?)),
        None => None,
    };
    let path = Path::new(filename);
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let suffix = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    // The unnamed inode is published through its own descriptor, never by
    // resolving a path again.
    let source = CString::new(format!("/proc/self/fd/{fd}")).map_err(|_| WRITE_REFUSED)?;
    for n in 1..1000 {
        if cancel.is_cancelled() {
            return Err(CANCELLED);
        }
        if Instant::now() >= deadline {
            return Err(TIMED_OUT);
        }
        let candidate = if n == 1 {
            filename.to_owned()
        } else {
            format!("{stem} ({n}){suffix}")
        };
        let Ok(cname) = CString::new(candidate.as_bytes()) else {
            continue;
        };
        // SAFETY: both arguments are single NUL-terminated components; the
        // source follows the staged descriptor and the destination is relative
        // to an already validated directory descriptor.
        let linked = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                source.as_ptr(),
                dir_fd,
                cname.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        };
        if linked == 0 {
            // The host takes ownership of the live references; without a host
            // (a CLI build) there are none to take and the token opens nothing.
            if let Some(sink) = EXPORT_PIN_SINK.get() {
                // A sink was registered when the pins were taken above, so the
                // descriptors that belong with this token are here.
                if let Some((file_pin, dir_pin)) = pins {
                    sink(&token, directory, OsStr::new(&candidate), file_pin, dir_pin);
                }
            }
            return Ok(Written {
                path: directory.join(&candidate),
                export_token: token,
            });
        }
        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::AlreadyExists {
            continue;
        }
        return Err(WRITE_REFUSED);
    }
    Err(WRITE_REFUSED)
}

/// Run the writer's real publication path on bytes the caller already holds:
/// stage in the destination, pin, `linkat` without replacing, and hand the live
/// references to the registered sink, exactly as `mail.exportEml` does after its
/// fetch. It exists for the native desktop crate's handoff test, which resolves
/// the returned token in its own registry; it is not part of the shipped
/// surface.
#[cfg(all(feature = "test-support", target_os = "linux"))]
#[doc(hidden)]
pub fn write_export_for_test(
    directory: &Path,
    filename: &str,
    bytes: &[u8],
) -> Result<String, &'static str> {
    let dir = crate::platform::private_fs::directories(directory, &[], false)
        .map_err(|_| DIRECTORY_INVALID)?
        .ok_or(DIRECTORY_INVALID)?;
    let written = write_unique_in(
        directory,
        &dir,
        filename,
        bytes,
        Instant::now() + EXPORT_DEADLINE,
        &Cancellation::default(),
    )?;
    Ok(written.export_token)
}

/// An opaque, unguessable token naming one export's live references. 256 bits
/// from the kernel CSPRNG, hex encoded. A failure is a refusal before any file
/// exists, never a weaker or guessable name.
#[cfg(target_os = "linux")]
fn export_token() -> Result<String, &'static str> {
    use std::fmt::Write as _;
    let mut bytes = [0u8; 32];
    let mut filled = 0usize;
    while filled < bytes.len() {
        // SAFETY: the destination is valid for `bytes.len() - filled` bytes.
        let n = unsafe {
            libc::getrandom(bytes[filled..].as_mut_ptr().cast(), bytes.len() - filled, 0)
        };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(WRITE_REFUSED);
        }
        filled += n as usize;
    }
    let mut token = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

/// A live `O_PATH` reference to the staged inode. Reopening through the staged
/// descriptor's own `/proc` link names exactly the inode the link publishes; it
/// never resolves the destination path again.
#[cfg(target_os = "linux")]
fn pin_file(staged_fd: std::os::fd::RawFd) -> Result<std::os::fd::OwnedFd, &'static str> {
    use std::{
        ffi::CString,
        os::fd::{FromRawFd, OwnedFd},
    };
    let source = CString::new(format!("/proc/self/fd/{staged_fd}")).map_err(|_| WRITE_REFUSED)?;
    // SAFETY: `source` is NUL-terminated; O_PATH keeps a reference without
    // granting I/O on the file.
    let fd = unsafe { libc::open(source.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd >= 0 {
        return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    // A kernel that cannot reopen through `/proc` still gets a live reference
    // by duplicating the staged descriptor, which names the same inode.
    let fd = unsafe { libc::fcntl(staged_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(WRITE_REFUSED);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A live `O_PATH` reference to the verified destination directory.
#[cfg(target_os = "linux")]
fn pin_directory(dir_fd: std::os::fd::RawFd) -> Result<std::os::fd::OwnedFd, &'static str> {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: "." is resolved relative to the live, validated directory
    // descriptor; O_PATH keeps a reference to the directory inode itself.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c".".as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(WRITE_REFUSED);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The process-wide concurrency ceiling. Every dispatch in this backend
/// process shares one of these, so different accounts share the same process
/// limit. Tests build their own, so they neither contend with each other nor
/// leave permits held for an unrelated case.
pub(crate) struct ExportLimits {
    global: Arc<Semaphore>,
    accounts: std::sync::Mutex<HashMap<String, Arc<Semaphore>>>,
    in_flight: Arc<std::sync::Mutex<HashSet<(String, String)>>>,
}

/// Owns one duplicate-admission slot until the export ends. Dropping it on any
/// exit path frees the (account, message) pair for a later request.
struct InFlight {
    key: (String, String),
    set: Arc<std::sync::Mutex<HashSet<(String, String)>>>,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.key);
    }
}

impl ExportLimits {
    pub(crate) fn new() -> Self {
        Self {
            global: Arc::new(Semaphore::new(GLOBAL_INFLIGHT)),
            accounts: std::sync::Mutex::new(HashMap::new()),
            in_flight: Arc::new(std::sync::Mutex::new(HashSet::new())),
        }
    }

    fn account(&self, account: &str) -> Arc<Semaphore> {
        let mut accounts = self
            .accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        accounts
            .entry(account.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(ACCOUNT_INFLIGHT)))
            .clone()
    }

    /// Refuse a request whose (account, message) pair is already exporting,
    /// before any scarce capacity is taken. The returned guard releases the
    /// slot when dropped, so a later identical request is admitted again.
    fn admit(&self, account: &str, id: &str) -> Result<InFlight, &'static str> {
        let key = (account.to_owned(), id.to_owned());
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !in_flight.insert(key.clone()) {
            return Err("mail_export_in_flight");
        }
        Ok(InFlight {
            key,
            set: self.in_flight.clone(),
        })
    }

    /// Take the account permit first, then the global one. A queued second
    /// request for the same account therefore holds no global permit, so it can
    /// never starve a different account. Both waits share the operation
    /// deadline.
    async fn acquire(
        &self,
        account: &str,
        deadline: tokio::time::Instant,
    ) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), &'static str> {
        let global = self.global.clone();
        let account = self.account(account);
        let account = tokio::time::timeout_at(deadline, account.acquire_owned())
            .await
            .map_err(|_| TIMED_OUT)?
            .map_err(|_| CANCELLED)?;
        let global = tokio::time::timeout_at(deadline, global.acquire_owned())
            .await
            .map_err(|_| TIMED_OUT)?
            .map_err(|_| CANCELLED)?;
        Ok((account, global))
    }
}

static PROCESS_LIMITS: OnceLock<ExportLimits> = OnceLock::new();

/// The concurrency ceiling every dispatch in this backend process shares.
pub(crate) fn process_limits() -> &'static ExportLimits {
    PROCESS_LIMITS.get_or_init(ExportLimits::new)
}

/// The fixed per-request controls. The token names the provider fetch in the
/// IMAP cancel registry; the signal lets the export stop it before commit.
/// Cloning shares both, so the drop guard can cancel a request it did not make.
#[derive(Clone)]
pub(crate) struct ExportControl {
    pub(crate) token: String,
    cancel: Cancellation,
}

impl ExportControl {
    pub(crate) fn new() -> Self {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Self {
            token: format!("export-{}-{sequence}", std::process::id()),
            cancel: Cancellation::default(),
        }
    }
}

/// Stop the provider fetch when the export is dropped before it commits. The
/// synchronous write cannot be interrupted: once it starts, the operation
/// returns success, so the guard is disarmed at that point rather than
/// cancelling a file that is already on disk.
struct ControlGuard {
    account: String,
    token: String,
    cancel: Cancellation,
    armed: bool,
}

impl ControlGuard {
    fn new(account: &str, control: &ExportControl) -> Self {
        Self {
            account: account.to_owned(),
            token: control.token.clone(),
            cancel: control.cancel.clone(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ControlGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        self.cancel.cancel();
        let account = std::mem::take(&mut self.account);
        let token = std::mem::take(&mut self.token);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = crate::providers::imap::call(
                    "imap.cancel",
                    &json!({"accountId": account, "requestToken": token}),
                )
                .await;
            });
        }
    }
}

/// Fetches one account-qualified message's exact bytes. The backend supplies
/// the IMAP-backed adapter; the request token is what the IMAP cancel registry
/// can name.
pub(crate) trait ExportAdapter: Send + Sync {
    fn raw<'a>(
        &'a self,
        account: &'a super::Account,
        id: &'a str,
        incarnation: Option<&'a str>,
        request_token: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, &'static str>> + Send + 'a>>;
}

/// Save one message. Only Outlook and generic IMAP have a raw-message path, so
/// any other provider is refused before an account is touched. The result is
/// `{path, filename, directory, bytes, exportToken}` for the file that was
/// committed; the token is an opaque name for the live references the writer
/// pinned, never shown to the user.
pub(crate) async fn export_with(
    request: ExportRequest,
    adapter: &impl ExportAdapter,
    downloads: &Path,
    refusals: &Value,
    limits: &ExportLimits,
    control: &ExportControl,
) -> Result<Value, &'static str> {
    export_inner(
        request,
        adapter,
        downloads,
        refusals,
        limits,
        control,
        platform_supported(),
    )
    .await
}

/// The service with an explicit platform verdict, so a test on a supported
/// host can prove that an unsupported platform refuses before any adapter
/// call and without creating a file.
#[cfg(test)]
pub(crate) async fn export_without_platform(
    request: ExportRequest,
    adapter: &impl ExportAdapter,
    downloads: &Path,
    refusals: &Value,
    limits: &ExportLimits,
    control: &ExportControl,
) -> Result<Value, &'static str> {
    export_inner(
        request, adapter, downloads, refusals, limits, control, false,
    )
    .await
}

async fn export_inner(
    request: ExportRequest,
    adapter: &impl ExportAdapter,
    downloads: &Path,
    refusals: &Value,
    limits: &ExportLimits,
    control: &ExportControl,
    platform: bool,
) -> Result<Value, &'static str> {
    if !platform {
        return Err(PLATFORM_UNSUPPORTED);
    }
    if !matches!(request.account.provider, Provider::Outlook | Provider::Imap) {
        return Err(UNSUPPORTED);
    }
    if !crate::providers::can(request.account.provider.id(), "emlExport", refusals) {
        return Err(UNSUPPORTED);
    }
    // The result names the destination as JSON strings. A path that is not
    // valid UTF-8 can never be reported, so it is refused before any fetch
    // rather than after the file is already committed.
    if request
        .directory
        .as_deref()
        .unwrap_or(downloads)
        .to_str()
        .is_none()
    {
        return Err(DIRECTORY_INVALID);
    }
    // Reject a malformed `<uid>:<folder>` before any credential or network
    // work, and derive the canonical identity for admission. Leading zeros on
    // the UID (e.g. "01:INBOX") must not make the same message look distinct.
    let (uid, folder) = crate::providers::imap::message_id(&request.id)
        .map_err(|_| "mail_export_message_invalid")?;
    let canonical_id = format!("{uid}:{folder}");

    // A repeated (account, message) request is refused, not queued behind the
    // one already saving it. This happens before the cancellation guard exists,
    // so a refusal never cancels an in-flight export that shares a control.
    let _admission = limits.admit(&request.account.id, &canonical_id)?;

    let mut guard = ControlGuard::new(&request.account.id, control);
    let result = run_export(&request, adapter, downloads, limits, control).await;
    // `Ok` means the complete file is committed. A cancellation that lost the
    // race must not also be reported as a failure, and the guard must not
    // cancel the provider fetch that produced the file.
    if result.is_ok() {
        guard.disarm();
    }
    result
}

async fn run_export(
    request: &ExportRequest,
    adapter: &impl ExportAdapter,
    downloads: &Path,
    limits: &ExportLimits,
    control: &ExportControl,
) -> Result<Value, &'static str> {
    let deadline = tokio::time::Instant::now() + EXPORT_DEADLINE;
    if control.cancel.is_cancelled() {
        return Err(CANCELLED);
    }
    // The ceiling and the fetch both sit under the operation deadline, and both
    // stop as soon as a cancellation is observed.
    let _permits = tokio::select! {
        biased;
        _ = control.cancel.cancelled() => return Err(CANCELLED),
        result = limits.acquire(&request.account.id, deadline) => result?,
    };
    let bytes = tokio::select! {
        biased;
        _ = control.cancel.cancelled() => return Err(CANCELLED),
        result = tokio::time::timeout_at(
            deadline,
            adapter.raw(
                &request.account,
                &request.id,
                request.incarnation.as_deref(),
                &control.token,
            ),
        ) => result.map_err(|_| TIMED_OUT)?.map_err(map_fetch_error)?,
    };
    // The transport already refuses an over-limit literal from its length
    // header; the returned bytes are checked again before anything is created.
    if bytes.len() > MAX_BYTES {
        return Err("mail_export_too_large");
    }

    let filename = export_filename(&request.suggested_name);
    let byte_count = bytes.len();
    let directory = request.directory.clone();
    let downloads = downloads.to_path_buf();
    let deadline = deadline.into_std();
    let cancel = control.cancel.clone();
    // Storage is synchronous create/write/fsync, so it runs on a blocking
    // worker rather than a Tokio worker. The exclusive create is the commit
    // point: a cancellation or an expired deadline observed before it leaves no
    // file; after it the write completes and success is returned.
    let written = tokio::task::spawn_blocking(move || {
        write_bytes(
            directory.as_deref(),
            &downloads,
            &filename,
            &bytes,
            deadline,
            &cancel,
        )
    })
    .await
    .map_err(|_| CANCELLED)??;
    let filename = written
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or(WRITE_REFUSED)?;
    let directory = written
        .path
        .parent()
        .map(Path::to_path_buf)
        .ok_or(WRITE_REFUSED)?;
    Ok(json!({
        "path": written.path,
        "filename": filename,
        "directory": directory,
        "bytes": byte_count,
        // The desktop host's Open-folder check names this token; the writer's
        // live references are the only thing it can open.
        "exportToken": written.export_token,
    }))
}

/// A stable, user-facing code for a fetch that failed. Export-specific
/// refusals keep their own code so the client can say what went wrong; every
/// other transport or server failure is the same refusal to save.
fn map_fetch_error(error: &'static str) -> &'static str {
    match error {
        "mail_export_too_large"
        | "mail_export_message_missing"
        | "mail_export_message_invalid"
        | "mail_export_message_stale"
        | "mail_export_incomplete"
        | CANCELLED
        | TIMED_OUT => error,
        _ => FETCH_FAILED,
    }
}
