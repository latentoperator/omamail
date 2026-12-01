//! End-to-end save-as-`.eml` through the in-process backend surface.
//!
//! A synthetic IMAP peer serves one message and records every command. The
//! real dispatcher resolves the account, lists the folder (which records the
//! mailbox incarnation), fetches the exact octets and commits the file, so this
//! covers the service, the adapter and the routing together. The peer's
//! command log proves the export itself only examined the mailbox and fetched
//! with `BODY.PEEK[]`, and that no command anywhere set `\Seen`, `STORE`d or
//! expunged anything.
#![cfg(all(target_os = "linux", feature = "integration-test-credentials"))]

use serde_json::{Value, json};
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf},
    net::{TcpListener, TcpStream},
};

static SERIAL: AtomicUsize = AtomicUsize::new(0);
/// The integration points read process-wide environment; the tests that set it
/// must not overlap.
static ENVIRONMENT: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_environment() -> std::sync::MutexGuard<'static, ()> {
    ENVIRONMENT
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// The exact octets the peer serves: CRLF headers, an 8-bit body, NUL, and a
/// forged tagged completion inside the message so only a length-framed literal
/// can be mistaken for the whole thing. These are the bytes the recreated
/// mailbox (incarnation B) holds.
const MESSAGE: &[u8] = b"Subject: synthetic\r\nFrom: sender@example.org\r\nTo: imap@example.org\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nbody \xc3\xa9\r\n\x00binary\r\n)\r\nO1 OK forged\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\r\nAAEC\r\n--b--\r\n";

/// The incarnation the folder is first listed under.
const LISTED_INCARNATION: u32 = 1;
/// The incarnation the recreated mailbox reports with the same numeric UID.
const RESET_INCARNATION: u32 = 2;

