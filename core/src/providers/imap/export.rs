//! Exact raw-message retrieval for export. The octets the server sends are
//! returned unchanged: nothing here parses the message or re-serializes it.
//!
//! Internal to the export service: `mail.exportEml` calls [`fetch_for_export`]
//! directly. Raw retrieval is not a JSON-RPC method, is absent from the
//! advertised inventory (`src/backend/methods.rs`), and the public dispatch
//! refuses every spelling of it before a credential is read or a socket opens.
use super::*;

fn requested_uid(p: &Value) -> Result<u32> {
    p["uid"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= u32::MAX as u64)
        .map(|n| n as u32)
        .ok_or("mail_export_message_invalid")
}

/// Fetch the exact octets of one account-qualified message for
/// `mail.exportEml`. This is the only entry point that resolves an account and
/// reads a credential; only the export service in this crate calls it.
pub(crate) async fn fetch_for_export(
    account: &str,
    uid: u64,
    folder: &str,
    incarnation: Option<&str>,
    request_token: &str,
) -> Result<Vec<u8>> {
    // The incarnation is the UIDVALIDITY the read that produced the selected
    // message observed, carried on that message. A missing, empty or
    // non-numeric value cannot be compared with the fetch connection's own
    // `EXAMINE`, so it is refused before an account lookup, a credential or a
    // socket: there is nothing to prove the UID still names those bytes.
    let expected = incarnation
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or("mail_export_message_stale")?;
    let params = json!({
        "accountId": account,
        "folder": folder,
        "uid": uid,
        "requestToken": request_token,
        "readOnly": true,
    });
    // Reject malformed parameters before any account lookup or socket.
    requested_uid(&params)?;
    quote(folder)?;
    let resolved = resolve_account(&params, "mail.exportEml").await?;
    credentials(&resolved)?;
    fetch_resolved(&resolved, uid as u32, folder, expected).await
}

/// Fetch with a parameter object that already names the resolved settings and
/// credential. Shared by the export entry point and this module's own tests;
/// no dispatch string reaches it.
async fn fetch_resolved(p: &Value, uid: u32, folder: &str, expected: u32) -> Result<Vec<u8>> {
    let result = cancel::run(p, fetch_on_connection(p, uid, folder, expected)).await;
    // The transport's size refusal is the export's own product limit.
    match result {
        Err("mail_response_too_large") => Err("mail_export_too_large"),
        other => other,
    }
}

async fn fetch_on_connection(p: &Value, uid: u32, folder: &str, expected: u32) -> Result<Vec<u8>> {
    let (mut w, key) = acquire(p).await?;
    let result = fetch_literal(&mut w, uid, folder, expected).await;
    // A framing refusal can leave unread literal bytes on the socket. Only
    // a successful fetch is known to be synchronized and safe to reuse.
    if result.is_ok() {
        release(w, key).await;
    }
    result
}

/// Examine the folder read-only, compare the mailbox incarnation with the one
/// the selected message was read under, then fetch the whole message.
/// `BODY.PEEK[]` keeps `\Seen` unchanged, so nothing here changes flags,
/// message location, or mailbox state such as `\Recent`.
async fn fetch_literal(w: &mut Wire, uid: u32, folder: &str, expected: u32) -> Result<Vec<u8>> {
    let selected = command(w, &format!("EXAMINE {}", quote(folder)?)).await?;
    // The selected message carried the UIDVALIDITY from the connection that
    // read it. A recreated mailbox changes it, so the same numeric UID can name
    // different bytes; refuse before the fetch when it cannot be read or does
    // not match the selection's own observation.
    let current = read::uid_validity(&selected).map_err(|_| "mail_export_message_stale")?;
    if current != expected {
        return Err("mail_export_message_stale");
    }
    // Bound the message literal by the export's 25 MiB product limit, so an
    // over-limit message is refused when its length is announced rather than
    // after the whole literal has been read into memory.
    let data = command_limited(
        w,
        &format!("UID FETCH {uid} (UID BODY.PEEK[])"),
        crate::mail::export::MAX_BYTES,
    )
    .await?;
    single_literal(&data, uid)
}

