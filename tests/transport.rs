//! Receipts travel from SQLite storage to the packaged client and back unchanged, over real HTTP:
//! Node's `fetch` parses each URL, and a server on 127.0.0.1 finds the request with
//! `receipts_request` and reads it from a ledger reopened after writing.

#![allow(clippy::unwrap_used)]

mod common;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::thread::JoinHandle;

use gannet_core::api::{ErrorBody, Receipts, receipts_request, receipts_target};
use gannet_core::catalog::{Item, MachineSize, PRICE_VERSION, Usage};
use gannet_core::client::{TARBALL, tarball};
use gannet_core::contract::{REQUEST_NAMES, generate, package_tree, repo};
use gannet_core::ledger::{Correction, Hold, Ledger, LedgerError};
use gannet_core::receipt::{CorrectionReason, ErrorCode, PendingReason, Receipt, ReleaseReason};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use common::{TestStore, evt, req, untar, usd, wallet};

type Histories = BTreeMap<String, Vec<Receipt>>;

/// Writes a history for each key, its shape picked by index: held then settled, released, left
/// held, pending, pending then settled and corrected, pending then released, settled and corrected
/// twice, and denied. Each hold asks for a different maximum, so no two histories match.
fn write(ledger: &mut Ledger, account: &str, keys: &[&str], max_cents: usize) {
    ledger
        .credit(
            &evt(&format!("evt-{account}-topup")),
            &wallet("50.000000000000"),
        )
        .unwrap();
    for (i, key) in keys.iter().enumerate() {
        let (request, shape) = (req(key), i % 8);
        let item = match shape {
            1 | 5 => Item::Machine {
                size: MachineSize::Default,
            },
            _ => Item::Model {
                model: common::DEEPSEEK.into(),
            },
        };
        let max = match shape {
            7 => "60.000000000000".to_owned(),
            _ => format!("0.{:02}0000000000", max_cents + i),
        };
        let hold = Hold {
            price_version: PRICE_VERSION.into(),
            item,
            max: usd(&max),
        };
        ledger.hold(&request, &hold).unwrap();
        let event = |step: &str| evt(&format!("evt-{account}-{i}-{step}"));
        if matches!(shape, 3..=5) {
            let reason = PendingReason::UsageUnknown;
            ledger
                .mark_pending(&request, &event("pending"), reason)
                .unwrap();
        }
        if matches!(shape, 0 | 4 | 6) {
            let usage = Usage::Tokens {
                input: 10 + i as u64,
                output: 100,
                cached: 0,
            };
            ledger.settle(&request, &event("settle"), &usage).unwrap();
        }
        if matches!(shape, 1 | 5) {
            let reason = ReleaseReason::NotDispatched;
            ledger.release(&request, &event("release"), reason).unwrap();
        }
        let corrections = [0, 0, 0, 0, 1, 0, 2, 0][shape];
        for n in 0..corrections {
            let refund = Correction {
                refund: usd("0.000000000001"),
                reason: CorrectionReason::BillingError,
            };
            let event = event(&format!("correct-{n}"));
            ledger.correct(&request, &event, &refund).unwrap();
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

/// The packaged client of this commit, then the kept 1.1.2-rc.3, 1.1.2-rc.2 and 1.1.1 ones, as
/// module files in `dir`.
fn clients(dir: &std::path::Path) -> [std::path::PathBuf; 4] {
    let packaged = tarball(&package_tree(&generate()));
    let committed =
        std::fs::read_to_string(repo().join(format!("packages/{TARBALL}.sha256"))).unwrap();
    assert_eq!(
        format!("{}  {TARBALL}\n", hex(&Sha256::digest(&packaged))),
        committed,
        "the client under test is the committed tarball"
    );
    let kept = |version: &str| {
        std::fs::read(repo().join(format!("packages/gannet-contract-{version}.tgz"))).unwrap()
    };
    [
        ("current", packaged),
        ("1.1.2-rc.3", kept("1.1.2-rc.3")),
        ("1.1.2-rc.2", kept("1.1.2-rc.2")),
        ("1.1.1", kept("1.1.1")),
    ]
    .map(|(name, tgz)| {
        let module = dir.join(format!("{name}.mjs"));
        std::fs::write(&module, untar(&tgz, "package/index.js")).unwrap();
        module
    })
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
    let [current, _, rc2, previous] = clients(tmp.path());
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
    let candidate = node(&rc2, &calls, &[]);
    let (seen_a, seen_b) = (a.stop(), b.stop());

    let mut expected: Vec<Value> = REQUEST_NAMES
        .iter()
        .map(|key| resolved(&ours[*key]))
        .collect();
    expected.push(rejected("ApiError", 404, Some("unknown_request"), None));
    expected.extend(theirs.map(|key| resolved(&other[key])));
    expected.push(rejected("ApiError", 404, Some("unknown_request"), None));
    assert_eq!(after["calls"], json!(expected));
    assert_eq!(
        candidate["calls"], after["calls"],
        "1.1.2-rc.2 reads every history alike"
    );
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
    assert_eq!(rest[2..want_a.len()], want_a[2..]);
    assert_eq!(
        rest[want_a.len()..],
        want_a,
        "1.1.2-rc.2 asks for the same targets"
    );
    let rest = &seen_b[want_b.len()..];
    assert_eq!(rest[..2], ["/v1/receipts/", "/v1/"]);
    assert_eq!(rest[2..want_b.len()], want_b[2..]);
    assert_eq!(rest[want_b.len()..], want_b);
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

/// The accounts, events and sequences of a served history that the expectation in `message`
/// repeats. The request the caller passed and positions such as `$[2]` are not the history's.
fn echoed(message: &str, body: &[u8], asked: &str) -> Vec<String> {
    let expected = message.split_once(": expected ").map_or("", |(_, e)| e);
    let expected = expected.replace(&serde_json::to_string(asked).unwrap(), "");
    let mut text = String::new();
    let mut rest = expected.as_str();
    while let Some(open) = rest.find('[') {
        text.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        rest = if digits > 0 && after[digits..].starts_with(']') {
            &after[digits + 1..]
        } else {
            text.push('[');
            after
        };
    }
    text.push_str(rest);
    let mut ids = BTreeSet::new();
    let rows: Value = serde_json::from_slice(body).unwrap();
    for row in rows.as_array().unwrap() {
        let corrects = &row["corrects"];
        for value in [
            &row["account"],
            &row["event"],
            &row["sequence"],
            &corrects["event"],
        ] {
            ids.insert(value.to_string().trim_matches('"').to_owned());
        }
        ids.insert(corrects["sequence"].to_string());
    }
    ids.remove("null");
    ids.retain(|id| id.len() > 1 || id.parse::<u8>().is_ok());
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    ids.into_iter()
        .filter(|id| {
            text.match_indices(id.as_str()).any(|(at, _)| {
                id.parse::<f64>().is_err()
                    || !(digit(text[..at].chars().next_back())
                        || digit(text[at + id.len()..].chars().next()))
            })
        })
        .collect()
}

/// Answers each target with the bodies queued for it, one per request, in order.
fn replay(answers: &[(String, Vec<u8>)]) -> Server {
    let mut queued: BTreeMap<String, VecDeque<Vec<u8>>> = BTreeMap::new();
    for (target, body) in answers {
        queued
            .entry(target.clone())
            .or_default()
            .push_back(body.clone());
    }
    serve(move |target| {
        let body = queued.get_mut(target).and_then(VecDeque::pop_front);
        (200, body.expect("each answer is asked for once"))
    })
}

#[test]
fn substituted_impossible_and_fractional_replies_fail_over_http() {
    let store = TestStore::new("transport-lies");
    write(&mut store.open("acct-a"), "a", &REQUEST_NAMES, 1);
    let ours = read(&store.open("acct-a"), &REQUEST_NAMES);
    let rows = |key: &str| -> Vec<Value> {
        ours[key]
            .iter()
            .map(|r| serde_json::to_value(r).unwrap())
            .collect()
    };
    let body = |rows: Vec<Value>| serde_json::to_vec(&rows).unwrap();
    // `.` is held then settled, `..` released, `%2e` pending, settled and corrected, `%2e%2e`
    // settled and corrected twice, and `%2E%2E` denied.
    let dot = rows(".");
    let mut other_account = dot.clone();
    other_account[1]["account"] = json!("acct-b");
    let mut repeated = dot.clone();
    repeated.push(dot[1].clone());
    repeated[2]["sequence"] = json!(dot[1]["sequence"].as_u64().unwrap() + 1);
    let mut unsettled = rows("%2e");
    unsettled.remove(2);
    let mut after_denial = rows("%2E%2E");
    after_denial.push(rows("..")[1].clone());
    after_denial[1]["request"] = json!("%2E%2E");
    after_denial[1]["sequence"] = json!(after_denial[0]["sequence"].as_u64().unwrap() + 1);
    let mut misnamed = rows("%2e%2e");
    misnamed[2]["corrects"]["sequence"] = misnamed[0]["sequence"].clone();
    let mut swapped = rows("%2e%2e");
    swapped.swap(2, 3);
    let mut first_account = dot.clone();
    first_account[0]["account"] = json!("acct_unrelated_example");
    let mut renamed_settle = rows("%2e");
    renamed_settle[2]["event"] = json!("evt_other_example");
    // Each lie with the path where this client refuses it, and whether 1.1.2-rc.2 resolved it.
    let lies = [
        (".", body(rows("..")), "$[0].request", false),
        ("%2e", body(rows(".")), "$[0].request", false),
        ("a+b", body(rows("a&b")), "$[0].request", false),
        (
            "req-held",
            body([rows("req-held"), rows("req-settled")].concat()),
            "$[4].request",
            false,
        ),
        ("%2e%2e", body(swapped), "$[3].sequence", false),
        ("a/b", fractional(body(rows("a/b"))), "$[0].sequence", false),
        (".", body(other_account), "$[1].account", true),
        (".", body(repeated), "$[2].event", true),
        (".", body(vec![dot[1].clone()]), "$[0].event", true),
        ("%2e", body(unsettled), "$[2].status", true),
        ("%2E%2E", body(after_denial), "$[1].status", true),
        ("%2e%2e", body(misnamed), "$[2].corrects.sequence", true),
        (".", body(first_account), "$[1].account", true),
        ("%2e", body(renamed_settle), "$[3].corrects.event", true),
    ];
    let answers: Vec<(String, Vec<u8>)> = lies
        .iter()
        .map(|(asked, body, ..)| (receipts_target(&req(asked)), body.clone()))
        .collect();
    let tmp = tempfile::tempdir().unwrap();
    let [current, rc3, rc2, previous] = clients(tmp.path());
    let run = |client: &std::path::Path, skip: &[&str]| {
        let server = replay(&answers);
        let calls: Vec<(&str, &str)> = lies
            .iter()
            .filter(|(asked, ..)| !skip.contains(asked))
            .map(|(asked, ..)| (server.base.as_str(), *asked))
            .collect();
        let result = node(client, &calls, &[]);
        server.stop();
        result
    };
    // What each refusal repeats of the history it refused.
    let repeats = |result: &Value| -> Vec<Vec<String>> {
        let messages = result["messages"].as_array().unwrap();
        lies.iter()
            .zip(messages)
            .map(|((asked, body, ..), message)| echoed(message.as_str().unwrap_or(""), body, asked))
            .collect()
    };

    let refused = |path: &str| rejected("ContractError", 200, None, Some(path));
    let expected: Vec<Value> = lies.iter().map(|(.., path, _)| refused(path)).collect();
    let after = run(&current, &[]);
    assert_eq!(after["calls"], json!(expected));
    assert!(
        repeats(&after).iter().all(Vec::is_empty),
        "{:?}",
        repeats(&after)
    );
    // 1.1.2-rc.3 refused each lie at the same path, but its errors repeated the other account, the
    // settle's event and sequences that the history held.
    let rc3_after = run(&rc3, &[]);
    assert_eq!(rc3_after["calls"], json!(expected));
    let shown = repeats(&rc3_after);
    assert_eq!(shown[12], ["acct_unrelated_example"]);
    assert_eq!(shown[13], ["11", "evt_other_example"]);
    eprintln!("1.1.2-rc.3 repeated {shown:?}");
    // 1.1.2-rc.2 refused the substitutions and the fractional sequence alike, and resolved every
    // history no ledger records.
    let candidate: Vec<Value> = lies
        .iter()
        .map(|(_, body, path, resolved)| match resolved {
            true => json!({ "receipts": serde_json::from_slice::<Value>(body).unwrap() }),
            false => refused(path),
        })
        .collect();
    assert_eq!(run(&rc2, &[])["calls"], json!(candidate));
    // 1.1.1 resolved every lie it could fetch. It never asked for `.`.
    let before = run(&previous, &["."]);
    for call in before["calls"].as_array().unwrap() {
        assert!(call.get("receipts").is_some(), "1.1.1 accepted {call}");
    }

    let twice_corrected = rows("%2e%2e");
    for (field, path) in [
        (None, None),
        (Some("event"), Some("$[3].corrects.event")),
        (Some("sequence"), Some("$[3].corrects.sequence")),
    ] {
        let mut history = twice_corrected.clone();
        let expected = match path {
            None => json!({ "receipts": twice_corrected }),
            Some(path) => refused(path),
        };
        if let Some(field) = field {
            history[3]["corrects"][field] = history[2][field].clone();
        }
        let bytes = body(history);
        let server = replay(&[(receipts_target(&req("%2e%2e")), bytes.clone())]);
        let after = node(&current, &[(server.base.as_str(), "%2e%2e")], &[]);
        server.stop();
        assert_eq!(
            after["calls"],
            json!([expected]),
            "second correction {field:?}"
        );
        let message = after["messages"][0].as_str().unwrap_or("");
        assert!(
            echoed(message, &bytes, "%2e%2e").is_empty(),
            "second correction {field:?}: {message}"
        );
    }
}

/// Every history a ledger records in up to four operations on one request reads back exactly
/// through the packaged client over HTTP. A read between operations returns the history of a
/// shorter run, so this covers every reply a caller could see along the way.
#[test]
fn every_history_of_four_ledger_operations_reads_back_exactly() {
    let store = TestStore::new("transport-runs");
    let mut ledger = store.open("acct-a");
    ledger
        .credit(&evt("evt-topup"), &wallet("50.000000000000"))
        .unwrap();
    let mut runs: Vec<Vec<usize>> = vec![Vec::new()];
    let mut keys = Vec::new();
    for _ in 0..4 {
        runs = runs
            .iter()
            .flat_map(|run| (0..7).map(move |op| [run.as_slice(), &[op]].concat()))
            .collect();
        for run in &runs {
            let key = format!("q{}", keys.len());
            let request = req(&key);
            for (step, op) in run.iter().enumerate() {
                let event = evt(&format!("e{}-{step}", keys.len()));
                let refund = |amount: &str| Correction {
                    refund: usd(amount),
                    reason: CorrectionReason::BillingError,
                };
                let usage = Usage::Tokens {
                    input: 10,
                    output: 100,
                    cached: 0,
                };
                // Each operation may be refused. A refusal records nothing.
                let _ = match op {
                    0 => ledger.hold(&request, &common::model_hold("0.010000000000")),
                    1 => ledger.hold(&request, &common::model_hold("90.000000000000")),
                    2 => ledger.mark_pending(&request, &event, PendingReason::UsageUnknown),
                    3 => ledger.settle(&request, &event, &usage),
                    4 => ledger.release(&request, &event, ReleaseReason::NotDispatched),
                    5 => ledger.correct(&request, &event, &refund("0.000000000001")),
                    _ => ledger.correct(&request, &event, &refund("90.000000000000")),
                };
            }
            keys.push(key);
        }
    }
    drop(ledger);
    let ledger = store.open("acct-a");
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let histories = read(&ledger, &keys);

    let shape = |rows: &[Receipt]| -> String {
        let statuses = rows
            .iter()
            .map(|r| serde_json::to_value(r).unwrap()["status"].clone());
        statuses
            .map(|status| status.as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let shapes: BTreeSet<String> = histories.values().map(|rows| shape(rows)).collect();
    assert_eq!(
        shapes,
        BTreeSet::from([
            "",
            "denied",
            "held",
            "held pending",
            "held pending released",
            "held pending settled",
            "held pending settled corrected",
            "held released",
            "held settled",
            "held settled corrected",
            "held settled corrected corrected",
        ])
        .into_iter()
        .map(str::to_owned)
        .collect()
    );

    let tmp = tempfile::tempdir().unwrap();
    let [current, ..] = clients(tmp.path());
    let server = serve(honest(ledger));
    let calls: Vec<(&str, &str)> = keys
        .iter()
        .map(|key| (server.base.as_str(), *key))
        .collect();
    let after = node(&current, &calls, &[]);
    server.stop();
    let expected: Vec<Value> = keys
        .iter()
        .map(|key| match histories[*key].as_slice() {
            [] => rejected("ApiError", 404, Some("unknown_request"), None),
            rows => resolved(rows),
        })
        .collect();
    assert_eq!(after["calls"], json!(expected));
    eprintln!("{} runs, {} shapes", keys.len(), shapes.len());
}