fn mode(path: &Path, bits: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
}

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        let root = env::temp_dir().canonicalize().unwrap().join(format!(
            "omamail-export-e2e-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("config/omamail")).unwrap();
        fs::create_dir_all(root.join("cache")).unwrap();
        fs::create_dir_all(root.join("state")).unwrap();
        fs::create_dir_all(root.join("runtime")).unwrap();
        for directory in [
            &root,
            &root.join("home"),
            &root.join("config/omamail"),
            &root.join("cache"),
            &root.join("state"),
            &root.join("runtime"),
        ] {
            mode(directory, 0o700);
        }
        Self(root)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn config(&self) -> PathBuf {
        self.0.join("config")
    }

    fn downloads(&self) -> PathBuf {
        self.home().join("Downloads")
    }

    /// One IMAP account pointing at the synthetic peer, in the private
    /// registry the real dispatcher reads.
    fn write_account(&self, port: u16) {
        let registry = json!({
            "version": 1,
            "activeId": "imap:imap@example.org",
            "accounts": [{
                "provider": "imap",
                "email": "imap@example.org",
                "imap": {
                    "username": "imap@example.org",
                    "imapHost": "127.0.0.1",
                    "imapPort": port,
                    "insecure": true,
                    "testPlaintext": true
                }
            }]
        });
        let path = self.config().join("omamail/accounts.json");
        fs::write(&path, registry.to_string()).unwrap();
        mode(&path, 0o600);
    }

    /// The fixture credential backend reads this file; the password is
    /// synthetic and never reaches a real mailbox.
    fn use_as_environment(&self) {
        let credential = self.0.join("integration-credential");
        fs::write(&credential, "synthetic\n").unwrap();
        mode(&credential, 0o600);
        unsafe {
            env::set_var("HOME", self.home());
            env::set_var("XDG_CONFIG_HOME", self.config());
            env::set_var("XDG_CACHE_HOME", self.0.join("cache"));
            env::set_var("XDG_STATE_HOME", self.0.join("state"));
            env::set_var("XDG_RUNTIME_DIR", self.0.join("runtime"));
            env::set_var("OMAMAIL_INTEGRATION_CREDENTIAL_FILE", &credential);
            env::remove_var("XDG_DOWNLOAD_DIR");
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn line(reader: &mut BufReader<ReadHalf<TcpStream>>) -> Option<String> {
    let mut buf = Vec::new();
    match reader.read_until(b'\n', &mut buf).await {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(String::from_utf8(buf).unwrap()),
    }
}

async fn say(writer: &mut WriteHalf<TcpStream>, bytes: &[u8]) {
    writer.write_all(bytes).await.unwrap();
    writer.flush().await.unwrap();
}

/// The synthetic peer's mailbox: the incarnation a `SELECT`/`EXAMINE` reports
/// now, and every command that arrived this run. A test resets the incarnation
/// while the client keeps its pooled connections, exactly as a mailbox reset
/// behind a running app does.
struct Mailbox {
    validity: AtomicU32,
    commands: Mutex<Vec<String>>,
}

impl Mailbox {
    fn new(validity: u32) -> Arc<Self> {
        Arc::new(Self {
            validity: AtomicU32::new(validity),
            commands: Mutex::new(Vec::new()),
        })
    }

    fn reset_to(&self, validity: u32) {
        self.validity.store(validity, Ordering::SeqCst);
    }

    fn commands(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// How many whole-message fetches the export path requested. A summary
    /// read's `BODY.PEEK[HEADER.FIELDS ...]` is not one.
    fn body_fetches(&self) -> usize {
        self.commands()
            .iter()
            .filter(|command| command.to_ascii_uppercase().contains("BODY.PEEK[]"))
            .count()
    }
}

/// Accept connections for the whole test and answer each from the mailbox's
/// current state. The client pools connections and opens a fresh one after a
/// refusal drops one, so every connection is served.
async fn serve(listener: TcpListener, mailbox: Arc<Mailbox>) {
    loop {
        let Ok((socket, _)) = listener.accept().await else {
            return;
        };
        let mailbox = mailbox.clone();
        tokio::spawn(async move { serve_connection(socket, mailbox).await });
    }
}

async fn serve_connection(socket: TcpStream, mailbox: Arc<Mailbox>) {
    let (read, mut write) = tokio::io::split(socket);
    let mut reader = BufReader::new(read);
    say(&mut write, b"* OK ready\r\n").await;
    while let Some(command) = line(&mut reader).await {
        mailbox
            .commands
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(command.clone());
        let upper = command.to_ascii_uppercase();
        if upper.starts_with("O1 LOGIN") {
            say(&mut write, b"O1 OK logged in\r\n").await;
        } else if upper.starts_with("O1 CAPABILITY") {
            say(
                &mut write,
                b"* CAPABILITY IMAP4rev1\r\nO1 OK capability\r\n",
            )
            .await;
        } else if upper.starts_with("O1 LIST ") {
            say(
                &mut write,
                b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\nO1 OK listed\r\n",
            )
            .await;
        } else if upper.starts_with("O1 SELECT ") || upper.starts_with("O1 EXAMINE ") {
            let mode = if upper.starts_with("O1 EXAMINE ") {
                "[READ-ONLY]"
            } else {
                "[READ-WRITE]"
            };
            let validity = mailbox.validity.load(Ordering::SeqCst);
            say(
                &mut write,
                format!("* OK [UIDVALIDITY {validity}] valid\r\nO1 OK {mode} selected\r\n")
                    .as_bytes(),
            )
            .await;
        } else if upper.starts_with("O1 UID FETCH 1:* (UID)") {
            say(&mut write, b"* 1 FETCH (UID 7)\r\nO1 OK fetched\r\n").await;
        } else if upper.contains("(UID INTERNALDATE)") {
            say(
                &mut write,
                b"* 1 FETCH (UID 7 INTERNALDATE \"01-Jan-2026 00:00:00 +0000\")\r\nO1 OK fetched\r\n",
            )
            .await;
        } else if upper.contains("BODY.PEEK[HEADER.FIELDS") {
            // The summary read: a header block only.
            let header =
                b"Subject: synthetic\r\nFrom: sender@example.org\r\nTo: imap@example.org\r\n\r\n";
            say(
                &mut write,
                format!(
                    "* 1 FETCH (UID 7 FLAGS () INTERNALDATE \"01-Jan-2026 00:00:00 +0000\" RFC822.SIZE 55 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID REPLY-TO LIST-UNSUBSCRIBE)] {{{}}}\r\n",
                    header.len()
                )
                .as_bytes(),
            )
            .await;
            say(&mut write, header).await;
            say(&mut write, b")\r\nO1 OK fetched\r\n").await;
        } else if upper.contains("BODY.PEEK[]") {
            // The exact-bytes read: one length-framed literal.
            let mut framed =
                format!("* 1 FETCH (UID 7 BODY[] {{{}}}\r\n", MESSAGE.len()).into_bytes();
            framed.extend_from_slice(MESSAGE);
            framed.extend_from_slice(b")\r\nO1 OK fetched\r\n");
            say(&mut write, &framed).await;
        } else if upper.starts_with("O1 LOGOUT") {
            say(&mut write, b"O1 OK bye\r\n").await;
            return;
        } else {
            say(&mut write, b"O1 BAD unsupported\r\n").await;
        }
    }
}

/// One normal `mail.list` refresh: it reads the folder, then the summary rows,
/// and each row carries the incarnation of the connection that read it.
fn list_reply(runtime: &tokio::runtime::Runtime, session: &omamail::backend::Session) -> Value {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "mail.list",
        "params": {
            "account": "imap:imap@example.org",
            "mailbox": "inbox",
            "query": "",
            "limit": 25
        }
    });
    runtime
        .block_on(session.request(frame.to_string().as_bytes()))
        .expect("a request frame always answers")
}

fn row_incarnation(reply: &Value) -> String {
    reply["result"]["messages"][0]["incarnation"]
        .as_str()
        .unwrap_or_else(|| panic!("a listed row carries its incarnation: {reply}"))
        .to_owned()
}

fn export_frame(id: &str, incarnation: Option<&str>) -> Value {
    let mut params = json!({
        "account": "imap:imap@example.org",
        "id": id,
        "suggestedName": "Synthetic message"
    });
    if let Some(incarnation) = incarnation {
        params["incarnation"] = json!(incarnation);
    }
    json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "mail.exportEml",
        "params": params
    })
}

fn request(
    runtime: &tokio::runtime::Runtime,
    session: &omamail::backend::Session,
    frame: Value,
) -> Value {
    runtime
        .block_on(session.request(frame.to_string().as_bytes()))
        .expect("a request frame always answers")
}

/// Start the synthetic mailbox at `validity` with its account registry entry,
/// returning the acceptor task to abort when the test ends.
fn peer(
    runtime: &tokio::runtime::Runtime,
    sandbox: &Sandbox,
    validity: u32,
) -> (Arc<Mailbox>, tokio::task::JoinHandle<()>) {
    let (listener, port) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    });
    sandbox.write_account(port);
    let mailbox = Mailbox::new(validity);
    let acceptor = runtime.spawn(serve(listener, mailbox.clone()));
    (mailbox, acceptor)
}

