use super::export::{
    Cancellation, ExportAdapter, ExportControl, ExportLimits, MAX_BYTES, Written, export_filename,
    export_with, export_without_platform, write_bytes, write_unique_in,
};
use super::tests::{account_fixture, fixture_tree, isolated};
use super::{Account, ExportRequest, Provider};
use serde_json::{Value, json};
use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, Semaphore};

fn scratch(name: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "omamail-export-{}-{}-{}",
        std::process::id(),
        name,
        N.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn future() -> Instant {
    Instant::now() + Duration::from_secs(3600)
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn request() -> ExportRequest {
    ExportRequest {
        account: Account {
            id: "imap:person@example.test".into(),
            provider: Provider::Imap,
        },
        id: "42:INBOX".into(),
        suggested_name: "Project update".into(),
        directory: None,
        incarnation: Some("1".into()),
    }
}

fn write_to(
    directory: Option<&Path>,
    downloads: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<Written, &'static str> {
    write_bytes(
        directory,
        downloads,
        &export_filename(name),
        bytes,
        future(),
        &Cancellation::default(),
    )
}

#[test]
fn a_chosen_folder_must_be_an_absolute_plain_path() {
    if isolated() {
        return;
    }
    let fixture = account_fixture(json!({
        "version": 1,
        "activeId": "imap:owner@example.org",
        "accounts": [{"provider": "imap", "email": "owner@example.org",
            "imap": {"username": "owner@example.org"}}]
    }));
    let before = fixture_tree(&fixture.root);
    let parse = |directory: Value| {
        ExportRequest::try_from(&json!({
            "account": "imap:owner@example.org", "id": "1:INBOX", "directory": directory
        }))
        .map(|request| request.directory)
    };
    assert_eq!(
        parse(json!("/home/owner/Mail")),
        Ok(Some(PathBuf::from("/home/owner/Mail")))
    );
    for refused in [
        json!(""),
        json!("Mail"),
        json!("./Mail"),
        json!("/home/owner/../other"),
        json!("/home/owner/./Mail"),
        json!("/home/owner//Mail"),
        json!("/home/owner/Mail/"),
        json!("/home/owner/Mail\n"),
        json!("/home/owner/\u{0}Mail"),
        json!(null),
        json!(7),
    ] {
        assert_eq!(parse(refused.clone()), Err("invalid_params"), "{refused}");
    }
    let request =
        ExportRequest::try_from(&json!({"account": "imap:owner@example.org", "id": "1:INBOX"}))
            .unwrap();
    assert_eq!(request.directory, None, "no folder means Downloads");
    assert_eq!(fixture_tree(&fixture.root), before);
}

#[test]
fn export_requires_an_explicit_account_without_creating_state() {
    if isolated() {
        return;
    }
    let fixture = account_fixture(json!({
        "version": 1,
        "activeId": "imap:owner@example.org",
        "accounts": [{"provider": "imap", "email": "owner@example.org",
            "imap": {"username": "owner@example.org"}}]
    }));
    let before = fixture_tree(&fixture.root);
    assert_eq!(
        ExportRequest::try_from(&json!({"id": "1:INBOX"})).map(|_| ()),
        Err("invalid_params")
    );
    // No id ever falls back to the registry's active account.
    for account in [
        "",
        "imap:missing@example.org",
        "imap:owner@example.org\n",
        "imap:owner@example.org\r",
        "imap:owner@example.org\r\n",
        "imap:owner@example.org\0",
    ] {
        assert_eq!(
            ExportRequest::try_from(&json!({"account": account, "id": "1:INBOX"})).map(|_| ()),
            Err("mail_account_unknown")
        );
        assert_eq!(fixture_tree(&fixture.root), before);
    }
    for params in [
        json!({"account": "imap:owner@example.org", "id": "1:INBOX", "path": "/tmp/other.eml"}),
        json!({"account": "imap:owner@example.org", "id": "1:INBOX", "suggestedName": "subject\n"}),
        json!({"account": "imap:owner@example.org", "id": "1:INBOX\0"}),
    ] {
        assert_eq!(
            ExportRequest::try_from(&params).map(|_| ()),
            Err("invalid_params")
        );
        assert_eq!(fixture_tree(&fixture.root), before);
    }
    let request =
        ExportRequest::try_from(&json!({"account": "imap:owner@example.org", "id": "1:INBOX"}))
            .unwrap();
    assert_eq!(request.account.id, "imap:owner@example.org");
    assert_eq!(fixture_tree(&fixture.root), before);
}

#[test]
fn names_are_safe_and_get_one_eml_suffix() {
    assert_eq!(export_filename("Project update"), "Project update.eml");
    assert_eq!(export_filename("report.eml"), "report.eml");
    assert_eq!(export_filename("report.EML"), "report.eml");
    assert_eq!(export_filename("../../x\\invoice"), "invoice.eml");
    assert_eq!(export_filename(""), "message.eml");
    assert_eq!(export_filename(".."), "message.eml");
    assert_eq!(export_filename("a\nb"), "a_b.eml");
    assert_eq!(
        export_filename("Re: Project update?"),
        "Re_ Project update_.eml"
    );
    assert_eq!(export_filename("NUL.eml"), "message-NUL.eml");
    assert_eq!(export_filename("com1"), "message-com1.eml");
    assert_eq!(export_filename("AUX.notes.eml"), "message-AUX.notes.eml");
    // A dot prefix would hide the file; a control character must never reach
    // the filesystem.
    assert_eq!(export_filename(".hidden.notes"), "hidden.notes.eml");
    assert_eq!(export_filename("..."), "message.eml");
    assert_eq!(export_filename("\u{7}bell"), "_bell.eml");
    assert_eq!(export_filename("trailing. "), "trailing.eml");
    let long = export_filename(&format!("{}.eml", "x".repeat(400)));
    assert!(long.len() <= 240);
    let wide = "é".repeat(400);
    for raw in [
        "../../x\\invoice",
        "..",
        ".hidden",
        "a/b/c",
        "a\\b",
        "\u{0}\u{1f}",
        wide.as_str(),
    ] {
        let name = export_filename(raw);
        assert!(name.ends_with(".eml"), "{name}");
        assert!(!name.contains(['/', '\\']), "{name}");
        assert!(!name.starts_with('.'), "{name}");
        assert!(!name.chars().any(char::is_control), "{name}");
        assert!(name.len() <= 240, "{name}");
    }
}

#[test]
fn duplicate_names_never_overwrite() {
    let dir = scratch("dup");
    let first = write_to(Some(&dir), &dir, "note.eml", b"one").unwrap();
    let second = write_to(Some(&dir), &dir, "note.eml", b"two").unwrap();
    assert_eq!(first.path.file_name().unwrap(), "note.eml");
    assert_eq!(second.path.file_name().unwrap(), "note (2).eml");
    assert_eq!(fs::read(&first.path).unwrap(), b"one");
    assert_eq!(fs::read(&second.path).unwrap(), b"two");
    assert_eq!(mode(&first.path), 0o600);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_symlink_target_is_never_followed_and_permits_are_private() {
    let dir = scratch("link");
    let victim = dir.join("victim");
    fs::write(&victim, b"keep").unwrap();
    std::os::unix::fs::symlink(&victim, dir.join("note.eml")).unwrap();
    let saved = write_to(Some(&dir), &dir, "note.eml", b"payload").unwrap();
    assert_eq!(saved.path.file_name().unwrap(), "note (2).eml");
    assert_eq!(
        fs::read(&victim).unwrap(),
        b"keep",
        "the link target is intact"
    );
    assert_eq!(mode(&saved.path), 0o600);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_symlinked_destination_is_refused() {
    let dir = scratch("linked-dir");
    let target = dir.join("target");
    fs::create_dir(&target).unwrap();
    let link = dir.join("chosen");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_eq!(
        write_to(Some(&link), &dir, "note.eml", b"payload"),
        Err("mail_export_directory_invalid")
    );
    assert_eq!(
        fs::read_dir(&target).unwrap().count(),
        0,
        "nothing is written through the link"
    );
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_world_writable_destination_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("shared");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        write_to(Some(&dir), &dir, "note.eml", b"payload"),
        Err("mail_export_directory_invalid")
    );
    assert_eq!(
        fs::read_dir(&dir).unwrap().count(),
        0,
        "no file is created in a shared directory"
    );
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_chosen_folder_is_written_to_but_never_created() {
    let dir = scratch("chosen");
    let chosen = dir.join("Mail");
    fs::create_dir(&chosen).unwrap();
    let unused = dir.join("Downloads");
    let saved = write_to(Some(&chosen), &unused, "Project update", b"body").unwrap();
    assert_eq!(saved.path, chosen.join("Project update.eml"));
    assert_eq!(fs::read(&saved.path).unwrap(), b"body");
    assert!(
        !unused.exists(),
        "a chosen folder is used instead of Downloads"
    );

    let missing = dir.join("not-there");
    assert_eq!(
        write_to(Some(&missing), &unused, "Project update", b"body"),
        Err("mail_export_directory_invalid")
    );
    assert!(!missing.exists(), "a chosen folder is never created");

    let saved = write_to(None, &unused, "Project update", b"body").unwrap();
    assert_eq!(
        saved.path,
        unused.join("Project update.eml"),
        "Downloads is created on first use"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn committed_bytes_are_exactly_the_input() {
    let dir = scratch("bytes");
    let downloads = dir.join("Downloads");
    // CRLF, an 8-bit body, NUL and a binary attachment must all survive.
    let bytes: Vec<u8> =
        b"Subject: hi\r\nContent-Type: multipart/mixed\r\n\r\nbody \xc3\xa9\r\n\x00\x01\x80\xff"
            .to_vec();
    let saved = write_to(None, &downloads, "Subject: hi", &bytes).unwrap();
    assert_eq!(saved.path, downloads.join("Subject_ hi.eml"));
    assert_eq!(fs::read(&saved.path).unwrap(), bytes);
    assert_eq!(mode(&saved.path), 0o600);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_parent_directory_swap_does_not_redirect_the_write() {
    let dir = scratch("swap");
    let target = dir.join("Downloads");
    fs::create_dir_all(&target).unwrap();
    // Anchor the directory exactly as the export path does, then swap the
    // path for a symlink before the write.
    let anchored = crate::platform::private_fs::directories(&target, &[], true)
        .unwrap()
        .unwrap();
    let outside = dir.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let renamed = dir.join("Downloads-original");
    fs::rename(&target, &renamed).unwrap();
    std::os::unix::fs::symlink(&outside, &target).unwrap();
    write_unique_in(
        &target,
        &anchored,
        "note.eml",
        b"payload",
        future(),
        &Cancellation::default(),
    )
    .unwrap();
    assert!(
        renamed.join("note.eml").exists(),
        "written to the anchored directory"
    );
    assert!(
        !outside.join("note.eml").exists(),
        "not redirected through the symlink"
    );
    assert_eq!(fs::read(renamed.join("note.eml")).unwrap(), b"payload");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_collision_does_not_bypass_an_expired_deadline() {
    let dir = scratch("deadline-collision");
    fs::write(dir.join("note.eml"), b"existing").unwrap();
    let anchored = crate::platform::private_fs::directories(&dir, &[], true)
        .unwrap()
        .unwrap();
    let result = write_unique_in(
        &dir,
        &anchored,
        "note.eml",
        b"payload",
        Instant::now() - Duration::from_secs(1),
        &Cancellation::default(),
    );
    assert_eq!(result, Err("request_timed_out"));
    assert_eq!(
        fs::read_dir(&dir).unwrap().count(),
        1,
        "no extra file is created"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_cancelled_export_creates_nothing() {
    let dir = scratch("cancel");
    let downloads = dir.join("Downloads");
    let cancel = Cancellation::default();
    cancel.cancel();
    assert_eq!(
        write_bytes(
            None,
            &downloads,
            "Project update.eml",
            b"payload",
            future(),
            &cancel
        ),
        Err("request_cancelled")
    );
    assert!(
        !downloads.exists(),
        "a cancelled export creates no directory and no file"
    );

    // The same holds after the destination is anchored: the exclusive create is
    // the commit point, so a cancellation before it leaves nothing behind.
    let anchored = crate::platform::private_fs::directories(&dir, &[], true)
        .unwrap()
        .unwrap();
    let cancelled = Cancellation::default();
    cancelled.cancel();
    assert_eq!(
        write_unique_in(
            &dir,
            &anchored,
            "note.eml",
            b"payload",
            future(),
            &cancelled
        ),
        Err("request_cancelled")
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_expired_deadline_creates_nothing() {
    let dir = scratch("deadline");
    let downloads = dir.join("Downloads");
    assert_eq!(
        write_bytes(
            None,
            &downloads,
            "Project update.eml",
            b"payload",
            Instant::now() - Duration::from_secs(1),
            &Cancellation::default(),
        ),
        Err("request_timed_out")
    );
    assert!(!downloads.exists(), "an expired deadline writes nothing");
    fs::remove_dir_all(dir).unwrap();
}

// --- The bounded service: admission, deadline, cancellation and result ---

/// A fetch that returns a fixed payload (or a fixed refusal) and counts calls,
/// so a refusal before the fetch can be shown to have made none.
struct Fake {
    payload: Result<Vec<u8>, &'static str>,
    calls: AtomicUsize,
}

impl Fake {
    fn ok(bytes: &[u8]) -> Self {
        Self {
            payload: Ok(bytes.to_vec()),
            calls: AtomicUsize::new(0),
        }
    }

    fn refused(code: &'static str) -> Self {
        Self {
            payload: Err(code),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ExportAdapter for Fake {
    fn raw<'a>(
        &'a self,
        _account: &'a Account,
        _id: &'a str,
        _incarnation: Option<&'a str>,
        _request_token: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, &'static str>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let payload = self.payload.clone();
        Box::pin(async move { payload })
    }
}

/// A fetch that stays in flight long enough for another export to be
/// attempted, and records how many ran at once.
struct Counting {
    current: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

impl Counting {
    fn new() -> Self {
        Self {
            current: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl ExportAdapter for Counting {
    fn raw<'a>(
        &'a self,
        _account: &'a Account,
        _id: &'a str,
        _incarnation: Option<&'a str>,
        _request_token: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, &'static str>> + Send + 'a>> {
        let current = self.current.clone();
        let peak = self.peak.clone();
        Box::pin(async move {
            let now = current.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            current.fetch_sub(1, Ordering::SeqCst);
            Ok(b"Subject: hi\r\n\r\nbody".to_vec())
        })
    }
}

/// A fetch that never answers, so the operation deadline is what ends it.
struct Hanging {
    started: Arc<Notify>,
}

impl ExportAdapter for Hanging {
    fn raw<'a>(
        &'a self,
        _account: &'a Account,
        _id: &'a str,
        _incarnation: Option<&'a str>,
        _request_token: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, &'static str>> + Send + 'a>> {
        let started = self.started.clone();
        Box::pin(async move {
            started.notify_one();
            std::future::pending::<Result<Vec<u8>, &'static str>>().await
        })
    }
}

fn request_for(account: &str) -> ExportRequest {
    let mut request = request();
    request.account.id = account.to_owned();
    request
}

async fn export(
    adapter: &impl ExportAdapter,
    request: ExportRequest,
    downloads: &Path,
    refusals: &Value,
) -> Result<Value, &'static str> {
    export_with(
        request,
        adapter,
        downloads,
        refusals,
        &ExportLimits::new(),
        &ExportControl::new(),
    )
    .await
}

/// Shared admission limits, with a fresh control per request, so concurrent
/// callers are admitted by the same ceiling.
async fn export_limited(
    adapter: &impl ExportAdapter,
    request: ExportRequest,
    downloads: &Path,
    limits: &ExportLimits,
) -> Result<Value, &'static str> {
    export_with(
        request,
        adapter,
        downloads,
        &Value::Null,
        limits,
        &ExportControl::new(),
    )
    .await
}

#[tokio::test]
async fn a_committed_export_reports_the_exact_file_and_bytes() {
    let dir = scratch("service-commit");
    let bytes = b"Subject: hi\r\n\r\nbody \xc3\xa9\x00\xff";
    let result = export(&Fake::ok(bytes), request(), &dir, &Value::Null)
        .await
        .unwrap();
    assert_eq!(result["filename"], "Project update.eml");
    assert_eq!(result["bytes"], bytes.len());
    assert_eq!(result["directory"], json!(dir));
    assert_eq!(result["path"], json!(dir.join("Project update.eml")));
    assert_eq!(
        fs::read(result["path"].as_str().unwrap()).unwrap(),
        bytes,
        "the committed file holds the exact fetched bytes"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_unsupported_provider_is_refused_before_any_fetch() {
    let dir = scratch("service-provider");
    let mut request = request();
    request.account.provider = Provider::Gmail;
    let adapter = Fake::ok(b"body");
    assert_eq!(
        export(&adapter, request, &dir, &Value::Null).await,
        Err("mail_export_unsupported")
    );
    assert_eq!(adapter.calls(), 0, "no fetch is attempted");
    assert!(fs::read_dir(&dir).unwrap().next().is_none());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_account_refusal_removes_the_export_capability() {
    let dir = scratch("service-refusal");
    let adapter = Fake::ok(b"body");
    assert_eq!(
        export(
            &adapter,
            request(),
            &dir,
            &json!({"emlExport": "the account does not permit downloads"})
        )
        .await,
        Err("mail_export_unsupported")
    );
    assert_eq!(adapter.calls(), 0);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn malformed_message_ids_use_the_export_refusal() {
    let dir = scratch("service-id");
    for id in [
        "",
        "INBOX",
        "0:INBOX",
        "4294967296:INBOX",
        "1:",
        "1:IN\nBOX",
    ] {
        let mut request = request();
        request.id = id.into();
        let adapter = Fake::ok(b"body");
        assert_eq!(
            export(&adapter, request, &dir, &Value::Null).await,
            Err("mail_export_message_invalid"),
            "{id}"
        );
        assert_eq!(adapter.calls(), 0, "{id}");
    }
    assert!(fs::read_dir(&dir).unwrap().next().is_none());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_fetch_refusal_keeps_its_codes_and_names_anything_else_a_save_refusal() {
    let dir = scratch("service-fetch");
    for (from, expected) in [
        ("mail_export_message_missing", "mail_export_message_missing"),
        ("mail_export_too_large", "mail_export_too_large"),
        ("mail_export_incomplete", "mail_export_incomplete"),
        ("imap_command_failed", "mail_export_fetch_failed"),
        ("mail_connection_closed", "mail_export_fetch_failed"),
        ("auth_signed_out", "mail_export_fetch_failed"),
    ] {
        assert_eq!(
            export(&Fake::refused(from), request(), &dir, &Value::Null).await,
            Err(expected),
            "{from}"
        );
    }
    assert!(fs::read_dir(&dir).unwrap().next().is_none());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_over_limit_payload_is_refused_before_writing() {
    let dir = scratch("service-large");
    let adapter = Fake::ok(&vec![0u8; MAX_BYTES + 1]);
    assert_eq!(
        export(&adapter, request(), &dir, &Value::Null).await,
        Err("mail_export_too_large")
    );
    assert!(fs::read_dir(&dir).unwrap().next().is_none());
    fs::remove_dir_all(dir).unwrap();
}

// A repeated request for the same message is refused, not queued: only one
// (account, message) pair is ever in flight, and the others get a refusal
// rather than waiting their turn to write a second copy.
#[tokio::test]
async fn a_duplicate_request_is_refused_not_queued() {
    let dir = scratch("service-duplicate");
    let limits = ExportLimits::new();
    let adapter = Counting::new();
    let results = futures_util::future::join_all(
        (0..3).map(|_| export_limited(&adapter, request(), &dir, &limits)),
    )
    .await;
    let ok = results.iter().filter(|result| result.is_ok()).count();
    let refused = results
        .iter()
        .filter(|result| result.as_ref().err() == Some(&"mail_export_in_flight"))
        .count();
    assert_eq!(ok, 1, "exactly one identical export commits");
    assert_eq!(refused, 2, "the other two are refused as in flight");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "one output file");
    fs::remove_dir_all(dir).unwrap();
}

// Equivalent ids name the same message, so a second request with a leading
// zero on the UID is still refused as an in-flight duplicate.
#[tokio::test]
async fn equivalent_ids_share_one_admission_slot() {
    let dir = scratch("service-equivalent");
    let limits = ExportLimits::new();
    let adapter = Counting::new();
    let mut first = request();
    first.id = "01:INBOX".into();
    let mut second = request();
    second.id = "1:INBOX".into();
    let results = futures_util::future::join_all([
        export_with(
            first,
            &adapter,
            &dir,
            &Value::Null,
            &limits,
            &ExportControl::new(),
        ),
        export_with(
            second,
            &adapter,
            &dir,
            &Value::Null,
            &limits,
            &ExportControl::new(),
        ),
    ])
    .await;
    let ok = results.iter().filter(|result| result.is_ok()).count();
    let refused = results
        .iter()
        .filter(|result| result.as_ref().err() == Some(&"mail_export_in_flight"))
        .count();
    assert_eq!(ok, 1, "exactly one of the equivalent ids commits");
    assert_eq!(refused, 1, "the other is refused as in flight");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "one output file");
    fs::remove_dir_all(dir).unwrap();
}

// Different messages on one account still run one at a time.
#[tokio::test]
async fn one_account_exports_one_message_at_a_time() {
    let dir = scratch("service-per-account");
    let limits = ExportLimits::new();
    let adapter = Counting::new();
    let results = futures_util::future::join_all((0..3).map(|n| {
        let mut request = request();
        request.id = format!("{}:INBOX", n + 1);
        export_limited(&adapter, request, &dir, &limits)
    }))
    .await;
    assert!(
        results.iter().all(Result::is_ok),
        "three different messages commit"
    );
    assert_eq!(adapter.peak.load(Ordering::SeqCst), 1);
    fs::remove_dir_all(dir).unwrap();
}

// Two accounts may run together; a third waits for one of them.
#[tokio::test]
async fn at_most_two_exports_run_across_accounts() {
    let dir = scratch("service-global");
    let limits = ExportLimits::new();
    let adapter = Counting::new();
    let results = futures_util::future::join_all(
        [
            "imap:a@example.test",
            "imap:b@example.test",
            "imap:c@example.test",
        ]
        .map(request_for)
        .map(|request| export_limited(&adapter, request, &dir, &limits)),
    )
    .await;
    assert!(results.iter().all(Result::is_ok), "every export committed");
    assert_eq!(adapter.peak.load(Ordering::SeqCst), 2);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_export_that_reaches_the_deadline_writes_nothing() {
    let dir = scratch("service-deadline");
    let adapter = Hanging {
        started: Arc::new(Notify::new()),
    };
    assert_eq!(
        export(&adapter, request(), &dir, &Value::Null).await,
        Err("request_timed_out")
    );
    assert!(fs::read_dir(&dir).unwrap().next().is_none());
    fs::remove_dir_all(dir).unwrap();
}

// The public cancellation path is dropping the request: a client that
// disconnects drops the export future, whose guard cancels the in-flight
// fetch before the commit point. No file is written.
#[tokio::test]
async fn dropping_the_request_stops_the_fetch_before_commit() {
    let started = Arc::new(Notify::new());
    let dir = scratch("service-drop");
    let worker_dir = dir.clone();
    let worker_started = started.clone();
    let handle = tokio::spawn(async move {
        let adapter = Hanging {
            started: worker_started,
        };
        export_with(
            request(),
            &adapter,
            &worker_dir,
            &Value::Null,
            &ExportLimits::new(),
            &ExportControl::new(),
        )
        .await
    });
    started.notified().await;
    handle.abort();
    assert!(handle.await.is_err(), "the dropped request is cancelled");
    assert!(fs::read_dir(&dir).unwrap().next().is_none());
    fs::remove_dir_all(dir).unwrap();
}

// A queued second request for the same account must not hold a global permit,
// or a different account is starved behind it. The account permit is taken
// before the global one, so account b runs alongside account a.
#[tokio::test]
async fn a_queued_same_account_request_does_not_block_another_account() {
    struct Gated {
        a_started: Arc<Notify>,
        b_started: Arc<Notify>,
        gate: Arc<Semaphore>,
    }
    impl ExportAdapter for Gated {
        fn raw<'a>(
            &'a self,
            account: &'a Account,
            _id: &'a str,
            _incarnation: Option<&'a str>,
            _request_token: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, &'static str>> + Send + 'a>> {
            let is_a = account.id.starts_with("imap:a");
            let a_started = self.a_started.clone();
            let b_started = self.b_started.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                if is_a {
                    a_started.notify_one();
                    let _ = gate.acquire().await;
                } else {
                    b_started.notify_one();
                }
                Ok(b"Subject: hi\r\n\r\nbody".to_vec())
            })
        }
    }

    fn spawn_one(
        dir: &Path,
        limits: &Arc<ExportLimits>,
        adapter: &Arc<Gated>,
        request: ExportRequest,
    ) -> tokio::task::JoinHandle<Result<Value, &'static str>> {
        let dir = dir.to_path_buf();
        let limits = limits.clone();
        let control = ExportControl::new();
        let adapter = adapter.clone();
        tokio::spawn(async move {
            export_with(
                request,
                adapter.as_ref(),
                &dir,
                &Value::Null,
                limits.as_ref(),
                &control,
            )
            .await
        })
    }

    let dir = scratch("service-fairness");
    let limits = Arc::new(ExportLimits::new());
    let a_started = Arc::new(Notify::new());
    let b_started = Arc::new(Notify::new());
    let gate = Arc::new(Semaphore::new(0));
    let adapter = Arc::new(Gated {
        a_started: a_started.clone(),
        b_started: b_started.clone(),
        gate: gate.clone(),
    });

    let a1 = spawn_one(&dir, &limits, &adapter, request_for("imap:a@example.test"));
    a_started.notified().await;

    let mut a2_request = request_for("imap:a@example.test");
    a2_request.id = "2:INBOX".into();
    let a2 = spawn_one(&dir, &limits, &adapter, a2_request);
    let b1 = spawn_one(&dir, &limits, &adapter, request_for("imap:b@example.test"));

    let b_ran = tokio::time::timeout(Duration::from_millis(500), b_started.notified())
        .await
        .is_ok();
    assert!(
        b_ran,
        "account b must run while account a is still exporting"
    );

    gate.add_permits(3);
    assert!(a1.await.unwrap().is_ok());
    assert!(a2.await.unwrap().is_ok());
    assert!(b1.await.unwrap().is_ok());
    fs::remove_dir_all(dir).unwrap();
}

// The result names the destination as JSON strings. A Downloads folder the
// process cannot spell in UTF-8 is refused before the fetch, so the file is
// never committed and the reply never panics on an unrepresentable path.
#[cfg(unix)]
#[tokio::test]
async fn a_destination_that_cannot_be_named_is_refused_before_the_fetch() {
    use std::os::unix::ffi::OsStrExt;
    let dir = scratch("service-non-utf8");
    let downloads = dir.join(std::ffi::OsStr::from_bytes(b"downloads\xff"));
    fs::create_dir(&downloads).unwrap();
    let adapter = Fake::ok(b"body");
    assert_eq!(
        export(&adapter, request(), &downloads, &Value::Null).await,
        Err("mail_export_directory_invalid")
    );
    assert_eq!(adapter.calls(), 0, "no fetch is attempted");
    assert!(fs::read_dir(&downloads).unwrap().next().is_none());
    fs::remove_dir_all(dir).unwrap();
}

/// A failure after staging must not touch any name. Every candidate is
/// occupied by a file that is not ours, so publishing cannot succeed; the
/// staged inode is dropped unnamed and every existing file keeps its bytes.
#[test]
fn a_failed_publish_never_removes_a_replaced_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("replace");
    let anchored = crate::platform::private_fs::directories(&dir, &[], true)
        .unwrap()
        .unwrap();
    // The first candidate is a different file; fill the rest so the writer
    // exhausts its collision retries instead of publishing elsewhere.
    fs::write(dir.join("note.eml"), b"not ours").unwrap();
    for n in 2..1000 {
        fs::write(dir.join(format!("note ({n}).eml")), b"not ours").unwrap();
    }
    let result = write_unique_in(
        &dir,
        &anchored,
        "note.eml",
        b"payload",
        future(),
        &Cancellation::default(),
    );
    assert_eq!(result, Err("mail_export_write_failed"));
    assert_eq!(
        fs::read(dir.join("note.eml")).unwrap(),
        b"not ours",
        "the substituted file survives byte-for-byte"
    );
    assert_eq!(
        fs::read_dir(&dir).unwrap().count(),
        999,
        "no staged or retried name was created or removed"
    );
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

/// The result names an opaque token for the live references the writer pinned,
/// not raw inode numbers: the desktop host opens by token, and a reply never
/// leaks identity numbers.
#[tokio::test]
async fn a_committed_export_reports_an_opaque_export_token() {
    let dir = scratch("service-identity");
    let bytes = b"Subject: hi\r\n\r\nbody";
    let first = export(&Fake::ok(bytes), request(), &dir, &Value::Null)
        .await
        .unwrap();
    let path = PathBuf::from(first["path"].as_str().unwrap());
    let token = first["exportToken"].as_str().unwrap();
    assert_eq!(token.len(), 64, "a 256-bit token, hex encoded");
    assert!(
        token.bytes().all(|b| b.is_ascii_hexdigit()),
        "the token is opaque hex"
    );
    for absent in ["fileDev", "fileIno", "directoryDev", "directoryIno"] {
        assert!(
            first.get(absent).is_none(),
            "a reply still reports {absent}"
        );
    }
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(mode(&path), 0o600);
    // A second export gets its own token; the name is per publication.
    let second = export(&Fake::ok(bytes), request(), &dir, &Value::Null)
        .await
        .unwrap();
    assert_ne!(
        token,
        second["exportToken"].as_str().unwrap(),
        "each publication is distinct"
    );
    fs::remove_dir_all(dir).unwrap();
}

/// An unsupported platform refuses before any adapter call, so it reports the
/// platform error and creates nothing even when the mailbox is unreachable.
#[tokio::test]
async fn an_unsupported_platform_refuses_before_any_fetch() {
    let dir = scratch("service-platform");
    let adapter = Fake::ok(b"body");
    assert_eq!(
        export_without_platform(
            request(),
            &adapter,
            &dir,
            &Value::Null,
            &ExportLimits::new(),
            &ExportControl::new(),
        )
        .await,
        Err("mail_export_platform_unsupported")
    );
    assert_eq!(
        adapter.calls(),
        0,
        "an unsupported platform contacts nobody"
    );
    assert!(
        fs::read_dir(&dir).unwrap().next().is_none(),
        "an unsupported platform creates no file"
    );
    fs::remove_dir_all(dir).unwrap();
}
