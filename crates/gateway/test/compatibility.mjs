import fs from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import { body, fund, last, std, X } from './cases.mjs';
import { scan } from './guard.mjs';
import { call, chat, sleep } from './runtime.mjs';

function accountFile(rt, account) {
  return rt.sqliteFiles().find((file) => {
    const db = new DatabaseSync(file);
    try {
      return db.prepare("SELECT 1 FROM sqlite_master WHERE name='access_account'").get()
        && db.prepare('SELECT account FROM access_account').get()?.account === account;
    } finally {
      db.close();
    }
  });
}

function snapshot(file, change) {
  const db = new DatabaseSync(file, { readBigInts: true });
  try {
    change?.(db);
    const tables = db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT GLOB '_*' ORDER BY name").all();
    return JSON.stringify([
      db.prepare('PRAGMA schema_version').get(),
      ...tables.map(({ name }) => db.prepare(`SELECT * FROM "${name}" ORDER BY rowid`).all()),
    ], (_, v) => typeof v === 'bigint' ? String(v) : v);
  } finally {
    db.close();
  }
}

function nativeSpend(db) {
  const schema = fs.readFileSync(new URL('../../../src/access/spend.sql', import.meta.url), 'utf8');
  const guards = db.prepare("SELECT sql FROM sqlite_master WHERE name IN ('spend_jobs','request_streams')").all();
  db.exec(`DROP TRIGGER IF EXISTS request_streams;
    ALTER TABLE spend RENAME TO previous;
    DROP INDEX spend_period_user;
    ${schema}
    ALTER TABLE spend ADD COLUMN ended INTEGER NOT NULL DEFAULT 0;
    INSERT INTO spend SELECT request, user, key, period, fingerprint, exposure, state,
      (SELECT MAX(seq) FROM entry), seq, ended FROM previous;
    DROP TABLE previous;
    ${guards.map(g => g.sql).join(';')}`);
}

export async function storageCompatibility(t) {
  const rt = t.rt;
  const account = t.acct('compat');
  await fund(t, account, 'monthly', X);
  const original = await chat(t.base(), account, body('saved'), { scenario: std() });
  const receipt = last(original, 'receipt').receipt;
  t.check('original job settled', receipt.status === 'settled', receipt.status);
  rt.kill();
  await sleep(400);
  const saved = rt.persist;
  const inventory = { accounts: [account], pots: [] };
  t.check('the saved inventory is complete', scan(saved, inventory).ready);
  for (const kind of ['accounts', 'pots']) {
    const report = scan(saved, { ...inventory, [kind]: [...inventory[kind], 'missing'] });
    t.check(`missing ${kind} block downgrade`, !report.ready && report.unsafe.some((o) => o.name === 'missing'), report.ready);
  }
  const layouts = [
    ['ledger_seq', nativeSpend],
    ['run', (db) => db.exec('ALTER TABLE spend RENAME COLUMN ended TO run')],
    ['mixed', (db) => db.exec("ALTER TABLE spend ADD COLUMN run TEXT NOT NULL DEFAULT 'live'")],
    ['partial', (db) => db.exec('ALTER TABLE member RENAME COLUMN jobs TO old_jobs')],
  ];
  try {
    for (const [label, change] of layouts) {
      rt.persist = saved + '-' + label;
      fs.cpSync(saved, rt.persist, { recursive: true });
      const file = accountFile(rt, account);
      const before = snapshot(file, change);
      const report = scan(rt.persist, inventory);
      t.check(`${label} blocks downgrade`, !report.ready && report.unsafe.some((o) => o.name === account), report.ready);
      const from = t.provider.log.length;
      for (const route of ['direct', 'proxy']) {
        await rt.start();
        const read = await call(rt.base(route), '/system/ledger/state', account, {});
        const write = await chat(rt.base(route), account, body('new'), { scenario: std() });
        t.check(`${label} on ${route} refuses reads and writes before upgrade`,
          read.status === 503 && read.json?.error === 'schema_mismatch' && write.status === 503,
          [read.status, read.json?.error, write.status]);
        rt.kill();
        await sleep(400);
        const unchanged = snapshot(file) === before;
        t.check(`${label} on ${route} leaves schema and rows intact`, unchanged, unchanged);
      }
      const starts = t.provider.since(from).filter((e) => e.ev === 'start').length;
      t.check(`${label} starts no supplier`, starts === 0, starts);
    }
  } finally {
    rt.persist = saved;
    await rt.start();
  }
  const from = t.provider.log.length;
  const replay = await chat(t.base(), account, body('saved'), { scenario: std() });
  const history = await call(t.base(), '/v1/requests/saved', account, null, 'GET');
  t.check('the original file reopens and serves the same settlement once',
    replay.body?.type === 'known' && history.json?.receipts.length === 2 &&
    JSON.stringify(history.json.receipts[1]) === JSON.stringify(receipt) && !t.provider.since(from).some((e) => e.ev === 'start'));
}