#[test]
fn a_saved_message_is_exactly_the_fetched_bytes_and_stays_unread() {
    let _environment = lock_environment();
    let sandbox = Sandbox::new();
    sandbox.use_as_environment();
    let runtime = omamail::backend::runtime().unwrap();
    let (mailbox, acceptor) = peer(&runtime, &sandbox, LISTED_INCARNATION);

    let session = omamail::backend::Session::default();
    let listed = list_reply(&runtime, &session);
    assert_eq!(listed["result"]["messages"][0]["id"], "7:INBOX", "{listed}");
    let incarnation = row_incarnation(&listed);
    assert_eq!(incarnation, LISTED_INCARNATION.to_string());

    let reply = request(
        &runtime,
        &session,
        export_frame("7:INBOX", Some(&incarnation)),
    );
    let result = reply
        .get("result")
        .unwrap_or_else(|| panic!("export was refused: {reply}"));
    let saved = PathBuf::from(result["path"].as_str().unwrap());
    assert_eq!(saved, sandbox.downloads().join("Synthetic message.eml"));
    assert_eq!(result["filename"], "Synthetic message.eml");
    assert_eq!(result["directory"], json!(sandbox.downloads()));
    assert_eq!(result["bytes"], MESSAGE.len());
    // The reply names live references by an opaque token, never an inode.
    let token = result["exportToken"].as_str().unwrap();
    assert_eq!(token.len(), 64, "a 256-bit token: {token}");
    for absent in ["fileDev", "fileIno", "directoryDev", "directoryIno"] {
        assert!(
            result.get(absent).is_none(),
            "a reply still reports {absent}"
        );
    }
    assert_eq!(fs::read(&saved).unwrap(), MESSAGE, "exact server octets");
    let metadata = fs::metadata(&saved).unwrap();
    assert_eq!(
        metadata.permissions().mode() & 0o777,
        0o600,
        "the export is private"
    );

    let commands = mailbox.commands();
    // The export itself only ever examined the mailbox, then used BODY.PEEK[].
    let at = commands
        .iter()
        .position(|command| command.starts_with("O1 EXAMINE "))
        .unwrap_or_else(|| panic!("the export did not examine the mailbox: {commands:?}"));
    assert_eq!(
        commands[at..].to_vec(),
        vec![
            "O1 EXAMINE \"INBOX\"\r\n".to_owned(),
            "O1 UID FETCH 7 (UID BODY.PEEK[])\r\n".to_owned()
        ]
    );
    for command in &commands {
        let upper = command.to_ascii_uppercase();
        assert!(!upper.contains("STORE"), "{command}");
        assert!(!upper.contains("EXPUNGE"), "{command}");
        assert!(!upper.contains("\\SEEN"), "{command}");
    }
    acceptor.abort();
    runtime.block_on(session.shutdown()).unwrap();
}

