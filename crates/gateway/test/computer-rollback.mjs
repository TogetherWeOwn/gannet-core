// Switches to the M5 Worker and back. Use just one local workerd process
// group at a time. Never start the old writer with a live machine.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { earlier } from './earlier.mjs';
import { guard, scan } from './guard.mjs';
import { adoptAll, migrate } from './migration.mjs';
import { Runtime, SYSTEM_KEY, WEB_KEY, provision, sleep, system, user, web } from './runtime.mjs';

const old = earlier('0d4dce4c29ba80c5d961220e3b0674fa7fcb8834');
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-computer-'));
const persist = path.join(dir,'working');
const prior = path.join(dir,'closed');
const account = 'acct_rollback';
const inventory = { accounts:[account], pots:[] };
const rt = new Runtime({ name:'rollback', config:old, persist, port:18817, vars:{ CLOCK:'controlled', SYSTEM_KEY, WEB_KEY, WRITER_TERM:'1' }, logDir:dir });
const base = () => rt.base('direct');
const halt = async () => { rt.kill(); await sleep(450); };
const start = async config => { rt.config = config; await rt.start(); };
const registry = async (op,body) => { const r = await system(base(),op,'term',body); return { status:r.status, body:r.json }; };
const adopt = () => migrate(path.join(rt.persist,'v3','do'),registry);
const control = async (op,body) => {
  const r = await system(base(),op,account,body);
  assert.equal(r.status,200,op + ': ' + r.status);
  return r.json;
};
try {
  await start(old);
  const token = await provision(base(),account);
  const get = async (endpoint, status=200) => {
    const r = await user(base(),endpoint,token,null,'GET');
    assert.equal(r.status,status);
    return r.json;
  };
  const submit = async (request,action) => {
    const r = await user(base(),'/v1/computers',token,{request,action});
    assert.equal(r.status,200,request + ': ' + r.status);
    return r.json;
  };
  const dashboard = async () => {
    const r = await web(base(),'dashboard',account,{by:'o-' + account,generation:'0'});
    assert.equal(r.status,200);
    return r.json;
  };
  const credit = { event:'grant', credit:{ source:'monthly',amount:'20.000000000000' } };
  const before = await control('ledger/credit',credit);
  await get('/v1/computers',404);
  await halt();
  fs.cpSync(persist,prior,{recursive:true});
  await start('wrangler.toml');
  await get('/v1/balance',503);
  await adopt();
  assert.deepEqual(await get('/v1/balance'),before);
  await control('computers/control',{at:4});
  const create = {op:'create',size:'default',seconds:3600,max_fee:'0.000000000000'};
  await submit('a',create);
  await control('computers/control',{at:15,fault:{lost_stop:{delay:25,report_after:65}}});
  const pending = await submit('stop',{op:'stop',source:'a'});
  assert.equal(pending.blocked,true);
  assert.equal((await guard(base(),inventory)).ready,false);
  await halt();
  assert.equal(scan(persist,inventory).ready,false);
  // Lose one confirmed start in a closed copy, or restore a machine owned
  // by a different account. Neither copy may release or replace the hold.
  for (const [field, value] of [['start',null],['machine','another/vm/a']]) {
    rt.persist = path.join(dir,'damaged-'+field);
    fs.cpSync(persist,rt.persist,{recursive:true});
    const files = rt.sqliteFiles().filter(f => path.basename(path.dirname(f)) === 'gannet-gateway-Account' &&
      path.basename(f) !== 'metadata.sqlite');
    assert.equal(files.length,1);
    const db = new DatabaseSync(files[0]);
    try {
      const key = 'vm1/attempt/a';
      const attempt = JSON.parse(db.prepare('SELECT v FROM gateway_meta WHERE k=?').get(key).v);
      attempt[field] = value;
      db.prepare('UPDATE gateway_meta SET v=? WHERE k=?').run(JSON.stringify(attempt),key);
    } finally {
      db.close();
    }
    const damaged = scan(rt.persist,inventory);
    assert.ok(damaged.unsafe.some(o => o.problems.includes('computer inventory mismatch')));
    await start('wrangler.toml');
    const report = await system(base(),'computers/control',account,{at:80});
    assert.equal(report.status,503);
    assert.equal(report.json.error,'computer_evidence_missing');
    const replacement = await user(base(),'/v1/computers',token,{request:'b',action:create});
    assert.equal(replacement.status,503);
    assert.deepEqual(await get('/v1/balance'),pending.balance);
    await halt();
  }
  rt.persist = persist;
  await start('wrangler.toml');
  assert.deepEqual(await get('/v1/computers'),pending);
  await control('computers/control',{at:80});
  const settled = await submit('remove',{op:'remove',source:'a'});
  const receipt = settled.runs[0].receipts.at(-1);
  assert.equal(receipt.charged.total,'0.001000000000');
  // Carry an additive fee through the old reader too. It must see the
  // wallet debit, and must never admit a paid burst on the smaller subtotal.
  const plan = {seat_price:'20.000000000000',members:1,purchased:1,burst_enabled:true,burst_cap:'1.000000000000'};
  await control('ledger/credit',{event:'extra',credit:{source:'wallet',amount:'1.000000000000'}});
  await control('plan',plan);
  await control('computers/control',{spare:true});
  await submit('b',{...create,seconds:1});
  await control('computers/control',{at:81});
  await submit('c',{...create,seconds:1,max_fee:'0.150000000000'});
  await control('computers/control',{at:82});
  for (const source of ['b','c']) await submit('remove-'+source,{op:'remove',source});
  assert.equal((await guard(base(),inventory)).ready,false);
  await control('plan',{...plan,burst_enabled:false,burst_cap:'0.000000000000'});
  const final = await get('/v1/computers');
  const paid = final.runs.find(r => r.id === 'c').receipts.at(-1);
  assert.equal(paid.computer_fee.start,'0.150000000000');
  assert.equal(final.balance.wallet,'0.850000000000');
  assert.equal((await guard(base(),inventory)).ready,true);
  const listed = (await dashboard()).requests;
  assert.deepEqual(listed.map(r => r.request),['c','b','a']);
  assert.equal((await system(base(),'capacity/pause','billing',{paused:true})).status,200);
  assert.equal((await registry('term/release',{})).body.error,'still_open');
  await halt();
  rt.vars.WRITER_TERM = '2';
  await start('wrangler.toml');
  await get('/v1/balance',503);
  assert.deepEqual(await registry('term/release',{}),{status:409,body:{error:'unreconciled',unreconciled:3,uncompared:0}});
  await adoptAll(path.join(persist,'v3','do'),registry);
  await get('/v1/balance',503);
  assert.deepEqual(await registry('term/release',{}),{status:200,body:{phase:'released',left:0,refused:[]}});
  await halt();
  assert.equal(scan(persist,inventory).ready,true);
  await start(old);
  await get('/v1/computers',404);
  assert.deepEqual(await get('/v1/balance'),final.balance);
  assert.deepEqual(await control('ledger/receipt',{event:receipt.event}),receipt);
  assert.deepEqual(await control('ledger/receipt',{event:paid.event}),paid);
  // The old writer adds a request and more credits than one balance adds up. The new dashboard must have them all.
  const chat = {request:'during',item:{kind:'model',model:'deepseek-v4.1-flash-1214'},max:'0.010000000000'};
  assert.equal((await user(base(),'/v1/ledger/hold',token,chat)).json.status,'held');
  await control('ledger/release',{request:'during',event:'during-end'});
  for (let i = 0; i < 120; i++) await control('ledger/credit',{event:'many-' + i,credit:{source:'wallet',amount:'0.000000000001'}});
  const after = await control('ledger/credit',{event:'after',credit:{source:'wallet',amount:'1.000000000000'}});
  await halt();
  rt.vars.WRITER_TERM = '3';
  // Every balance starts at the last receipt. One that the entries don't add up to must not come into service.
  rt.persist = path.join(dir,'differs');
  fs.cpSync(persist,rt.persist,{recursive:true});
  rt.edit(db => assert.equal(db.prepare("UPDATE entry SET receipt = json_set(receipt, '$.balance.wallet', '900.000000000000') WHERE event_key = 'during-end'").run().changes,1));
  await start('wrangler.toml');
  await assert.rejects(adopt(),{actual:409});
  await get('/v1/balance',503);
  await halt();
  rt.persist = persist;
  await start('wrangler.toml');
  await get('/v1/balance',503);
  await adopt();
  // This read comes before any change, so it adds up everything after the last receipt.
  assert.deepEqual(await get('/v1/balance'),after);
  const back = await dashboard();
  assert.deepEqual(back.balance,after);
  assert.deepEqual(back.requests.slice(1),listed);
  assert.deepEqual(back.requests[0].events.map(e => e.event),['during','during-end']);
  const replay = await submit('a',create);
  assert.deepEqual(replay.runs,final.runs);
  assert.deepEqual(replay.balance,after);
  const restored = await control('computers/control',{});
  assert.equal(restored.attempts.length,3);
  assert.ok(restored.attempts.every(a => a.record.removed && !a.running));
  await halt();
  // A pre-upgrade backup without the later events stays isolated.
  rt.persist = prior;
  await start('wrangler.toml');
  await adopt();
  assert.deepEqual(await get('/v1/balance'),before);
  assert.equal((await get('/v1/computers')).runs.length,0);
  assert.notDeepEqual(before,after);
  console.log('T9 rollback: blocked while pending or paid bursts enabled, M5 read $0.001 and $0.15 fee receipts, M8 replay retained the later credit, the dashboard lists what M5 wrote, stale backup isolated');
} finally {
  await halt();
  fs.rmSync(dir,{recursive:true,force:true});
}
