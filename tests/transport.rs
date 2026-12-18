//! Receipts travel from SQLite storage to the packaged client and back unchanged, over real HTTP:
//! Node's `fetch` parses each URL, and a server on 127.0.0.1 finds the request with
//! `receipts_request` and reads it from a ledger reopened after writing.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::thread::JoinHandle;

use gannet_core::api::{ErrorBody, Receipts, receipts_request, receipts_target};
use gannet_core::catalog::{Item, MachineSize, PRICE_VERSION, Usage};
use gannet_core::client::{TARBALL, tarball};
use gannet_core::contract::{REQUEST_NAMES, generate, package_tree, repo};
use gannet_core::ledger::{Hold, Ledger, LedgerError};
use gannet_core::receipt::{ErrorCode, Receipt, ReleaseReason};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use common::{TestStore, evt, req, untar, usd, wallet};

type Histories = BTreeMap<String, Vec<Receipt>>;

/// Holds each key, then settles, releases or leaves it held by its index, so no two histories match.
fn write(ledger: &mut Ledger, account: &str, keys: &[&str], max_cents: usize) {
    ledger
        .credit(
            &evt(&format!("evt-{account}-topup")),
            &wallet("50.000000000000"),
        )
        .unwrap();
    for (i, key) in keys.iter().enumerate() {
        let item = match i % 3 {
            1 => Item::Machine {
                size: MachineSize::Default,
            },
            _ => Item::Model {
                model: common::DEEPSEEK.into(),
            },
        };
        let hold = Hold {
            price_version: PRICE_VERSION.into(),
            item,
            max: usd(&format!("0.{:02}0000000000", max_cents + i)),
        };
        ledger.hold(&req(key), &hold).unwrap();
        let event = evt(&format!("evt-{account}-{i}"));
        let usage = Usage::Tokens {
            input: 10 + i as u64,
            output: 100,
            cached: 0,
        };
        match i % 3 {
            0 => {
                ledger.settle(&req(key), &event, &usage).unwrap();
            }
            1 => {
                ledger
                    .release(&req(key), &event, ReleaseReason::NotDispatched)
                    .unwrap();
            }
            _ => {}
        }
    }
}

fn read(ledger: &Ledger, keys: &[&str]) -> Histories {
    keys.iter()
        .map(|key| (key.to_string(), ledger.receipts(&req(key)).unwrap()))
        .collect()
}

fn error(code: &str, message: String) -> Vec<u8> {
    let code = ErrorCode::parse(code).unwrap();
    serde_json::to_vec(&ErrorBody { code, message }).unwrap()
}

/// Answers as the API does: a target `receipts_request` refuses is a 400, and a request with no
/// receipt a 404.
fn honest(ledger: Ledger) -> impl FnMut(&str) -> (u16, Vec<u8>) + Send + 'static {
    move |target| match receipts_request(target) {
        Err(bad) => (400, error("invalid_request", bad.to_string())),
        Ok(key) => match ledger.receipts(&key).unwrap() {
            rows if rows.is_empty() => {
                let message = LedgerError::UnknownRequest.to_string();
                (404, error("unknown_request", message))
            }
            rows => (200, serde_json::to_vec(&Receipts(rows)).unwrap()),
        },
    }
}

struct Server {
    base: String,
    thread: JoinHandle<Vec<String>>,
}

/// An HTTP/1.1 server on 127.0.0.1 that answers each request target with `answer` and records it.
fn serve(mut answer: impl FnMut(&str) -> (u16, Vec<u8>) + Send + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let thread = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(&stream).lines().map(Result::unwrap);
            let start = lines.next().unwrap();
            while !lines.next().unwrap().is_empty() {}
            let target = start.split(' ').nth(1).unwrap().to_owned();
            if target == "/quit" {
                return seen;
            }
            let (status, body) = answer(&target);
            seen.push(target);
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                _ => "Not Found",
            };
            write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
        }
        unreachable!("the listener stops only at /quit")
    });
    Server { base, thread }
}

impl Server {
    /// Stops the server and returns every target it was asked for, in order.
    fn stop(self) -> Vec<String> {
        let mut stream = TcpStream::connect(self.base.trim_start_matches("http://")).unwrap();
        stream.write_all(b"GET /quit HTTP/1.1\r\n\r\n").unwrap();
        self.thread.join().unwrap()
    }
}