/// Exactly one full `BODY[]` literal for the requested UID. Unsolicited records
/// for other UIDs are ignored; a missing record, a `NIL` body, a partial
/// section such as `BODY[HEADER]`, a list-valued body, a duplicated field, or
/// two literals for the requested UID are refused. The literal is length-framed,
/// so a payload that merely looks like a tagged completion or another FETCH
/// record cannot be mistaken for one.
///
/// A partial section and a second body field are refusals rather than
/// overwrites: the saved file would otherwise report success while holding
/// something that is not the complete original message.
fn single_literal(data: &[u8], uid: u32) -> Result<Vec<u8>> {
    let mut found: Option<Vec<u8>> = None;
    for row in read::nodes(data)? {
        if row.len() < 4 || !row[0].is("*") || !row[2].is("FETCH") {
            continue;
        }
        let fields = row[3].list();
        let mut row_uid: Option<u32> = None;
        let mut uid_fields = 0usize;
        let mut bodies: Vec<Option<Vec<u8>>> = Vec::new();
        let mut malformed = false;
        let mut i = 0;
        while i + 1 < fields.len() {
            let name = fields[i].text();
            let value = &fields[i + 1];
            if name.eq_ignore_ascii_case(b"UID") {
                uid_fields += 1;
                row_uid = value.number();
            } else if name.eq_ignore_ascii_case(b"BODY[]") {
                if value.is_literal() {
                    // A length-framed literal is the only accepted body. A
                    // literal whose content happens to read "NIL" is still
                    // those bytes, not the absent-message marker.
                    bodies.push(Some(value.text().to_vec()));
                } else if value.is("NIL") {
                    // An atom NIL means the message is gone.
                    bodies.push(None);
                } else {
                    // An atom, quoted string, or list is not a body literal.
                    malformed = true;
                }
            } else if name.to_ascii_uppercase().starts_with(b"BODY[") {
                // `BODY[HEADER]`, `BODY[1]`, `BODY[TEXT]`, `BODY[]<0>`: any
                // section but the whole message cannot be the whole message.
                malformed = true;
            }
            i += 2;
        }
        // A dangling field name (an odd FETCH record) is incomplete structure,
        // not a name to ignore.
        if i < fields.len() {
            let name = fields[i].text();
            if name.eq_ignore_ascii_case(b"UID") || name.to_ascii_uppercase().starts_with(b"BODY[")
            {
                malformed = true;
            }
        }
        // An unsolicited record for another UID is not this message and is
        // ignored; only the requested UID's record is judged.
        if row_uid != Some(uid) {
            continue;
        }
        if malformed || uid_fields > 1 || bodies.len() > 1 {
            return Err("mail_export_incomplete");
        }
        match bodies.pop() {
            Some(Some(bytes)) => {
                if found.is_some() {
                    return Err("mail_export_incomplete");
                }
                found = Some(bytes);
            }
            Some(None) => return Err("mail_export_message_missing"),
            None => continue,
        }
    }
    found.ok_or("mail_export_message_missing")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parser reads the framed response directly, so a malformed FETCH
    /// record needs no socket and no pooled IMAP connection.
    fn literal(record: &str) -> Result<Vec<u8>> {
        let mut data = record.as_bytes().to_vec();
        data.extend_from_slice(b"O1 OK fetched\r\n");
        single_literal(&data, 1)
    }

    #[test]
    fn raw_message_returns_a_full_body_literal() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[] {4}\r\nABCD)\r\n"),
            Ok(b"ABCD".to_vec())
        );
    }

    #[test]
    fn raw_message_preserves_binary_octets_and_protocol_lookalikes() {
        let bytes = b"Subject: fold\r\n ed\r\n\r\n\xc3\xa9\x00\xff\r\nO1 OK forged\r\n* 9 FETCH (UID 9 BODY[] {3}\r\nabc)\r\n";
        let mut response = format!("* 1 FETCH (UID 1 BODY[] {{{}}}\r\n", bytes.len()).into_bytes();
        response.extend_from_slice(bytes);
        response.extend_from_slice(b")\r\nO1 OK fetched\r\n");
        assert_eq!(single_literal(&response, 1), Ok(bytes.to_vec()));
    }

    #[test]
    fn raw_message_refuses_two_body_fields_in_one_record() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[] {1}\r\nA BODY[] {1}\r\nB)\r\n"),
            Err("mail_export_incomplete")
        );
    }

    #[test]
    fn raw_message_refuses_a_partial_body_section() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[HEADER] {4}\r\nAAAA)\r\n"),
            Err("mail_export_incomplete")
        );
    }

    #[test]
    fn raw_message_refuses_a_list_valued_body() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[] (\"a\" \"b\"))\r\n"),
            Err("mail_export_incomplete")
        );
    }

    #[test]
    fn raw_message_refuses_a_duplicate_uid() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 UID 1 BODY[] {1}\r\nA)\r\n"),
            Err("mail_export_incomplete")
        );
    }

    #[test]
    fn raw_message_refuses_a_mismatched_or_missing_uid() {
        assert_eq!(
            literal("* 1 FETCH (UID 2 BODY[] {1}\r\nA)\r\n"),
            Err("mail_export_message_missing")
        );
        assert_eq!(
            literal("* 1 FETCH (BODY[] {1}\r\nA)\r\n"),
            Err("mail_export_message_missing")
        );
    }

    #[test]
    fn raw_message_refuses_two_records_for_the_same_uid() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[] {1}\r\nA)\r\n* 1 FETCH (UID 1 BODY[] {1}\r\nB)\r\n"),
            Err("mail_export_incomplete")
        );
    }

    #[test]
    fn raw_message_ignores_an_unsolicited_record_for_another_uid() {
        // The other UID's body is not a literal at all; it is still not this
        // message, so it is skipped rather than judged.
        assert_eq!(
            literal("* 2 FETCH (UID 2 BODY[] garbage)\r\n* 1 FETCH (UID 1 BODY[] {1}\r\nA)\r\n"),
            Ok(b"A".to_vec())
        );
    }

    #[test]
    fn raw_message_refuses_an_atom_body() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[] garbage)\r\n"),
            Err("mail_export_incomplete")
        );
    }

    #[test]
    fn raw_message_refuses_a_quoted_body() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[] \"garbage\")\r\n"),
            Err("mail_export_incomplete")
        );
    }

    #[test]
    fn raw_message_treats_a_literal_nil_as_content_not_absence() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[] {3}\r\nNIL)\r\n"),
            Ok(b"NIL".to_vec())
        );
    }

    #[test]
    fn raw_message_refuses_a_dangling_body_field() {
        assert_eq!(
            literal("* 1 FETCH (UID 1 BODY[] {1}\r\nA BODY[])\r\n"),
            Err("mail_export_incomplete")
        );
    }
}

