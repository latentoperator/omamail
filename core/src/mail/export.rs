//! Save one message's original bytes as a private `.eml` file.
//!
//! This module owns the untrusted filename policy, the destination rules, and
//! the handle-anchored writer. The export service slice supplies a provider's
//! exact bytes; nothing here fetches mail or reads an account.

// Until the export service is wired up, tests are the only caller, and the
// Linux-only writer cannot run on the other platforms.
#![cfg_attr(not(test), allow(dead_code))]

use super::ExportRequest;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

/// The platform refuses to write. Only Linux writes exports; Windows, macOS,
/// iOS and Android report the feature unavailable instead of falling back to a
/// path-based write.
#[cfg(not(target_os = "linux"))]
pub(crate) const PLATFORM_UNSUPPORTED: &str = "mail_export_platform_unsupported";
const WRITE_FAILED: &str = "mail_export_write_failed";
const CANCELLED: &str = "request_cancelled";
const TIMED_OUT: &str = "request_timed_out";
/// The product size limit for one exported message: above the 20 MiB
/// attachment ceiling and below the transport's 32 MiB response bound. The
/// IMAP fetch enforces it from the literal's announced length, so an
/// over-limit message is refused before its octets are read into memory.
pub(crate) const MAX_BYTES: usize = 25 * 1024 * 1024;
/// The longest basename, including `.eml`, in bytes.
const MAX_FILENAME: usize = 240;

/// An in-process cancellation signal, observed before every exclusive create.
/// The export service raises it when the request is dropped or its client
/// disconnects. The commit point is the exclusive create itself: a cancellation
/// seen before it leaves no file, and one seen after it does not delete a
/// completed save.
#[derive(Clone, Default)]
pub(crate) struct Cancellation {
    cancelled: Arc<AtomicBool>,
}

impl Cancellation {
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Write `bytes` as a new private file and return its path.
///
/// `downloads` is the platform Downloads folder used when the request names no
/// directory; it is created on first use. A directory the request names must
/// already exist, and is never created. The file is always a new one: an
/// existing name or a symlink is never followed or replaced.
pub(crate) fn write(
    request: &ExportRequest,
    bytes: &[u8],
    downloads: &Path,
    deadline: Instant,
    cancel: &Cancellation,
) -> Result<PathBuf, &'static str> {
    if cancel.is_cancelled() {
        return Err(CANCELLED);
    }
    if Instant::now() >= deadline {
        return Err(TIMED_OUT);
    }
    let filename = export_filename(&request.suggested_name);
    write_platform(
        request.directory.as_deref(),
        downloads,
        &filename,
        bytes,
        deadline,
        cancel,
    )
}

#[cfg(target_os = "linux")]
fn write_platform(
    chosen: Option<&Path>,
    downloads: &Path,
    filename: &str,
    bytes: &[u8],
    deadline: Instant,
    cancel: &Cancellation,
) -> Result<PathBuf, &'static str> {
    // A chosen folder is opened exactly as named and refused when it is
    // missing; only the default Downloads folder may be created.
    let (directory, create) = match chosen {
        Some(chosen) => (chosen, false),
        None => (downloads, true),
    };
    // The descriptor pins the whole ancestor chain, so a rename or symlink swap
    // of the path after this point cannot redirect the write.
    let dir = crate::platform::private_fs::directories(directory, &[], create)
        .map_err(|_| WRITE_FAILED)?
        .ok_or(WRITE_FAILED)?;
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
) -> Result<PathBuf, &'static str> {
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

/// Create the file exclusively relative to the pinned directory handle, then
/// validate it and write the bytes. `O_NOFOLLOW` and `O_EXCL` mean a symlink or
/// an existing name is never followed or replaced; a collision retries the next
/// numbered name. Both the deadline and the cancellation are rechecked before
/// every attempt, so a retry cannot outlive the operation or commit after a
/// disconnect. Nothing is created before the first exclusive create, so a
/// refusal here leaves no file at all.
#[cfg(target_os = "linux")]
pub(crate) fn write_unique_in(
    directory: &Path,
    dir: &std::fs::File,
    filename: &str,
    bytes: &[u8],
    deadline: Instant,
    cancel: &Cancellation,
) -> Result<PathBuf, &'static str> {
    use std::{
        ffi::CString,
        fs::File,
        io::Write,
        os::fd::{AsRawFd, FromRawFd},
    };
    let path = Path::new(filename);
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let suffix = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    let dir_fd = dir.as_raw_fd();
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
        // SAFETY: a single NUL-terminated component with no separator, opened
        // relative to an already validated directory descriptor.
        let fd = unsafe {
            libc::openat(
                dir_fd,
                cname.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd >= 0 {
            let mut file = unsafe { File::from_raw_fd(fd) };
            // The descriptor now owns the name, so ownership, link count, mode
            // and inherited ACLs describe the file that receives the bytes.
            if crate::platform::private_fs::validate_private_file(&file).is_err()
                || file.write_all(bytes).and_then(|_| file.sync_all()).is_err()
            {
                // SAFETY: this call created the name and still holds its
                // descriptor, so the unlink removes exactly what it created.
                unsafe { libc::unlinkat(dir_fd, cname.as_ptr(), 0) };
                return Err(WRITE_FAILED);
            }
            return Ok(directory.join(&candidate));
        }
        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::AlreadyExists {
            continue;
        }
        return Err(WRITE_FAILED);
    }
    Err(WRITE_FAILED)
}
