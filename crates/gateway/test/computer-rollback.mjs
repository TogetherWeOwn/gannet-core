// Pass the wrangler.toml of the built M5 Worker. Use just one local workerd
// process group at a time. Never start the old writer with a live machine.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { guard, scan } from './guard.mjs';
import { Runtime, SYSTEM_KEY, provision, sleep, system, user } from './runtime.mjs';

const old = path.resolve(process.argv[2]);
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-computer-'));
const persist = path.join(dir,'working');
const prior = path.join(dir,'closed');
const account = 'acct_rollback';
const inventory = { accounts:[account], pots:[] };
const rt = new Runtime({ name:'rollback', config:old, persist, port:18817, vars:{ CLOCK:'controlled', SYSTEM_KEY }, logDir:dir });
const base = () => rt.base('direct');
const halt = async () => { rt.kill(); await sleep(450); };
const start = async config => { rt.config = config; await rt.start(); };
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
  const credit = { event:'grant', credit:{ source:'monthly',amount:'20.000000000000' } };
  const before = await control('ledger/credit',credit);
  await get('/v1/computers',404);
  await halt();
  fs.cpSync(persist,prior,{recursive:true});
  await start('wrangler.toml');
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
  await start('wrangler.toml');
  assert.deepEqual(await get('/v1/computers'),pending);
  await control('computers/control',{at:80});
  const final = await submit('remove',{op:'remove',source:'a'});
  const receipt = final.runs[0].receipts.at(-1);
  assert.equal(receipt.charged.total,'0.001000000000');
  assert.equal((await guard(base(),inventory)).ready,true);
  await halt();
  assert.equal(scan(persist,inventory).ready,true);
  await start(old);
  await get('/v1/computers',404);
  assert.deepEqual(await get('/v1/balance'),final.balance);
  assert.deepEqual(await control('ledger/receipt',{event:receipt.event}),receipt);
  const after = await control('ledger/credit',{event:'after',credit:{source:'wallet',amount:'1.000000000000'}});
  await halt();
  await start('wrangler.toml');
  const replay = await submit('a',create);
  assert.deepEqual(replay.runs,final.runs);
  assert.deepEqual(replay.balance,after);
  assert.equal((await control('computers/control',{})).attempts.length,1);
  await halt();
  // A pre-upgrade backup without the later events stays isolated.
  rt.persist = prior;
  await start('wrangler.toml');
  assert.deepEqual(await get('/v1/balance'),before);
  assert.equal((await get('/v1/computers')).runs.length,0);
  assert.notDeepEqual(before,after);
  console.log('T9 rollback: blocked while pending, M5 read one $0.001 receipt, M8 replay retained the later credit, stale backup isolated');
} finally {
  await halt();
  fs.rmSync(dir,{recursive:true,force:true});
}