/// Runs `tests/node/transport.mjs` with the client module at `client`.
fn node(client: &std::path::Path, calls: &[(&str, &str)], raw: &[(&str, &str)]) -> Value {
    let input = json!({
        "calls": calls.iter().map(|(base, request)| json!({ "base": base, "request": request })).collect::<Vec<_>>(),
        "raw": raw.iter().map(|(base, target)| json!({ "base": base, "target": target })).collect::<Vec<_>>(),
    });
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), serde_json::to_vec(&input).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(repo().join("tests/node/transport.mjs"))
        .arg(client)
        .arg(file.path())
        .output()
        .expect("Node 24 runs the client");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn rejected(name: &str, status: u16, code: Option<&str>, path: Option<&str>) -> Value {
    json!({ "error": { "name": name, "status": status, "code": code, "path": path } })
}

fn resolved(rows: &[Receipt]) -> Value {
    json!({ "receipts": rows })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The packaged client of this commit and the frozen 1.1.1 one, as module files in `dir`.
fn clients(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let packaged = tarball(&package_tree(&generate()));
    let committed =
        std::fs::read_to_string(repo().join(format!("packages/{TARBALL}.sha256"))).unwrap();
    assert_eq!(
        format!("{}  {TARBALL}\n", hex(&Sha256::digest(&packaged))),
        committed,
        "the client under test is the committed tarball"
    );
    let frozen = std::fs::read(repo().join("packages/gannet-contract-1.1.1.tgz")).unwrap();
    let (current, previous) = (dir.join("current.mjs"), dir.join("1.1.1.mjs"));
    std::fs::write(&current, untar(&packaged, "package/index.js")).unwrap();
    std::fs::write(&previous, untar(&frozen, "package/index.js")).unwrap();
    (current, previous)
}

#[test]
fn every_stored_history_reads_back_exactly_through_the_packaged_client() {
    let store = TestStore::new("transport");
    let theirs = [".", "..", "a&b", "req-held"];
    write(&mut store.open("acct-a"), "a", &REQUEST_NAMES, 1);
    write(&mut store.open("acct-b"), "b", &theirs, 40);

    // Reopen: everything below reads what SQLite kept.
    let (a, b) = (store.open("acct-a"), store.open("acct-b"));
    let (ours, other) = (read(&a, &REQUEST_NAMES), read(&b, &theirs));
    for histories in [&ours, &other] {
        let events: BTreeSet<&str> = histories
            .values()
            .flatten()
            .map(|r| r.event.as_str())
            .collect();
        let receipts = histories.values().map(Vec::len).sum::<usize>();
        assert_eq!(
            events.len(),
            receipts,
            "no two receipts of an account share an event"
        );
    }
    for (key, rows) in ours.iter().chain(&other) {
        assert!(rows.iter().all(|r| r.request.as_str() == key), "{key}");
        assert_eq!(rows[0].event.as_str(), key, "a hold's event is its request");
    }

    let tmp = tempfile::tempdir().unwrap();
    let (current, previous) = clients(tmp.path());
    let (a, b) = (serve(honest(a)), serve(honest(b)));
    let (base_a, base_b) = (a.base.clone(), b.base.clone());
    let mut calls: Vec<(&str, &str)> = REQUEST_NAMES
        .iter()
        .map(|key| (base_a.as_str(), *key))
        .collect();
    calls.extend([(base_a.as_str(), "req-unknown")]);
    calls.extend(theirs.map(|key| (base_b.as_str(), key)));
    calls.extend([(base_b.as_str(), "a/b")]);
    let raw = [
        "/v1/receipts?request=.&request=..",
        "/v1/receipts?request=..&request=.",
        "/v1/receipts?request=.&request=.",
        "/v1/receipts?request=.&account=acct-b",
        "/v1/receipts?request=%2E",
        "/v1/receipts?request=req-held",
        "/v1/receipts/req-held?request=..",
        "/v1/receipts/a%2Fb/",
        "/v1/receipts/%2e",
        "/v1/receipts/req-held",
    ];
    let raw: Vec<(&str, &str)> = raw
        .iter()
        .map(|target| (base_a.as_str(), *target))
        .collect();

    let after = node(&current, &calls, &raw);
    let before = node(&previous, &calls, &[]);
    let (seen_a, seen_b) = (a.stop(), b.stop());

    let mut expected: Vec<Value> = REQUEST_NAMES
        .iter()
        .map(|key| resolved(&ours[*key]))
        .collect();
    expected.push(rejected("ApiError", 404, Some("unknown_request"), None));
    expected.extend(theirs.map(|key| resolved(&other[key])));
    expected.push(rejected("ApiError", 404, Some("unknown_request"), None));
    assert_eq!(after["calls"], json!(expected));
    assert_ne!(
        ours["."], other["."],
        "each account keeps its own history of `.`"
    );
    assert_eq!(
        after["raw"],
        json!([400, 400, 400, 400, 400, 400, 400, 400, 400, 200])
    );

    // What the server was asked for: one target per key, then the raw fetches as URL parsing left
    // them. `/v1/receipts/%2e` is a dot segment, so it arrives as `/v1/receipts/`.
    let targets = |keys: &[&str]| {
        keys.iter()
            .map(|key| receipts_target(&req(key)))
            .collect::<Vec<_>>()
    };
    let mut want_a = targets(&REQUEST_NAMES);
    want_a.push("/v1/receipts/req-unknown".into());
    let mut want_raw: Vec<String> = raw.iter().map(|(_, t)| t.to_string()).collect();
    want_raw[8] = "/v1/receipts/".into();
    let mut want_b = targets(&theirs);
    want_b.push("/v1/receipts/a%2Fb".into());
    assert_eq!(seen_a[..want_a.len()], want_a);
    assert_eq!(
        seen_a[want_a.len()..want_a.len() + want_raw.len()],
        want_raw
    );
    assert_eq!(seen_b[..want_b.len()], want_b);

    // 1.1.1 put `.` and `..` in the path, which URL parsing turned into `/v1/receipts/` and `/v1/`.
    // Every other key read the same.
    let mut before_expected = expected.clone();
    before_expected[0] = rejected("ApiError", 400, Some("invalid_request"), None);
    before_expected[1] = before_expected[0].clone();
    before_expected[REQUEST_NAMES.len() + 1] = before_expected[0].clone();
    before_expected[REQUEST_NAMES.len() + 2] = before_expected[0].clone();
    assert_eq!(before["calls"], json!(before_expected));
    let rest = &seen_a[want_a.len() + want_raw.len()..];
    assert_eq!(rest[..2], ["/v1/receipts/", "/v1/"]);
    assert_eq!(rest[2..], want_a[2..]);
    let rest = &seen_b[want_b.len()..];
    assert_eq!(rest[..2], ["/v1/receipts/", "/v1/"]);
    for (i, key) in REQUEST_NAMES.iter().enumerate() {
        eprintln!(
            "{key:>12}  {:<28}  1.1.1 {}",
            want_a[i], before["calls"][i]["error"]["status"]
        );
    }
}

/// `sequence` of the first receipt written as `N.0`, which serde refuses and JSON.parse reads as N.
fn fractional(body: Vec<u8>) -> Vec<u8> {
    let text = String::from_utf8(body).unwrap();
    let at = text.find("\"sequence\":").unwrap() + "\"sequence\":".len();
    let end = at + text[at..].find(|c: char| !c.is_ascii_digit()).unwrap();
    format!("{}.0{}", &text[..end], &text[end..]).into_bytes()
}

#[test]
fn substituted_and_fractional_replies_fail_over_http() {
    let store = TestStore::new("transport-lies");
    write(&mut store.open("acct-a"), "a", &REQUEST_NAMES, 1);
    let ours = read(&store.open("acct-a"), &REQUEST_NAMES);
    let lies = [
        (".", "..", None, "$[0].request"),
        ("%2e", ".", None, "$[0].request"),
        ("a+b", "a&b", None, "$[0].request"),
        ("req-held", "req-settled", Some("mixed"), "$[1].request"),
        ("a?b#c", "a?b#c", Some("reversed"), "$[1].sequence"),
        ("a/b", "a/b", Some("fractional"), "$[0].sequence"),
    ];
    let answers: BTreeMap<String, Vec<u8>> = lies
        .iter()
        .map(|(asked, answered, how, _)| {
            let mut rows = ours[*answered].clone();
            match how {
                Some("mixed") => rows = [ours[*asked].clone(), rows].concat(),
                Some("reversed") => rows.reverse(),
                _ => {}
            }
            let body = serde_json::to_vec(&Receipts(rows)).unwrap();
            let body = if *how == Some("fractional") {
                fractional(body)
            } else {
                body
            };
            (receipts_target(&req(asked)), body)
        })
        .collect();
    let server = serve(move |target| (200, answers[target].clone()));
    let base = server.base.clone();
    let tmp = tempfile::tempdir().unwrap();
    let (current, previous) = clients(tmp.path());
    let calls: Vec<(&str, &str)> = lies
        .iter()
        .map(|(asked, ..)| (base.as_str(), *asked))
        .collect();
    let after = node(&current, &calls, &[]);
    let before = node(&previous, &calls[1..], &[]);
    server.stop();
    let expected: Vec<Value> = lies
        .iter()
        .map(|(.., path)| rejected("ContractError", 200, None, Some(path)))
        .collect();
    assert_eq!(after["calls"], json!(expected));
    // 1.1.1 resolved every lie it could fetch. It never asked for `.`.
    for (i, call) in before["calls"].as_array().unwrap().iter().enumerate() {
        assert!(
            call.get("receipts").is_some(),
            "1.1.1 accepted {}: {call}",
            lies[i + 1].0
        );
    }
}
