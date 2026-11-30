use super::export::{Cancellation, export_filename, write, write_unique_in};
use super::tests::{account_fixture, fixture_tree, isolated};
use super::{Account, ExportRequest, Provider};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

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
    }
}

fn write_to(
    directory: Option<&Path>,
    downloads: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<PathBuf, &'static str> {
    let mut request = request();
    request.suggested_name = name.to_owned();
    request.directory = directory.map(Path::to_path_buf);
    write(
        &request,
        bytes,
        downloads,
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
    assert_eq!(first.file_name().unwrap(), "note.eml");
    assert_eq!(second.file_name().unwrap(), "note (2).eml");
    assert_eq!(fs::read(&first).unwrap(), b"one");
    assert_eq!(fs::read(&second).unwrap(), b"two");
    assert_eq!(mode(&first), 0o600);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_symlink_target_is_never_followed_and_permits_are_private() {
    let dir = scratch("link");
    let victim = dir.join("victim");
    fs::write(&victim, b"keep").unwrap();
    std::os::unix::fs::symlink(&victim, dir.join("note.eml")).unwrap();
    let saved = write_to(Some(&dir), &dir, "note.eml", b"payload").unwrap();
    assert_eq!(saved.file_name().unwrap(), "note (2).eml");
    assert_eq!(
        fs::read(&victim).unwrap(),
        b"keep",
        "the link target is intact"
    );
    assert_eq!(mode(&saved), 0o600);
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
        Err("mail_export_write_failed")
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
        Err("mail_export_write_failed")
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
    assert_eq!(saved, chosen.join("Project update.eml"));
    assert_eq!(fs::read(&saved).unwrap(), b"body");
    assert!(
        !unused.exists(),
        "a chosen folder is used instead of Downloads"
    );

    let missing = dir.join("not-there");
    assert_eq!(
        write_to(Some(&missing), &unused, "Project update", b"body"),
        Err("mail_export_write_failed")
    );
    assert!(!missing.exists(), "a chosen folder is never created");

    let saved = write_to(None, &unused, "Project update", b"body").unwrap();
    assert_eq!(
        saved,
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
    assert_eq!(saved, downloads.join("Subject_ hi.eml"));
    assert_eq!(fs::read(&saved).unwrap(), bytes);
    assert_eq!(mode(&saved), 0o600);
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
        write(&request(), b"payload", &downloads, future(), &cancel),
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
        write(
            &request(),
            b"payload",
            &downloads,
            Instant::now() - Duration::from_secs(1),
            &Cancellation::default(),
        ),
        Err("request_timed_out")
    );
    assert!(!downloads.exists(), "an expired deadline writes nothing");
    fs::remove_dir_all(dir).unwrap();
}