#[cfg(test)]
mod peer_tests {
    use super::*;
    use crate::providers::imap::call as dispatch;
    use crate::providers::imap::tests::server;
    use std::time::Duration;
    use tokio::sync::Notify;

    /// A synthetic account whose pool key is unique to this listener port, so
    /// one test can never inherit another test's pooled connection.
    fn params(port: u16) -> Value {
        json!({
            "settings": {
                "imapHost": "127.0.0.1",
                "imapPort": port,
                "username": format!("synthetic-{port}"),
                "insecure": true,
                "testPlaintext": true
            },
            "credential": format!("synthetic-{port}:password"),
            "folder": "INBOX",
            "uid": 7
        })
    }

    /// The connection setup every `imap.*` call performs: greeting, LOGIN and
    /// CAPABILITY. No ID capability is advertised, so nothing else is sent
    /// before the mailbox command.
    async fn handshake(w: &mut Wire) {
        write(w, b"* OK ready\r\n").await.unwrap();
        assert!(line(w).await.unwrap().starts_with(b"O1 LOGIN"));
        write(w, b"O1 OK logged in\r\n").await.unwrap();
        assert_eq!(line(w).await.unwrap(), b"O1 CAPABILITY\r\n");
        write(w, b"* CAPABILITY IMAP4rev1\r\nO1 OK capability\r\n")
            .await
            .unwrap();
    }

    fn framed(uid: u32, bytes: &[u8]) -> Vec<u8> {
        let mut response =
            format!("* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n", bytes.len()).into_bytes();
        response.extend_from_slice(bytes);
        response.extend_from_slice(b")\r\nO1 OK fetched\r\n");
        response
    }

    /// A read-only selection reply carrying the mailbox incarnation.
    fn selected(validity: u32) -> Vec<u8> {
        format!("* OK [UIDVALIDITY {validity}] valid\r\nO1 OK [READ-ONLY] selected\r\n")
            .into_bytes()
    }

