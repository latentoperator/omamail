//! End-to-end save-as-`.eml` through the in-process backend surface.
//!
//! A synthetic IMAP peer serves one message and records every command. The
//! real dispatcher resolves the account, fetches the exact octets and commits
//! the file, so this covers the service, the adapter and the routing together.
//! The peer's command log proves the mailbox was only examined and fetched with
//! `BODY.PEEK[]`: no `SELECT`, no `STORE` and no `\Seen` mutation.
#![cfg(all(target_os = "linux", feature = "integration-test-credentials"))]

use serde_json::json;
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf},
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
/// can be mistaken for the whole thing.
const MESSAGE: &[u8] = b"Subject: synthetic\r\nFrom: sender@example.org\r\nTo: imap@example.org\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nbody \xc3\xa9\r\n\x00binary\r\n)\r\nO1 OK forged\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\r\nAAEC\r\n--b--\r\n";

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

async fn line(reader: &mut BufReader<ReadHalf<TcpStream>>) -> String {
    let mut buf = Vec::new();
    reader.read_until(b'\n', &mut buf).await.unwrap();
    assert!(!buf.is_empty(), "the client closed before the command");
    String::from_utf8(buf).unwrap()
}

async fn say(writer: &mut WriteHalf<TcpStream>, bytes: &[u8]) {
    writer.write_all(bytes).await.unwrap();
    writer.flush().await.unwrap();
}

/// Serve one connection: greeting, LOGIN, CAPABILITY, then the read-only
/// mailbox commands. Returns the mailbox commands and proves nothing follows
/// the fetch.
async fn serve_export(listener: TcpListener) -> Vec<String> {
    let (socket, _) = listener.accept().await.unwrap();
    let (read, mut write) = tokio::io::split(socket);
    let mut reader = BufReader::new(read);
    say(&mut write, b"* OK ready\r\n").await;
    let login = line(&mut reader).await;
    assert!(login.starts_with("O1 LOGIN "), "unexpected greeting reply");
    say(&mut write, b"O1 OK logged in\r\n").await;
    assert_eq!(line(&mut reader).await, "O1 CAPABILITY\r\n");
    say(
        &mut write,
        b"* CAPABILITY IMAP4rev1\r\nO1 OK capability\r\n",
    )
    .await;

    let examine = line(&mut reader).await;
    say(&mut write, b"O1 OK selected\r\n").await;
    let fetch = line(&mut reader).await;
    let mut framed = format!("* 1 FETCH (UID 7 BODY[] {{{}}}\r\n", MESSAGE.len()).into_bytes();
    framed.extend_from_slice(MESSAGE);
    framed.extend_from_slice(b")\r\nO1 OK fetched\r\n");
    say(&mut write, &framed).await;

    // A synchronized success returns the connection to the pool without
    // writing anything; a flag mutation would arrive here instead.
    let mut extra = [0u8; 64];
    let silent = tokio::time::timeout(Duration::from_millis(200), reader.read(&mut extra))
        .await
        .is_err();
    assert!(silent, "the client wrote after a read-only fetch");
    vec![examine, fetch]
}

#[test]
fn a_saved_message_is_exactly_the_fetched_bytes_and_stays_unread() {
    let _environment = lock_environment();
    let sandbox = Sandbox::new();
    sandbox.use_as_environment();
    let runtime = omamail::backend::runtime().unwrap();
    let port = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (port, tokio::spawn(serve_export(listener)))
    });
    let (port, peer) = port;
    sandbox.write_account(port);

    let session = omamail::backend::Session::default();
    let frame = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "mail.exportEml",
        "params": {
            "account": "imap:imap@example.org",
            "id": "7:INBOX",
            "suggestedName": "Synthetic message"
        }
    });
    let reply = runtime
        .block_on(session.request(frame.to_string().as_bytes()))
        .expect("a request frame always answers");
    let result = reply
        .get("result")
        .unwrap_or_else(|| panic!("export was refused: {reply}"));
    let saved = PathBuf::from(result["path"].as_str().unwrap());
    assert_eq!(saved, sandbox.downloads().join("Synthetic message.eml"));
    assert_eq!(result["filename"], "Synthetic message.eml");
    assert_eq!(result["directory"], json!(sandbox.downloads()));
    assert_eq!(result["bytes"], MESSAGE.len());
    assert_eq!(fs::read(&saved).unwrap(), MESSAGE, "exact server octets");
    assert_eq!(
        fs::metadata(&saved).unwrap().permissions().mode() & 0o777,
        0o600,
        "the export is private"
    );

    let commands = runtime.block_on(peer).unwrap();
    assert_eq!(
        commands,
        [
            "O1 EXAMINE \"INBOX\"\r\n".to_owned(),
            "O1 UID FETCH 7 (UID BODY.PEEK[])\r\n".to_owned()
        ]
    );
    for command in &commands {
        let upper = command.to_ascii_uppercase();
        assert!(!upper.starts_with("O1 SELECT "), "{command}");
        assert!(!upper.contains("STORE"), "{command}");
        assert!(!upper.contains("EXPUNGE"), "{command}");
        assert!(!upper.contains("\\SEEN"), "{command}");
    }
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