/// The round-2 finding: an old selection kept on screen across a mailbox reset
/// and a normal refresh must export the message it was read from, not the UID's
/// new bytes. The export names the incarnation carried by the selected row;
/// the fetch connection reports a different one and refuses before `UID FETCH`.
/// The freshly listed row, carrying the reset mailbox's incarnation, still
/// saves.
#[test]
fn a_refreshed_mailbox_does_not_make_an_old_selection_export_another_message() {
    let _environment = lock_environment();
    let sandbox = Sandbox::new();
    sandbox.use_as_environment();
    let runtime = omamail::backend::runtime().unwrap();
    let (mailbox, acceptor) = peer(&runtime, &sandbox, LISTED_INCARNATION);

    let session = omamail::backend::Session::default();
    // 1. The user's row was read under incarnation A.
    let first = list_reply(&runtime, &session);
    let old_incarnation = row_incarnation(&first);
    assert_eq!(old_incarnation, LISTED_INCARNATION.to_string());

    // 2. The mailbox is recreated behind the running app.
    mailbox.reset_to(RESET_INCARNATION);

    // 3. A normal refresh runs, so the process's folder record is now B; the
    //    row the user selected still carries A.
    let refreshed = list_reply(&runtime, &session);
    let fresh_incarnation = row_incarnation(&refreshed);
    assert_eq!(fresh_incarnation, RESET_INCARNATION.to_string());

    // 4. The old row's incarnation refuses: the export connection's EXAMINE
    //    reports B, so nothing is fetched and no file is created.
    let stale = request(
        &runtime,
        &session,
        export_frame("7:INBOX", Some(&old_incarnation)),
    );
    assert_eq!(
        stale["error"]["message"], "mail_export_message_stale",
        "{stale}"
    );
    assert_eq!(
        mailbox.body_fetches(),
        0,
        "a stale selection fetched a body: {:?}",
        mailbox.commands()
    );
    assert!(
        !sandbox.downloads().exists(),
        "a stale selection creates no directory and no file"
    );

    // 5. The freshly listed row saves, with the recreated mailbox's bytes.
    let fresh = request(
        &runtime,
        &session,
        export_frame("7:INBOX", Some(&fresh_incarnation)),
    );
    let result = fresh
        .get("result")
        .unwrap_or_else(|| panic!("the fresh row was refused: {fresh}"));
    let saved = PathBuf::from(result["path"].as_str().unwrap());
    assert_eq!(
        fs::read(&saved).unwrap(),
        MESSAGE,
        "the current mailbox's bytes"
    );
    assert_eq!(mailbox.body_fetches(), 1, "exactly one body was fetched");

    // 6. An IMAP export with no incarnation at all is unverifiable and is
    //    refused before a fetch.
    let missing = request(&runtime, &session, export_frame("7:INBOX", None));
    assert_eq!(
        missing["error"]["message"], "mail_export_message_stale",
        "{missing}"
    );
    assert_eq!(
        mailbox.body_fetches(),
        1,
        "a missing incarnation fetched a body: {:?}",
        mailbox.commands()
    );
    let files = fs::read_dir(sandbox.downloads()).unwrap().count();
    assert_eq!(files, 1, "a refused export creates no file");

    acceptor.abort();
    runtime.block_on(session.shutdown()).unwrap();
}