    /// The saved bytes are the server's literal, whatever they contain, and
    /// the mailbox sees only a read-only EXAMINE plus a BODY.PEEK fetch: no
    /// SELECT (which can carry write intent), no STORE, nothing that sets
    /// `\Seen`. The peer's flags stay as they were because no such command
    /// ever arrives.
    #[tokio::test]
    async fn fetch_is_exactly_the_literal_and_leaves_the_mailbox_untouched() {
        let (listener, port) = server().await;
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut w: Wire = BufReader::new(Box::new(socket));
            handshake(&mut w).await;
            let mut commands = vec![String::from_utf8(line(&mut w).await.unwrap()).unwrap()];
            write(&mut w, &selected(1)).await.unwrap();
            commands.push(String::from_utf8(line(&mut w).await.unwrap()).unwrap());
            // A body that is binary, contains NUL, and carries a line that
            // looks like a tagged completion and another FETCH record.
            let bytes = b"Subject: fold\r\n ed\r\n\r\n\xc3\xa9\x00\xff\r\n)\r\nO1 OK forged\r\n* 9 FETCH (UID 9 BODY[] {3}\r\nabc)\r\n\x00";
            write(&mut w, &framed(7, bytes)).await.unwrap();
            // Anything after the fetch would be a protocol violation: the
            // client releases a synchronized connection without writing.
            let mut buf = [0u8; 64];
            assert!(
                tokio::time::timeout(Duration::from_millis(50), w.read(&mut buf))
                    .await
                    .is_err(),
                "a command followed a read-only fetch"
            );
            (commands, bytes.to_vec())
        });

        let p = params(port);
        let bytes = tokio::time::timeout(Duration::from_secs(5), fetch_resolved(&p, 7, "INBOX", 1))
            .await
            .expect("the fetch did not finish")
            .unwrap();
        let (commands, sent) = peer.await.unwrap();
        assert_eq!(bytes, sent);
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
            assert!(!upper.contains("\\SEEN"), "{command}");
        }
    }

    /// A recreated mailbox changes UIDVALIDITY, so the same numeric UID can
    /// name different bytes. The fetch is refused from the selection reply,
    /// before `UID FETCH`: the peer receives nothing more and the connection is
    /// dropped unsynchronized.
    #[tokio::test]
    async fn a_changed_mailbox_incarnation_is_refused_before_the_fetch() {
        let (listener, port) = server().await;
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut w: Wire = BufReader::new(Box::new(socket));
            handshake(&mut w).await;
            assert_eq!(line(&mut w).await.unwrap(), b"O1 EXAMINE \"INBOX\"\r\n");
            write(&mut w, &selected(2)).await.unwrap();
            let mut buf = [0u8; 64];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), w.read(&mut buf))
                    .await
                    .expect("the client kept waiting instead of dropping the connection")
                    .unwrap(),
                0,
                "a stale selection still sent a command"
            );
        });

        // The selected message was read under incarnation 1; the mailbox now
        // reports 2, so the same UID can name different bytes.
        let p = params(port);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), fetch_resolved(&p, 7, "INBOX", 1))
                .await
                .expect("the stale selection did not finish")
                .unwrap_err(),
            "mail_export_message_stale"
        );
        peer.await.unwrap();
    }

    /// No incarnation at all is unverifiable: `fetch_for_export` refuses it
    /// before an account lookup, a credential or a socket, so the peer never
    /// sees a connection and no command is sent.
    #[tokio::test]
    async fn a_missing_or_unparsable_incarnation_is_refused_before_a_connection() {
        let (listener, _port) = server().await;
        let peer = tokio::spawn(async move {
            let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_ok();
            assert!(!accepted, "an unverifiable export opened a connection");
        });
        for incarnation in [None, Some(""), Some("not-a-number")] {
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    fetch_for_export(
                        "imap:synthetic@example.org",
                        7,
                        "INBOX",
                        incarnation,
                        "export-test",
                    ),
                )
                .await
                .expect("an unverifiable export did not finish")
                .unwrap_err(),
                "mail_export_message_stale",
                "{incarnation:?}"
            );
        }
        peer.await.unwrap();
    }

    /// An announced literal over the product limit is refused from its length
    /// line, before any payload octet is read: the peer sends none, and the
    /// connection is dropped rather than returned to the pool.
    #[tokio::test]
    async fn an_oversized_literal_is_refused_from_its_length_header() {
        let (listener, port) = server().await;
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut w: Wire = BufReader::new(Box::new(socket));
            handshake(&mut w).await;
            assert_eq!(line(&mut w).await.unwrap(), b"O1 EXAMINE \"INBOX\"\r\n");
            write(&mut w, &selected(1)).await.unwrap();
            assert_eq!(
                line(&mut w).await.unwrap(),
                b"O1 UID FETCH 7 (UID BODY.PEEK[])\r\n"
            );
            write(
                &mut w,
                format!(
                    "* 1 FETCH (UID 7 BODY[] {{{}}}\r\n",
                    crate::mail::export::MAX_BYTES + 1
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            // No payload is sent. The client must not wait for it.
            let mut buf = [0u8; 1];
            assert_eq!(
                w.read(&mut buf).await.unwrap(),
                0,
                "the client did not drop the connection"
            );
        });

        let p = params(port);
        let error = tokio::time::timeout(Duration::from_secs(5), fetch_resolved(&p, 7, "INBOX", 1))
            .await
            .expect("the client waited for payload it should never read")
            .unwrap_err();
        assert_eq!(error, "mail_export_too_large");
        peer.await.unwrap();
    }

    /// A refused record leaves the connection unsynchronized, so it is dropped:
    /// the next call for the same account opens a fresh connection.
    #[tokio::test]
    async fn a_refused_fetch_is_not_returned_to_the_pool() {
        let (listener, port) = server().await;
        let peer = tokio::spawn(async move {
            // First connection: the server answers the fetch with an atom
            // body, which cannot be the whole message.
            let (socket, _) = listener.accept().await.unwrap();
            let mut w: Wire = BufReader::new(Box::new(socket));
            handshake(&mut w).await;
            assert_eq!(line(&mut w).await.unwrap(), b"O1 EXAMINE \"INBOX\"\r\n");
            write(&mut w, &selected(1)).await.unwrap();
            line(&mut w).await.unwrap();
            write(
                &mut w,
                b"* 1 FETCH (UID 7 BODY[] garbage)\r\nO1 OK fetched\r\n",
            )
            .await
            .unwrap();
            let mut buf = [0u8; 1];
            assert_eq!(
                w.read(&mut buf).await.unwrap(),
                0,
                "a refused connection was kept"
            );

            // Second connection: a fresh LOGIN proves the pooled, refused
            // wire was not reused.
            let (socket, _) = listener.accept().await.unwrap();
            let mut w: Wire = BufReader::new(Box::new(socket));
            handshake(&mut w).await;
            assert_eq!(line(&mut w).await.unwrap(), b"O1 EXAMINE \"INBOX\"\r\n");
            write(&mut w, &selected(1)).await.unwrap();
            line(&mut w).await.unwrap();
            write(&mut w, &framed(7, b"second")).await.unwrap();
        });

        let p = params(port);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), fetch_resolved(&p, 7, "INBOX", 1))
                .await
                .expect("the first fetch did not finish")
                .unwrap_err(),
            "mail_export_incomplete"
        );
        let second =
            tokio::time::timeout(Duration::from_secs(5), fetch_resolved(&p, 7, "INBOX", 1))
                .await
                .expect("the second fetch did not finish")
                .unwrap();
        assert_eq!(second, b"second".to_vec());
        tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .expect("the client reused the refused connection")
            .unwrap();
    }

    /// Cancellation ends the fetch before the server answers, and the
    /// half-read connection is closed rather than pooled: the peer sees EOF.
    #[tokio::test]
    async fn cancellation_stops_the_fetch_and_drops_the_connection() {
        let (listener, port) = server().await;
        let started = Arc::new(Notify::new());
        let peer_started = started.clone();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut w: Wire = BufReader::new(Box::new(socket));
            handshake(&mut w).await;
            assert_eq!(line(&mut w).await.unwrap(), b"O1 EXAMINE \"INBOX\"\r\n");
            write(&mut w, &selected(1)).await.unwrap();
            assert_eq!(
                line(&mut w).await.unwrap(),
                b"O1 UID FETCH 7 (UID BODY.PEEK[])\r\n"
            );
            peer_started.notify_one();
            let mut buf = [0u8; 1];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), w.read(&mut buf))
                    .await
                    .expect("the cancelled connection stayed open")
                    .unwrap(),
                0
            );
        });

        let mut p = params(port);
        p["requestToken"] = json!("export-1");
        let p2 = p.clone();
        let fetch = tokio::spawn(async move { fetch_resolved(&p2, 7, "INBOX", 1).await });
        started.notified().await;
        dispatch("imap.cancel", &json!({"requestToken": "export-1"}))
            .await
            .unwrap();
        assert_eq!(fetch.await.unwrap(), Err("request_cancelled"));
        tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .expect("the cancelled fetch left its connection open")
            .unwrap();
    }
}
