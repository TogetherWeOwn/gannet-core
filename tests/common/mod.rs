#![allow(dead_code, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use gannet_core::catalog::{Item, PRICE_VERSION};
use gannet_core::ledger::{Credit, Hold, Ledger, Source, Store};
use gannet_core::money::Amount;
use gannet_core::receipt::{AccountId, EventKey, Receipt, RequestKey};

pub const NOW_MS: i64 = 1_797_573_600_000;

pub fn clock() -> i64 {
    NOW_MS
}

pub struct TestStore {
    pub store: Store,
    _tmp: Option<tempfile::TempDir>,
}

impl TestStore {
    pub fn new(test: &str) -> TestStore {
        let (dir, tmp) = match std::env::var_os("GANNET_EVIDENCE_DIR") {
            Some(root) => {
                let dir = PathBuf::from(root).join(test);
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                (dir, None)
            }
            None => {
                let tmp = tempfile::tempdir().unwrap();
                (tmp.path().to_path_buf(), Some(tmp))
            }
        };
        TestStore {
            store: at(&dir, Duration::from_secs(5)),
            _tmp: tmp,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.store.dir
    }

    pub fn open(&self, account: &str) -> Ledger {
        self.store.open(&acct(account)).unwrap()
    }

    pub fn file(&self, account: &str) -> PathBuf {
        self.dir().join(format!("{account}.sqlite"))
    }

    pub fn dump(&self, account: &str) -> Vec<String> {
        let conn = rusqlite::Connection::open(self.file(account)).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT seq, event_key, fingerprint, kind, hold_seq, monthly_available, monthly_held,
                        wallet_available, wallet_held, recorded_at_ms, receipt FROM entry ORDER BY seq",
            )
            .unwrap();
        stmt.query_map([], |r| {
            let cols: Vec<String> = (0..11)
                .map(|i| format!("{:?}", r.get::<_, rusqlite::types::Value>(i).unwrap()))
                .collect();
            Ok(cols.join("|"))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }
}

pub fn at(dir: &Path, wait: Duration) -> Store {
    Store {
        dir: dir.to_path_buf(),
        wait,
        clock,
    }
}

pub fn acct(s: &str) -> AccountId {
    AccountId::parse(s).unwrap()
}

pub fn req(s: &str) -> RequestKey {
    RequestKey::parse(s).unwrap()
}

pub fn evt(s: &str) -> EventKey {
    EventKey::parse(s).unwrap()
}

pub fn usd(s: &str) -> Amount {
    Amount::parse(s).unwrap()
}

pub fn monthly(amount: &str) -> Credit {
    Credit {
        source: Source::Monthly,
        amount: usd(amount),
    }
}

pub fn wallet(amount: &str) -> Credit {
    Credit {
        source: Source::Wallet,
        amount: usd(amount),
    }
}

pub const DEEPSEEK: &str = "deepseek-v4.1-flash-1214";

pub fn model_hold(max: &str) -> Hold {
    Hold {
        price_version: PRICE_VERSION.into(),
        item: Item::Model {
            model: DEEPSEEK.into(),
        },
        max: usd(max),
    }
}

pub fn json(receipt: &Receipt) -> String {
    serde_json::to_string(receipt).unwrap()
}

pub fn count_kind(t: &TestStore, account: &str, kind: &str) -> usize {
    let conn = rusqlite::Connection::open(t.file(account)).unwrap();
    conn.query_row("SELECT COUNT(*) FROM entry WHERE kind = ?1", [kind], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap() as usize
}

/// The file `name` in a gzipped ustar archive, as text.
pub fn untar(tgz: &[u8], name: &str) -> String {
    let mut tar = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(tgz), &mut tar).unwrap();
    let mut at = 0;
    while tar[at] != 0 {
        let header = &tar[at..at + 512];
        let path = std::str::from_utf8(&header[..100])
            .unwrap()
            .trim_end_matches('\0');
        let size =
            usize::from_str_radix(std::str::from_utf8(&header[124..135]).unwrap(), 8).unwrap();
        let body = &tar[at + 512..at + 512 + size];
        if path == name {
            return String::from_utf8(body.to_vec()).unwrap();
        }
        at += 512 + size.next_multiple_of(512);
    }
    panic!("{name} is not in the archive");
}