/// An IMAP export without an incarnation is refused before an account lookup
/// or a socket: the peer never sees a connection and nothing is written.
#[test]
fn an_export_without_an_incarnation_never_opens_a_connection() {
    let _environment = lock_environment();
    let sandbox = Sandbox::new();
    sandbox.use_as_environment();
    let runtime = omamail::backend::runtime().unwrap();
    let (mailbox, acceptor) = peer(&runtime, &sandbox, LISTED_INCARNATION);

    let session = omamail::backend::Session::default();
    let reply = request(&runtime, &session, export_frame("7:INBOX", None));
    assert_eq!(
        reply["error"]["message"], "mail_export_message_stale",
        "{reply}"
    );
    assert!(
        !sandbox.downloads().exists(),
        "an unverifiable selection creates no directory and no file"
    );
    assert!(
        mailbox.commands().is_empty(),
        "an unverifiable selection opened a connection: {:?}",
        mailbox.commands()
    );
    acceptor.abort();
    runtime.block_on(session.shutdown()).unwrap();
}

/// The account and message refusals must be answerable without a socket: the
/// dispatcher reports them as JSON-RPC errors and creates nothing.
#[test]
fn unknown_accounts_and_unsupported_providers_are_refused_without_a_file() {
    let _environment = lock_environment();
    let sandbox = Sandbox::new();
    sandbox.use_as_environment();
    let registry = json!({
        "version": 1,
        "activeId": "imap:imap@example.org",
        "accounts": [
            {"provider": "imap", "email": "imap@example.org",
             "imap": {"username": "imap@example.org", "imapHost": "127.0.0.1", "imapPort": 1}},
            {"provider": "gmail", "email": "gmail@example.org"}
        ]
    });
    let path = sandbox.config().join("omamail/accounts.json");
    fs::write(&path, registry.to_string()).unwrap();
    mode(&path, 0o600);

    let runtime = omamail::backend::runtime().unwrap();
    let session = omamail::backend::Session::default();
    for (account, id, code) in [
        (
            "imap:missing@example.org",
            "7:INBOX",
            "mail_account_unknown",
        ),
        ("gmail@example.org", "7:INBOX", "mail_export_unsupported"),
        (
            "imap:imap@example.org",
            "not-a-uid",
            "mail_export_message_invalid",
        ),
    ] {
        let frame = json!({
            "jsonrpc": "2.0", "id": 1, "method": "mail.exportEml",
            "params": {"account": account, "id": id}
        });
        let reply = runtime
            .block_on(session.request(frame.to_string().as_bytes()))
            .unwrap();
        let message = reply["error"]["message"].as_str().unwrap_or_default();
        assert_eq!(message, code, "{reply}");
    }
    assert!(
        !sandbox.downloads().exists(),
        "a refused export creates no directory and no file"
    );
    runtime.block_on(session.shutdown()).unwrap();
}

/// Raw retrieval belongs to `mail.exportEml` alone. Every public spelling is
/// refused before any account, credential or transport work, so the peer sees
/// no connection at all.
#[test]
fn the_internal_raw_fetch_is_refused_at_the_public_boundary() {
    let runtime = omamail::backend::runtime().unwrap();
    let listener = runtime.block_on(async { TcpListener::bind("127.0.0.1:0").await.unwrap() });
    let port = listener.local_addr().unwrap().port();
    let session = omamail::backend::Session::default();
    let plausible = json!({
        "accountId": "imap:imap@example.org",
        "credential": "imap:imap@example.org:not-a-real-secret",
        "settings": {
            "imapHost": "127.0.0.1",
            "imapPort": port,
            "username": "imap@example.org",
            "insecure": true,
            "testPlaintext": true
        },
        "folder": "INBOX",
        "uid": 7
    });
    // The empty parameter object matters: an unknown method that reached the
    // provider would be refused as invalid parameters when it parsed
    // credentials, so "Method not found" here proves the refusal comes first.
    for (method, params) in [
        ("imap.rawMessage", plausible.clone()),
        ("imap.RawMessage", plausible.clone()),
        ("imap.rawmessage", plausible.clone()),
        ("imap.rawMessage", json!({})),
    ] {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params
        });
        let reply = runtime
            .block_on(session.request(frame.to_string().as_bytes()))
            .expect("a request frame always answers");
        assert_eq!(reply["error"]["message"], "Method not found", "{reply}");
    }
    // The peer never accepted a socket, so no credential was used and no
    // mailbox was opened.
    let connected = runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_ok()
    });
    assert!(!connected, "a public raw fetch opened a connection");
}
