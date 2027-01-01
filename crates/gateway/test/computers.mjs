// Synthetic T2 and T9. All assertions go through the Worker, including a signed,
// independent view of the simulator. No control response or credential goes to Web.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { parseReceipts } from '../../../packages/contract/index.js';
import { MODEL, ZERO, fund, setPlan, state } from './cases.mjs';
import { call, chat, get, metered, provision, sleep, system, user } from './runtime.mjs';

const path = '/v1/computers';
const day = '0.080000000000';
const one = '1.000000000000';
const monthly = '20.000000000000';
const paid = { burst_enabled: true, burst_cap: one };
const create = (seconds = 3600, size = 'default', max_fee = ZERO) => ({ op: 'create', size, seconds, max_fee });
const use = (op, source, fields = {}) => ({ op, source, ...fields });
const run = (view, id) => view.runs.find(r => r.id === id);
const last = (view, id) => run(view, id).receipts.at(-1);

async function fixture(t, account, plan = {}, wallet = one) {
  await fund(t, account, 'monthly', monthly);
  if (wallet !== ZERO) await fund(t, account, 'wallet', wallet);
  await setPlan(t, account, plan);
  const control = async (data = {}, status = 200) => {
    const r = await system(t.base(), 'computers/control', account, data);
    assert.equal(r.status, status, 'control: ' + (r.json?.error ?? r.status));
    return r.json;
  };
  const submit = async (request, action, status = 200) => {
    const r = await call(t.base(), path, account, action ? { request, action } : null, action ? 'POST' : 'GET');
    assert.equal(r.status, status, request + ': ' + (r.json?.error ?? r.status));
    if (status === 200) {
      assert.equal(r.json.account, account);
      for (const row of [...r.json.runs, ...r.json.storage]) {
        assert.deepEqual(parseReceipts(JSON.stringify(row.receipts)), row.receipts);
        assert.ok(row.receipts.every(receipt => receipt.request === row.id && receipt.account === account));
      }
    }
    return r.json;
  };
  const clean = async () => {
    const audit = await control();
    const view = await submit();
    assert.ok(audit.attempts.every(a => !a.running && a.record.removed));
    assert.deepEqual([audit.snapshots, view.snapshots.length, view.active, view.blocked, view.balance.held], [0, 0, 0, false, ZERO]);
    t.check('all attempts removed, snapshots, slots, holds and disputes clear', true, account);
  };
  return { control, submit, clean };
}

export async function t2_computers(t) {
  const account = t.acct('t2_machines');
  const { control, submit, clean } = await fixture(t, account);
  await control({ at: 0 });
  const ai = { request: 'ai', item: { kind: 'model', model: MODEL }, max: '12.000000000000' };
  const held = await call(t.base(), '/v1/ledger/hold', account, ai);
  assert.equal(held.json.status, 'held');
  const settle = { request: 'ai', event: 'ai-end', usage: { tokens: { input: 126315768, output: 0, cached: 425 } } };
  const aiReceipt = (await system(t.base(), 'ledger/settle', account, settle)).json;
  assert.equal(aiReceipt.charged.total, ai.max);
  assert.equal(aiReceipt.balance.monthly, '8.000000000000');
  await submit('machine80', create(288000));
  await control({ at: 288000 });
  const first = await submit();
  assert.equal(last(first, 'machine80').charged.monthly, '8.000000000000');
  assert.equal(first.balance.monthly, ZERO);
  assert.equal(first.balance.wallet, one);
  await submit('machine2', create(7200));
  await control({ at: 295200 });
  const second = await submit('machine2', create(7200));
  assert.equal(last(second, 'machine2').charged.wallet, '0.200000000000');
  const balance = { monthly: ZERO, wallet: '0.800000000000', held: ZERO, spendable: '0.800000000000' };
  assert.deepEqual(second.balance, balance);
  assert.deepEqual((await system(t.base(), 'ledger/settle', account, settle)).json, aiReceipt);
  await submit('over', create(28801), 402);
  assert.deepEqual((await state(t, account)).balance, balance);
  assert.equal((await control()).attempts.length, 2);
  for (const id of ['machine80', 'machine2']) await submit('remove-' + id, use('remove', id));
  console.log('T2 expected and observed USD', [aiReceipt.charged.total, ...second.runs.map(r => [r.id, r.receipts.at(-1).charged.total])], balance);
  await clean();
}

// Same history pinned in gannet-web/tests/support/lost-stop.json. Replace only
// the receipt writer's wall clock with the scenario timeline before comparison.
const expected = JSON.parse(fs.readFileSync(new URL('./lost-stop.json', import.meta.url)));
function verifyLostStop(history, count) {
  assert.deepEqual(history.map((receipt, i) => ({ ...receipt, recorded_at_ms: expected[i]?.recorded_at_ms })), expected.slice(0, count));
}

export async function t9_lost_stop(t) {
  const account = 'acct_lost';
  const { control, submit, clean } = await fixture(t, account);
  await control({ at: 4 });
  const pair = await Promise.all([submit('a', create()), submit('a', create())]);
  assert.deepEqual(pair[0], pair[1]);
  await submit('a', create(3599), 409);
  await submit('overlap', create(), 429);
  await control({ at: 15, fault: { lost_stop: { delay: 25, report_after: 65 } } });
  const pending = await submit('stop', use('stop', 'a'));
  verifyLostStop(run(pending, 'a').receipts, 2);
  assert.deepEqual([pending.blocked, pending.active], [true, 1]);
  assert.equal((await system(t.base(), 'downgrade/check', account)).status, 409);
  assert.equal((await system(t.base(), 'ledger/release', account, { request: 'a', event: 'unsafe' })).status, 409);
  await t.rt.restart();
  assert.deepEqual(await submit('stop', use('stop', 'a')), pending);
  await control({ at: 21 });
  assert.equal((await submit('b', create(), 409)).error, 'reconciliation_required');
  const a = await control({ at: 43 });
  assert.equal(a.attempts.length, 1);
  assert.equal(a.attempts[0].running, false);
  assert.equal(a.attempts[0].record.stop, 40);
  assert.equal(a.attempts[0].supplier_runtime_cost, '0.000360000000');
  await submit('c', create(), 409);
  await control({ at: 80, conflicting: true });
  assert.equal((await submit()).blocked, true);
  await control({ conflicting: false });
  const final = await submit('stop', use('stop', 'a'));
  const r = run(final, 'a');
  verifyLostStop(r.receipts, 3);
  assert.equal(r.stop - r.start, a.attempts[0].record.stop - a.attempts[0].record.start);
  assert.deepEqual((await system(t.base(), 'ledger/receipt', account, { event: r.receipts[2].event })).json, r.receipts[2]);
  for (const damage of [
    h => h[2].lines[0].quantity = 11,
    h => h[2].charged.total = '0.001000000001',
    h => h.push(h[2]),
    h => h.splice(1, 1),
  ]) {
    const copy = structuredClone(r.receipts);
    damage(copy);
    assert.throws(() => verifyLostStop(copy, 3), assert.AssertionError);
  }
  await submit('delete', use('remove', 'a'));
  assert.equal((await system(t.base(), 'downgrade/check', account)).status, 200);
  await submit('b', create(36));
  await control({ at: 116 });
  await submit('delete2', use('remove', 'b'));
  console.log('T9 lost stop expected and observed', { hold: pending.balance.held, available: pending.balance.spendable, seconds: r.stop-r.start, charged: r.receipts[2].charged.total, attemptsBeforeReplacement: a.attempts.length, damagedControls: 4 });
  await clean();
}

export async function t9_starts(t) {
  const account = t.acct('starts');
  const { control, submit, clean } = await fixture(t, account);
  await control({ at: 0, fault: 'refuse' });
  const refusal = await submit('failure', create());
  assert.equal(last(refusal, 'failure').status, 'released');
  assert.equal(refusal.balance.monthly, monthly);
  assert.deepEqual(await submit('failure', create()), refusal);
  await submit('a', create(1));
  await control({ at: 1 });
  await submit('no-snap', use('snapshot', 'a', { name: 'work', max_fee: day }), 403);
  await submit('no', create(1), 429);
  await setPlan(t, account, paid);
  await submit('no-spare', create(1, 'default', one), 429);
  await control({ spare: true });
  await submit('stale', create(1), 409);
  const second = await submit('b', create(1, 'default', one));
  assert.equal(run(second, 'b').fee, '0.150000000000');
  await control({ at: 2 });
  await setPlan(t, account, { ...paid, burst_cap: '0.349999999999' });
  assert.equal((await submit('cap', create(1, 'default', one), 429)).error, 'burst_cap');
  await setPlan(t, account, paid);
  await submit('c', create(1, 'default', one));
  await control({ at: 3 });
  const third = await submit();
  assert.equal(last(third,'b').computer_fee.start, '0.150000000000');
  assert.equal(last(third,'c').charged.wallet, '0.200000000000');
  assert.equal(third.balance.wallet, '0.650000000000');
  assert.equal(third.retry_at, 60);
  await submit('fourth', create(1, 'default', one), 429);
  assert.equal((await control()).attempts.length, 4);
  for (const id of ['a','b','c']) await submit('remove-' + id, use('remove', id));
  assert.equal((await system(t.base(), 'downgrade/check', account)).status, 409);
  await setPlan(t, account, {});
  await clean();
  const short = await fixture(t, t.acct('joint'), paid, '0.249999999999');
  await short.control({ at: 0, spare: true });
  await short.submit('a', create(360000));
  await short.control({ at: 360000 });
  await short.submit('b', create(360000));
  await short.control({ at: 720000 });
  await short.submit('free', create(1));
  await short.submit('stop', use('stop','free'));
  await short.submit('short', create(3600,'default',one), 402);
  assert.equal((await short.submit()).balance.wallet,'0.249999999999');
  await short.submit('remove-b', use('remove','b'));
  await short.submit('remove-free', use('remove','free'));
  await short.clean();
  // A resumed machine is not a new start, so the next quote is still for the second one.
  const again = await fixture(t, t.acct('again'), paid);
  await again.control({ at: 0, spare: true });
  await again.submit('a', create(1));
  await again.control({ at: 1 });
  await again.submit('b', use('resume', 'a', { seconds: 1, max_fee: ZERO }));
  await again.control({ at: 2 });
  assert.equal((await again.submit()).next_fee, '0.150000000000');
}

export async function t9_shared_cap(t) {
  const account = t.acct('vm_premium');
  const { control, submit, clean } = await fixture(t, account, paid);
  const model = i => chat(t.base(),account,{request:'ai-'+i,model:MODEL,input_tokens:10,max_output_tokens:10},{
    clock:1_000_000+i,scenario:{'*':{chunks:1,usage:{input:10,output:10,cached:0}}}
  });
  // The sixth M5 call includes 475000 picodollars of premium. The next
  // machine must read the stored receipt, even after its plan is refreshed.
  for (let i=1;i<=6;i++) {
    const r = await model(i);
    const receipt = r.lines.find(l => l.type === 'receipt')?.receipt;
    assert.equal(receipt?.charged.wallet,i === 6 ? '0.000000475000' : ZERO);
  }
  await control({at:0,spare:true});
  await submit('a',create(1));
  await control({at:1});
  await setPlan(t,account,{...paid,burst_cap:'0.150000474999'});
  const second = create(1,'default',one);
  assert.equal((await submit('b',second,429)).error,'burst_cap');
  assert.equal((await control()).attempts.length,1);
  await setPlan(t,account,{...paid,burst_cap:'0.150000475000'});
  await submit('b',second);
  assert.equal((await model(7)).body?.reason,'burst_cap');
  await control({at:2});
  assert.equal((await model(8)).body?.reason,'burst_cap');
  assert.equal((await submit()).balance.wallet,'0.849999525000');
  for (const id of ['a','b']) await submit('remove-'+id,use('remove',id));
  await setPlan(t,account,{});
  await clean();
}

export async function t9_storage(t) {
  const account = t.acct('retained');
  const { control, submit, clean } = await fixture(t, account, { seat_price: '100.000000000000' });
  await control({ at: 0 });
  await submit('a', create(3600,'large'));
  await submit('b', use('fork','a',{seconds: 5,max_fee:ZERO}));
  await control({ at: 5 });
  await submit('s', use('stop','a'));
  const recovered = await submit('c', use('resume','a',{seconds:5,max_fee:ZERO}));
  assert.equal(recovered.next_fee, null);
  const proof = await control({ at: 10 });
  const [a,b,c] = proof.attempts.map(row => row.record);
  assert.notEqual(a.machine, b.machine);
  assert.equal(a.machine, c.machine);
  assert.equal(b.source, 'a');
  const included = use('snapshot','c',{name:'data',max_fee:ZERO});
  const extra = use('snapshot','c',{name:'build',max_fee:day});
  await submit('included',included);
  await submit('more',{...extra,max_fee:ZERO},409);
  const stopped = await submit('more',extra);
  assert.equal(stopped.active,0);
  assert.equal(stopped.storage[0].receipts[1].computer_fee.snapshot_day,day);
  assert.equal(stopped.balance.wallet,'0.920000000000');
  const renew = use('renew','more',{max_fee:day});
  await submit('renew',renew);
  const next = await submit('renew',renew);
  await submit('double',renew,409);
  assert.equal(next.storage.length,2);
  assert.equal(next.balance.wallet,'0.840000000000');
  await control({at:60});
  await submit('fresh',use('resume','more',{seconds:1,max_fee:ZERO}));
  await control({at:61});
  assert.equal(last(await submit(),'fresh').lines[0].quantity,1);
  await submit('discard',use('delete_snapshot','included'));
  await control({at:172810});
  await submit('late',renew,404);
  assert.equal((await submit()).balance.wallet,'0.840000000000');
  console.log('T9 stopped storage expected and observed', next.storage.map(d => d.fee), next.balance.wallet);
  await clean();
}

export async function t9_member_storage(t) {
  const account = t.acct('vm_slot');
  await provision(t.base(),account,{kind:'team',owner:'ana'});
  const { control, submit, clean } = await fixture(t, account, {seat_price:'100.000000000000'});
  const manage = async (op,fields={}) => {
    const r = await system(t.base(),op,account,{by:'ana',...fields});
    assert.equal(r.status,200,op);
    return r.json;
  };
  await manage('members/add',{user:'ben',role:'member'});
  await manage('members/jobs',{user:'ben',jobs:1});
  const { token } = await manage('keys/issue',{by:'ben',scope:'machines'});
  const act = async (request,action,status=200) => {
    const r = await user(t.base(),path,token,{request,action});
    assert.equal(r.status,status,request);
    return r.json;
  };
  await control({at:0});
  await act('a',create());
  assert.equal((await act('over',create(),429)).error,'jobs');
  await act('saved',use('snapshot','a',{name:'saved',max_fee:ZERO}));
  const extra = use('snapshot','a',{name:'extra',max_fee:day});
  await manage('caps/member',{user:'ben',cap:'0.179999999999'});
  await act('paid',extra,403);
  assert.equal((await submit()).balance.wallet,one);
  await manage('caps/member',{user:'ben',cap:'0.180000000000'});
  await act('paid',extra);
  const row = (await manage('spend')).members.find(m => m.user === 'ben');
  assert.deepEqual([row.jobs,row.running,row.spent],[1,1,'0.180000000000']);
  await control({at:36});
  await submit('end',use('stop','a'));
  await submit('remove',use('remove','a'));
  for (const id of ['saved','paid']) await submit('delete-'+id,use('delete_snapshot',id));
  const stopped = (await manage('spend')).members.find(m => m.user === 'ben');
  assert.deepEqual([stopped.running,stopped.spent],[0,'0.081000000000']);
  await clean();
}

export async function t9_isolation_loss(t) {
  const { control, submit, clean } = await fixture(t, t.acct('cutoff'), {seat_price:'100.000000000000'});
  await control({at:1});
  await submit('a', create());
  await control({at:2,fault:{lost_stop:{delay:20,report_after:50}}});
  await submit('halt',use('stop','a'));
  const cutoff = await control({at:3,isolated:false});
  assert.equal(cutoff.attempts[0].running,false);
  assert.equal(cutoff.attempts[0].record.stop,3);
  await control({at:4,isolated:true});
  await submit('b',create(),409);
  await control({at:52,fault:{lost_start:{report_after:15}}});
  assert.equal(last(await submit(),'a').lines[0].quantity,2);
  await submit('b',create());
  const isolated = await control({at:54,isolated:false});
  assert.ok(isolated.attempts.every(a => !a.running));
  assert.equal(isolated.attempts[1].record.stop,54);
  await control({at:55,isolated:true});
  assert.equal(last(await submit(),'b').status,'pending');
  await submit('c',create(),409);
  await control({at:67});
  assert.equal(last(await submit(),'b').lines[0].quantity,2);
  for (const id of ['a','b']) await submit('remove-'+id,use('remove',id));
  await clean();
}

export async function t9_isolation(t) {
  const account = t.acct('vm_team');
  const other = t.acct('vm_other');
  const setup = { kind:'team', owner:'ana', name:'Shared name' };
  const key = await provision(t.base(),account,setup);
  await provision(t.base(),other,setup);
  const plan = { seat_price:'100.000000000000' };
  const { control,submit,clean } = await fixture(t,account,plan);
  const foreign = await fixture(t,other,plan);
  await control({at:1,isolated:false});
  await submit('nothing',create(),409);
  assert.equal((await control({isolated:true})).attempts.length,0);
  await submit('mine',create());
  const issue = async (by,scope) => (await system(t.base(),'keys/issue',account,{by,scope})).json;
  const wrongMember = await user(t.base(),path,key,{expected_user:'ben',request:'wrong-member',action:create()});
  assert.equal(wrongMember.status,403);
  assert.equal((await submit()).user,'ana');
  const models = await issue('ana','models');
  assert.equal((await user(t.base(),path,models.token,null,'GET')).status,403);
  assert.equal((await user(t.base(),path,null,null,'GET')).status,401);
  assert.equal((await user(t.base(),path,key,{request:'forged',action:{...create(),account:other}})).status,400);
  const added = await system(t.base(),'members/add',account,{by:'ana',user:'ben',role:'member'});
  assert.equal(added.status,200);
  const member = await issue('ben','machines');
  const memberAction = (request,action) => user(t.base(),path,member.token,{request,action});
  assert.equal((await memberAction('stop',use('stop','mine'))).status,404);
  assert.deepEqual((await user(t.base(),path,member.token,null,'GET')).json.runs,[]);
  await foreign.submit('stop',use('stop','mine'),404);
  await foreign.submit('fork',use('fork','mine',{seconds:10,max_fee:ZERO}),404);
  const probe = (destination,bytes,status) => control({probe:{request:'mine',destination,bytes}},status);
  assert.deepEqual(await probe('fixture.invalid:443',1024,200),{size:'default',sent:1024});
  await probe('fixture.invalid:443',1,403);
  await probe('other-tenant.invalid:443',0,403);
  assert.equal((await system(t.base(),'computers/control',account,{}, { signature:'bad' })).status,401);
  const revoked = await system(t.base(),'keys/revoke',account,{by:'ana',key:member.id});
  assert.equal(revoked.status,200);
  assert.equal((await memberAction('denied',create())).status,401);
  const signed = await control({at:2,fault:{lost_start:{report_after:10}}});
  assert.equal(signed.attempts.length,1);
  const missing = await submit('lost',create());
  assert.equal(missing.blocked,true);
  assert.equal(missing.active,2);
  await submit('spare',create(),409);
  await control({at:12});
  const found = await submit();
  assert.equal(last(found,'lost').lines[0].quantity,10);
  await submit('end',use('stop','mine'));
  await control({fault:{missing_kept:{report_after:20}}});
  const pending = await submit('gone',use('resume','mine',{seconds:100,max_fee:ZERO}));
  assert.equal(pending.blocked,true);
  await submit('replace',create(),409);
  await control({at:32});
  assert.equal(last(await submit(),'gone').status,'released');
  await control({at:62});
  await submit('replace',create(10));
  await control({fault:{lost_stop:{delay:0,report_after:1}}});
  await control({at:72});
  assert.equal(last(await submit(),'replace').status,'pending');
  await control({at:73});
  assert.equal(last(await submit(),'replace').lines[0].quantity,10);
  await control({at:86500});
  assert.deepEqual((await foreign.submit()).balance,{monthly,wallet:one,held:ZERO,spendable:'21.000000000000'});
  t.check('scopes, revoked member, wrong account, guest allowlist, egress, ambiguous allocation and expiry',true);
  await clean();
  await foreign.clean();
}

// gannet-core#32: a caller names the largest reply it can read. Core answers with the whole view if that fits, and
// otherwise with the jobs that can still be stopped, so a long history never takes Stop away.
export async function t9_bounded_reply(t) {
  const account = t.acct('vm_bounded'), other = t.acct('vm_bounded_other');
  const setup = { kind: 'team', owner: 'ana', name: 'Shared name' };
  const plan = { seat_price: '2000.000000000000', members: 5, purchased: 5 };
  const keys = { ana: await provision(t.base(), account, setup) };
  await provision(t.base(), other, setup);
  const { control, submit } = await fixture(t, account, plan, '10.000000000000');
  const foreign = await fixture(t, other, plan);
  const signed = async (op, data) => {
    const r = await system(t.base(), op, account, data);
    assert.equal(r.status, 200, op + ': ' + r.text);
    return r.json;
  };
  await signed('members/add', { by: 'ana', user: 'ben', role: 'member' });
  await signed('members/jobs', { by: 'ana', user: 'ben', jobs: 9 });
  const issued = await signed('keys/issue', { by: 'ben', scope: 'machines' });
  keys.ben = issued.token;
  const ask = (who, query, body) => user(t.base(), path + query, keys[who], body ?? null, body ? 'POST' : 'GET');
  const ids = view => view.runs.map(r => r.id);
  const jobs = async (who, query, body) => {
    const r = await ask(who, query, body);
    assert.equal(r.status, 200, r.text);
    // No balance, fee quote, snapshot or storage record, and no count that the whole view keeps from this member.
    assert.deepEqual(Object.keys(r.json), ['contract', 'account', 'user', 'as_of', 'active', 'blocked', 'runs', 'next']);
    assert.deepEqual([r.json.contract, r.json.account, r.json.user], ['gannet.computers.jobs.v1', account, who]);
    return r.json;
  };

  await control({ at: 0 });
  await submit('m_ana', create());
  await submit('p_ana', create());
  for (const request of ['b_ben', 'x_ben']) assert.equal((await ask('ben', '', { request, action: create() })).status, 200);
  for (const name of ['one', 'two']) await submit(name, use('snapshot', 'm_ana', { name, max_fee: ZERO }));
  await submit('gone', create());
  await submit('end-gone', use('stop', 'gone'));

  for (const who of ['ana', 'ben']) {
    const whole = await ask(who, '');
    assert.equal(whole.json.contract, 'gannet.computers.v1');
    const size = Buffer.byteLength(whole.text);
    // The bytes stay the same with no bound, with a page and no bound, and with one that is just enough.
    for (const query of ['?after=m_ana', '?max_bytes=' + size]) assert.equal((await ask(who, query)).text, whole.text);
    const short = await jobs(who, '?max_bytes=' + (size - 1));
    // Each job is the same row as in the whole view.
    const open = whole.json.runs.filter(r => r.state === 'running');
    assert.deepEqual([short.runs, short.next, short.active, short.blocked], [open, null, whole.json.active, false]);
    assert.deepEqual(ids(short), who === 'ana' ? ['b_ben', 'm_ana', 'p_ana', 'x_ben'] : ['b_ben', 'x_ben']);
  }
  // A page starts after any ID, also one that this member can't see, and says nothing about it.
  assert.deepEqual(ids(await jobs('ana', '?max_bytes=1&after=m_ana')), ['p_ana', 'x_ben']);
  assert.deepEqual(ids(await jobs('ben', '?max_bytes=1&after=m_ana')), ['x_ben']);
  assert.deepEqual(ids(await jobs('ben', '?max_bytes=1&after=c_nobody')), ['x_ben']);

  // A bound that makes no sense is refused before the command has any effect.
  for (const query of ['?max_bytes=', '?max_bytes=-1', '?max_bytes=many', '?max_bytes=1&after=', '?max_bytes=1&after=a%20b']) {
    const refused = await ask('ana', query, { request: 'end-m', action: use('stop', 'm_ana') });
    assert.deepEqual([refused.status, refused.json.error], [400, 'invalid_request'], query);
  }
  assert.equal(run(await submit(), 'm_ana').state, 'running');

  // One Stop, its replay after a lost reply, and the same Stop from an older caller all show one settlement.
  await control({ at: 10 });
  const stop = { request: 'end-m', action: use('stop', 'm_ana') };
  const [stopped, twin] = await Promise.all([jobs('ana', '?max_bytes=1', stop), jobs('ana', '?max_bytes=1', stop)]);
  assert.deepEqual(stopped, twin);
  assert.deepEqual([ids(stopped), stopped.runs[0].state, stopped.runs[0].stop, last(stopped, 'm_ana').lines[0].quantity], [['m_ana'], 'kept', 10, 10]);
  assert.deepEqual(parseReceipts(JSON.stringify(stopped.runs[0].receipts)), stopped.runs[0].receipts);
  await t.rt.restart();
  await control({ at: 20 });
  const replay = await jobs('ana', '?max_bytes=1', stop);
  assert.deepEqual(replay.runs, stopped.runs);
  assert.deepEqual(run(await submit('end-m', stop.action), 'm_ana'), stopped.runs[0]);
  assert.deepEqual((await control()).attempts.filter(a => a.running).length, 3);
  assert.deepEqual(ids(await jobs('ana', '?max_bytes=1')), ['b_ben', 'p_ana', 'x_ben']);
  assert.equal((await ask('ana', '?max_bytes=1', { request: 'end-m', action: use('stop', 'p_ana') })).status, 409);

  // Nobody stops or reads a job outside their own view.
  const taken = { request: 'theirs', action: use('stop', 'p_ana') };
  assert.equal((await ask('ben', '?max_bytes=1', taken)).status, 404);
  const outside = await call(t.base(), path + '?max_bytes=1', other, taken);
  assert.equal(outside.status, 404);
  assert.deepEqual((await call(t.base(), path + '?max_bytes=1', other, null, 'GET')).json.runs, []);
  assert.equal((await user(t.base(), path + '?max_bytes=1', null, null, 'GET')).status, 401);
  const models = (await signed('keys/issue', { by: 'ana', scope: 'models' })).token;
  assert.equal((await user(t.base(), path + '?max_bytes=1', models, null, 'GET')).status, 403);

  // A lost stop stays listed as pending until Core has evidence for it.
  await control({ at: 30, fault: { lost_stop: { delay: 5, report_after: 20 } } });
  const lost = await jobs('ben', '?max_bytes=1', { request: 'end-b', action: use('stop', 'b_ben') });
  assert.deepEqual([lost.blocked, lost.runs[0].state, lost.runs[0].stop, last(lost, 'b_ben').status], [true, 'pending', null, 'pending']);
  assert.deepEqual((await jobs('ana', '?max_bytes=1')).runs.map(r => [r.id, r.state]), [['b_ben', 'pending'], ['p_ana', 'running'], ['x_ben', 'running']]);
  await control({ at: 51 });
  assert.deepEqual(ids(await jobs('ben', '?max_bytes=1')), ['x_ben']);

  // More jobs than one page holds. A job that starts or stops between two pages never repeats or hides another one.
  const more = Array.from({ length: 100 }, (_, i) => 'q' + String(i).padStart(3, '0'));
  for (const [i, id] of more.entries()) {
    if (i % 25 === 0) await control({ at: 120 + i * 3 });
    await submit(id, create());
  }
  const first = await jobs('ana', '?max_bytes=1');
  assert.deepEqual([ids(first), first.next], [['p_ana', ...more.slice(0, 99)], 'q098']);
  await submit('a_new', create());
  await submit('end-q098', use('stop', 'q098'));
  const second = await jobs('ana', '?max_bytes=1&after=' + first.next);
  assert.deepEqual([ids(second), second.next], [['q099', 'x_ben'], null]);

  await signed('keys/revoke', { by: 'ana', key: issued.id });
  assert.equal((await ask('ben', '?max_bytes=1')).status, 401);
  assert.equal((await ask('ben', '?max_bytes=1', { request: 'late', action: use('stop', 'x_ben') })).status, 401);
  assert.equal(run(await submit(), 'x_ben').state, 'running');
  t.check('bounded reply lists the jobs to stop, one Stop, replay, pages, scopes and unchanged whole view', true);
}

// gannet-core#32: what a page of jobs, a Stop, its replay and an alarm read doesn't depend on what else the account
// holds. test/metered.js counts the rows. This runs on the real clock, because only that sets alarms.
export const t9_bounded_work = t => metered(t, 'metered', boundedWork);

async function boundedWork(t) {
  const account = t.acct('vm_work');
  await provision(t.base(), account, { kind: 'team', owner: 'ana' });
  const { submit } = await fixture(t, account, { seat_price: '2000.000000000000', members: 100, purchased: 100 }, '100.000000000000');
  await system(t.base(), 'members/add', account, { by: 'ana', user: 'ben', role: 'member' });
  const { token } = (await system(t.base(), 'keys/issue', account, { by: 'ben', scope: 'machines' })).json;
  const ask = async (query, request, action, status = 200) => {
    const r = await user(t.base(), path + query, token, request ? { request, action } : null, request ? 'POST' : 'GET');
    assert.equal(r.status, status, r.text);
    return r.json;
  };
  // What requests used. Each command sets an alarm for a second later, which can run during any request after it.
  const used = async work => { const [{ request, ...all }, view] = await t.used(work); return [{ ...all, ...request }, view]; };
  const ids = view => view.runs.map(r => r.id);
  let stay1Start;
  const round = async n => {
    const spent = {};
    const measure = async (name, work) => { const [cost, view] = await (name === 'alarm' ? t.used : used)(work); spent[name] = cost; return view; };
    for (const id of ['stay', 'end']) {
      const created = await ask('?max_bytes=1', id + n, create());
      if (id + n === 'stay1') stay1Start = created.runs[0].start;
    }
    const mine = Array.from({ length: n }, (_, i) => 'stay' + (i + 1));
    assert.deepEqual(ids(await measure('page', () => ask('?max_bytes=1'))), ['end' + n, ...mine]);
    assert.deepEqual(ids(await measure('next page', () => ask('?max_bytes=1&after=end' + n))), mine);
    const whole = await measure('whole view', () => ask('?max_bytes=4194304'));
    assert.deepEqual([whole.contract, ids(whole).includes('end' + n)], ['gannet.computers.v1', true]);
    // A Stop reads and returns its one job, even if the whole view would fit.
    const stop = () => ask('?max_bytes=4194304', 'stop' + n, use('stop', 'end' + n));
    const stopped = await measure('stop', stop);
    assert.deepEqual([stopped.contract, ids(stopped), stopped.next, stopped.runs[0].state], ['gannet.computers.jobs.v1', ['end' + n], null, 'kept']);
    assert.deepEqual((await measure('replay', stop)).runs, stopped.runs);
    await ask('?max_bytes=1', 'short' + n, create(1));
    await measure('alarm', () => sleep(2500));
    assert.deepEqual(ids(await ask('?max_bytes=1')), mine);
    return spent;
  };
  const before = await round(1);
  const grown = 40;
  for (let i = 0; i < grown; i++) {
    await submit('live' + i, create());
    await submit('kept' + i, create());
    await submit('stop-kept' + i, use('stop', 'kept' + i));
    await submit('gone' + i, create());
    await submit('stop-gone' + i, use('stop', 'gone' + i));
    await submit('remove-gone' + i, use('remove', 'gone' + i));
    await submit('disk' + i, use('snapshot', 'live0', { name: 'disk' + i, max_fee: day }));
    await fund(t, account, 'wallet', one, 'top-up' + i);
  }
  const after = await round(2);
  console.log('T9 rows before and after unrelated growth', JSON.stringify({ before, after }));
  for (const [name, { read, loaded }] of Object.entries(after)) {
    // Ben has a few more jobs by now. The count of active jobs reads one index entry for each, up to 101. The whole
    // view also counts today's starts in three windows for its quote. The plan limits those.
    const counted = name === 'whole view' ? 11 * grown : grown;
    t.check(name + ' loads no unrelated record', loaded <= before[name].loaded + 16, { before: before[name], after: after[name] });
    t.check(name + ' reads no unrelated record', read <= before[name].read + counted + 40, { before: before[name], after: after[name] });
  }

  // The replayed Stop sets an alarm, which runs before the second whole view here.
  const crossing = wait => t.used(async () => {
    await ask('?max_bytes=4194304', 'stop2', use('stop', 'end2'));
    await sleep(wait);
    await ask('?max_bytes=4194304');
  });
  const [alone] = await crossing(0), [crossed] = await crossing(2500);
  t.check('an alarm between two requests is not counted as theirs', crossed.read > crossed.request.read && crossed.loaded > crossed.request.loaded
    && crossed.request.read <= alone.request.read && crossed.request.loaded <= alone.request.loaded, { alone, crossed });

  const owner = (query, request, action) => call(t.base(), path + query, account, action ? { request, action } : null, action ? 'POST' : 'GET');
  // The owner's history is far above this limit. Core counts that and doesn't build the first 50 kB to throw them away.
  const [least] = await used(() => owner('?max_bytes=1'));
  const [more] = await used(() => owner('?max_bytes=50000'));
  t.check('a history that is too long is counted, not loaded', more.loaded <= least.loaded + 8, { least, more });

  // More jobs end while the Worker is down than one alarm brings up to date. A pending job was saved by an older
  // Core, which stores no report time. Give the late jobs short deadlines only while the Worker is down (late000
  // at 1 s distinguishes floor from round-to-nearest; the rest at 4 s). Otherwise an expiry during setup can take
  // the one lost Stop meant for stay1.
  const late = Array.from({ length: 105 }, (_, i) => 'late' + String(i).padStart(3, '0'));
  await Promise.all(late.map(id => owner('?max_bytes=1', id, create()).then(r => assert.equal(r.status, 200, r.text))));
  assert.equal((await system(t.base(), 'computers/control', account, { fault: { lost_stop: { delay: 0, report_after: 7 } } })).status, 200);
  const lost = await ask('?max_bytes=1', 'lose-stay1', use('stop', 'stay1'));
  assert.equal(lost.runs[0].state, 'pending');
  t.rt.kill();
  await sleep(4500);
  // Compare supplier timestamps against the create and Stop responses; setup time varies on the real clock.
  const [attempt] = t.rt.persisted("SELECT v FROM gateway_meta WHERE k = 'vm1/attempt/stay1'");
  const stay = JSON.parse(attempt.v);
  assert.deepEqual([stay.start, stay.stop, stay.stop_requested], [stay1Start, lost.as_of, lost.as_of]);
  const duration = stay.stop - stay.start;
  assert.ok(duration > 0 && duration < 3600);
  t.rt.edit(db => {
    for (const [kind, end] of [['run', 'expires'], ['attempt', 'stop']]) {
      const changed = db.prepare(`UPDATE gateway_meta SET v = json_set(v, '$.${end}', json_extract(v, '$.start') + CASE WHEN k = 'vm1/${kind}/${late[0]}' THEN 1 ELSE 4 END)
        WHERE k LIKE 'vm1/${kind}/late%'`).run().changes;
      assert.equal(changed, late.length);
    }
    assert.equal(db.prepare("UPDATE gateway_meta SET v = json_remove(v, '$.report_at') WHERE k = 'vm1/run/stay1' AND v LIKE '%report_at%'").run().changes, 1);
  });
  // The alarm alone closes them, in more than one batch.
  const open = () => t.rt.persisted("SELECT k FROM gateway_meta WHERE k > 'vm1/run/' AND k < 'vm1/run0' AND (k LIKE '%/late%' OR k = 'vm1/run/stay1') AND json_extract(v, '$.state') IN ('running', 'pending')").length;
  assert.equal(open(), late.length + 1);
  await t.rt.start();
  for (let i = 0; i < 80 && open() > 0; i++) await sleep(100);
  assert.equal(open(), 0);
  const settlements = () => {
    const rows = t.rt.persisted(`SELECT h.event_key AS id, e.seq, e.kind, e.monthly_available, e.monthly_held, e.wallet_available, e.wallet_held
      FROM entry e JOIN entry h ON h.seq = e.hold_seq
      WHERE e.kind IN ('settle', 'release') AND (h.event_key LIKE 'late%' OR h.event_key = 'stay1')`);
    assert.equal(rows.length, late.length + 1);
    return new Map(rows.map(({ id, ...row }) => [id, row]));
  };
  const beforeRows = settlements();
  const view = await submit();
  assert.equal(view.blocked, false);
  const again = await submit();
  assert.deepEqual(again.balance, view.balance);
  const afterRows = settlements();
  // Default machines hold $0.10 for an hour. Floor the charge once, in picodollars.
  const hour = 100_000_000_000n;
  const usd = pico => '0.' + String(pico).padStart(12, '0');
  const funds = pico => ({ monthly: usd(pico), wallet: ZERO, total: usd(pico) });
  for (const id of [...late, 'stay1']) {
    const { state, start, stop, receipts } = run(view, id);
    const pending = id === 'stay1';
    const seconds = pending ? duration : id === late[0] ? 1 : 4;
    const charge = hour * BigInt(seconds) / 3600n;
    const { seq, ...deltas } = beforeRows.get(id);
    assert.deepEqual(deltas, { kind: 'settle', monthly_available: hour - charge, monthly_held: -hour, wallet_available: 0n, wallet_held: 0n }, id);
    assert.deepEqual(afterRows.get(id), { seq, ...deltas }, id);
    assert.deepEqual([state, stop - start], ['kept', seconds], id);
    assert.deepEqual(receipts.map(r => r.status), pending ? ['held', 'pending', 'settled'] : ['held', 'settled'], id);
    assert.deepEqual(receipts[0].held, funds(hour), id);
    if (pending) assert.deepEqual(receipts[1].disputed, funds(hour), id);
    const { lines, charged, released } = receipts.at(-1);
    assert.deepEqual(lines, [{ meter: 'machine_seconds', quantity: seconds, unit_price: usd(hour), per: 'hour', amount: usd(charge) }], id);
    assert.deepEqual(charged, funds(charge), id);
    assert.deepEqual(released, funds(hour - charge), id);
    assert.deepEqual(run(again, id).receipts, receipts, id);
  }
  t.check('alarms close every overdue job once after an outage', true);

  const change = async (rows, ...sql) => {
    // Each command sets an alarm one second later. Let that one pass, or it runs before the next request.
    await sleep(1500);
    t.rt.kill();
    await sleep(450);
    t.rt.edit(db => assert.equal(sql.reduce((sum, one) => sum + db.prepare(one).run().changes, 0), rows));
    await t.rt.start();
  };

  // A request can come before the alarm and find more ended jobs than it brings up to date, even a whole page of them.
  // It shows none of them as running, and still finds the open jobs behind them. The alarm is a week away here. A
  // pending job from an older Core doesn't keep the whole view away. Of the paid snapshots only disk39 has time left.
  const lag = Array.from({ length: 205 }, (_, i) => 'lag' + String(i).padStart(3, '0'));
  await Promise.all(lag.map(id => owner('?max_bytes=1', id, create()).then(r => assert.equal(r.status, 200, r.text))));
  // Every job takes at least 500 bytes, open or not. Core stops counting when that is more than the limit.
  // A page after a job is the same page without the count.
  const [page] = await used(() => owner('?max_bytes=120000&after=a'));
  const [counted] = await used(() => owner('?max_bytes=120000'));
  t.check('open jobs count against the limit too', counted.read <= page.read + 241 + 8, { page, counted });
  const size = Buffer.byteLength((await owner('')).text);
  assert.equal((await owner('?max_bytes=' + size)).json.contract, 'gannet.computers.v1', 'a view that just fits is not counted out');
  await ask('?max_bytes=1', 'silent', create());
  assert.equal((await system(t.base(), 'computers/control', account, { fault: { lost_stop: { delay: 0, report_after: 900 } } })).status, 200);
  await ask('?max_bytes=1', 'lose-silent', use('stop', 'silent'));
  await change(2 * lag.length + 1 + grown,
    "UPDATE gateway_meta SET v = json_set(v, '$.paid', json('true'), '$.expires', IIF(k LIKE '%/disk39', 4000000000, 1)) WHERE k LIKE 'vm1/snapshot/disk%'",
    "UPDATE gateway_meta SET v = json_set(v, '$.expires', json_extract(v, '$.start') + 1) WHERE k LIKE 'vm1/run/lag%'",
    "UPDATE gateway_meta SET v = json_set(v, '$.stop', json_extract(v, '$.start') + 1) WHERE k LIKE 'vm1/attempt/lag%'",
    "UPDATE gateway_meta SET v = json_remove(v, '$.report_at') WHERE k = 'vm1/run/silent' AND v LIKE '%report_at%'");
  const first = (await owner('?max_bytes=4194304')).json;
  const running = Array.from({ length: grown }, (_, i) => 'live' + i).sort();
  assert.deepEqual([first.contract, ids(first), first.next], ['gannet.computers.jobs.v1', [...running, 'silent', 'stay2'], null]);
  let second;
  for (let i = 0; i < 5 && second?.contract !== 'gannet.computers.v1'; i++) second = (await owner('?max_bytes=4194304')).json;
  assert.deepEqual([second.contract, second.blocked, run(second, 'silent').state], ['gannet.computers.v1', true, 'pending']);
  assert.deepEqual(second.snapshots.map(s => s.id), ['disk39']);
  for (const id of lag) {
    const { state, receipts } = run(second, id);
    assert.deepEqual([state, receipts.map(r => r.status), receipts.at(-1).lines[0].quantity], ['kept', ['held', 'settled'], 1], id);
  }
  t.check('a request that finds too many ended jobs shows only the open ones', true);

  // A supplier record without a job stops every start and the whole inventory. A Stop needs only its own job.
  await change(3, 'UPDATE tenure SET open = 1', "INSERT INTO gateway_meta SELECT 'vm1/attempt/ghost', v FROM gateway_meta WHERE k = 'vm1/attempt/live0'",
    'UPDATE tenure SET open = 0');
  for (const refused of [await owner(''), await owner('?max_bytes=1', 'more', create())]) {
    assert.deepEqual([refused.status, refused.json.error], [503, 'computer_evidence_missing']);
  }
  assert.equal((await owner('?max_bytes=1', 'stop-live3', use('stop', 'live3'))).json.runs[0].state, 'kept');

  // A damaged record stops whatever uses it, and every command that can spend. It doesn't take away another Stop.
  await change(3, "DELETE FROM gateway_meta WHERE k = 'vm1/attempt/ghost'",
    "UPDATE gateway_meta SET v = json_set(v, '$.tenant', 'acct_other') WHERE k IN ('vm1/attempt/kept1', 'vm1/attempt/live1')");
  for (const refused of [await owner('?max_bytes=1'), await owner(''), await owner('?max_bytes=1', 'stop-live1', use('stop', 'live1')), await owner('?max_bytes=1', 'more', create())]) {
    assert.deepEqual([refused.status, refused.json.error], [503, 'computer_evidence_missing']);
  }
  await ask('?max_bytes=1', 'more', create(), 503);
  assert.deepEqual(ids(await ask('?max_bytes=1')), ['silent', 'stay2']);
  assert.equal((await ask('?max_bytes=1', 'stop-stay2', use('stop', 'stay2'))).runs[0].state, 'kept');
  assert.equal((await owner('?max_bytes=1', 'stop-live2', use('stop', 'live2'))).json.runs[0].state, 'kept');
  // Neither the refused start nor the refused Stop left a trace in the ledger.
  assert.deepEqual(t.rt.persisted("SELECT event_key FROM entry WHERE event_key = 'more' OR hold_seq = (SELECT seq FROM entry WHERE event_key = 'live1')"), []);
  assert.equal(t.rt.persisted("SELECT 1 FROM entry WHERE hold_seq = (SELECT seq FROM entry WHERE event_key = 'live2')").length, 1);
  t.check('a damaged record stops only its own reads and Stop, and every start', true);
}

// Moves the accounts' own clocks while the Worker is down. Whatever ended by then is overdue when it starts again.
async function later(t, ...moves) {
  // Each command sets an alarm one second later. Let that one pass, or it runs before the next request.
  await sleep(1500);
  t.rt.kill();
  await sleep(300);
  let moved = 0;
  t.rt.edit(db => {
    const move = db.prepare(`UPDATE gateway_meta SET v = json_set(v, '$.at', CAST(? AS INTEGER), '$.fault', json(?))
      WHERE k = 'vm1/control' AND (SELECT account FROM access_account) = ?`);
    for (const [account, at, fault = 'none'] of moves) moved += move.run(at, JSON.stringify(fault), account).changes;
  });
  assert.equal(moved, moves.length);
  await t.rt.start();
}

// Each job that this account's ledger settled, once for each settlement.
const settled = (t, account) => t.rt.persisted(`SELECT h.event_key AS id FROM entry e JOIN entry h ON h.seq = e.hold_seq
  WHERE e.kind = 'settle' AND (SELECT account FROM access_account) = ? ORDER BY id`, account).map(r => r.id);
const facts = row => [row.state, row.start, row.stop, row.receipts.map(r => r.status), row.receipts.at(-1).lines?.[0].quantity];

// gannet-core#32: a request brings overdue jobs of the whole account up to date. Its reply still holds only what this
// member can see now, also when it repeats a Stop from the time when they were an owner.
export async function t9_current_role(t) {
  const account = t.acct('vm_role');
  await provision(t.base(), account, { kind: 'team', owner: 'ana' });
  const { control, submit } = await fixture(t, account, { seat_price: '2000.000000000000', members: 5, purchased: 5 });
  const signed = async (op, data) => {
    const r = await system(t.base(), op, account, data);
    assert.equal(r.status, 200, op + ': ' + r.text);
    return r.json;
  };
  const role = role => signed('members/add', { by: 'ana', user: 'ben', role });
  await role('owner');
  const { token } = await signed('keys/issue', { by: 'ben', scope: 'machines' });
  const ask = (query, request, action) => user(t.base(), path + query, token, request ? { request, action } : null, request ? 'POST' : 'GET');
  const theirs = ['ana_lost', 'ana_kept', 'ana_runs', 'ana_gone'];
  // What Ben gets as a member: their own job, and not even the name of another one.
  const own = async (query, request, action) => {
    const r = await ask(query, request, action);
    assert.equal(r.status, 200, r.text);
    for (const id of theirs) assert.ok(!r.text.includes(id), `${query} ${request ?? 'read'} shows ${id}`);
    return r.json;
  };
  const kept = use('stop', 'ana_kept'), lost = use('stop', 'ana_lost'), gone = use('remove', 'ana_gone');

  await control({ at: 0 });
  for (const id of theirs) await submit(id, create());
  assert.equal((await ask('?max_bytes=1', 'ben_own', create(30))).status, 200);
  await control({ at: 10 });
  assert.equal((await ask('?max_bytes=1', 'end_kept', kept)).json.runs[0].state, 'kept');
  assert.equal((await ask('?max_bytes=1', 'end_gone', use('stop', 'ana_gone'))).json.runs[0].state, 'kept');
  assert.equal(run((await ask('', 'drop_gone', gone)).json, 'ana_gone').state, 'removed');
  await control({ at: 20, fault: { lost_stop: { delay: 5, report_after: 20 } } });
  assert.equal((await ask('?max_bytes=1', 'end_lost', lost)).json.runs[0].state, 'pending');
  await role('member');
  assert.deepEqual((await own('?max_bytes=1', 'end_lost', lost)).runs, []);

  // The supplier's report on Ana's job is due, and so is the end of Ben's.
  await later(t, [account, 40]);
  assert.deepEqual((await own('?max_bytes=1', 'end_lost', lost)).runs, []);
  for (const query of ['', '?max_bytes=4194304']) {
    for (const view of [await own(query), await own(query, 'ben_own', create(30)), await own(query, 'drop_gone', gone)]) {
      assert.deepEqual(view.runs.map(r => [r.id, ...facts(r)]), [['ben_own', 'kept', 0, 30, ['held', 'settled'], 30]]);
    }
  }
  assert.deepEqual(facts(run(await submit(), 'ana_lost')), ['kept', 0, 25, ['held', 'pending', 'settled'], 25]);

  // A day later the machine of the other job goes, and the third job has ended.
  await later(t, [account, 10 + 86400]);
  assert.deepEqual((await own('?max_bytes=1', 'end_kept', kept)).runs, []);
  assert.deepEqual((await own('?max_bytes=1')).runs, []);
  for (const query of ['', '?max_bytes=1']) for (const id of theirs) assert.equal((await ask(query, 'again_' + id, use('stop', id))).status, 404);
  const view = await submit();
  assert.deepEqual(facts(run(view, 'ana_kept')), ['removed', 0, 10, ['held', 'settled'], 10]);
  assert.deepEqual(facts(run(view, 'ana_runs')), ['kept', 0, 3600, ['held', 'settled'], 3600]);
  assert.deepEqual(settled(t, account), [...theirs, 'ben_own'].sort());

  // The Stop belongs to Ben, so not even an owner can repeat it. An owner again, Ben gets the same receipts as Ana.
  assert.equal((await call(t.base(), path + '?max_bytes=1', account, { request: 'end_lost', action: lost })).status, 409);
  await role('owner');
  assert.deepEqual((await ask('?max_bytes=1', 'end_lost', lost)).json.runs, [run(view, 'ana_lost')]);
  await signed('members/remove', { by: 'ana', user: 'ben' });
  for (const args of [[''], ['?max_bytes=1'], ['?max_bytes=1', 'end_lost', lost]]) assert.equal((await ask(...args)).status, 401);
  t.check('a former owner gets no job or receipt of another member, also when it settles in the same request', true);
}

// gannet-core#32: one request or alarm brings at most 100 overdue jobs up to date, however many there are. The rest
// settle later, once each. Until then no reply shows them as running, and every running job can be found and stopped.
export const t9_overdue_limit = t => metered(t, 'overdue', overdueLimit);

async function overdueLimit(t) {
  const DAY = 86400, whole = '?max_bytes=4194304';
  const names = (prefix, n) => Array.from({ length: n }, (_, i) => prefix + String(i).padStart(3, '0'));
  const ids = view => view.runs.map(r => r.id);
  // Starts these jobs, given as their seconds and IDs, 10 at a time. All accounts open together, so a slow machine
  // has at most 100 starts to answer at once.
  const open = async (name, jobs, at = 0) => {
    const account = t.acct(name);
    await provision(t.base(), account, { kind: 'team', owner: 'ana' });
    const { control } = await fixture(t, account, { seat_price: '2000.000000000000', members: 500, purchased: 500 }, '1000.000000000000');
    const ask = async (query, request, action, status = 200) => {
      const r = await call(t.base(), path + query, account, request ? { request, action } : null, request ? 'POST' : 'GET');
      assert.equal(r.status, status, `${request ?? 'read'}: ${r.text}`);
      return r.json;
    };
    await system(t.base(), 'members/add', account, { by: 'ana', user: 'ben', role: 'member' });
    const { token } = (await system(t.base(), 'keys/issue', account, { by: 'ben', scope: 'machines' })).json;
    const ben = async (request) => {
      const r = await user(t.base(), path + '?max_bytes=1', token, request ? { request, action: create(4000) } : null, request ? 'POST' : 'GET');
      assert.equal(r.status, 200, r.text);
      return r.json;
    };
    if (at !== null) await control({ at });
    for (const [seconds, list] of jobs) {
      for (let i = 0; i < list.length; i += 10) await Promise.all(list.slice(i, i + 10).map(id => ask('?max_bytes=1', id, create(seconds))));
    }
    return { account, control, ask, ben };
  };
  // What one request saved, in one transaction, whether it kept the jobs or not. A Stop changes its own job too. An
  // alarm that ran meanwhile is counted apart, and saved 100 at most.
  const measured = async (work, most = 100) => {
    const [cost, view] = await t.used(work), [saved = 0, ...more] = [...cost.jobs, ...cost.undone];
    assert.ok(more.length === 0 && saved <= most && cost.alarms.every(([, n]) => n <= 100), 'one request saved jobs ' + JSON.stringify(cost));
    return [{ ...cost, saved }, view];
  };
  // Each command sets an alarm one second later on the real clock. Under the controlled clock that alarm brings up to
  // 100 overdue jobs up to date and sets no other. Waits until it has run, so that it runs between the same two
  // commands however slow the machine is.
  const idle = async (...accounts) => {
    for (const account of accounts) {
      for (let polls = 0; (await get(`${t.base()}/meter/idle?account=${account}`)).text !== 'true'; polls++) {
        assert.ok(polls < 1200, account + ' keeps an alarm');
        await sleep(50);
      }
    }
  };
  // What a request or an alarm has yet to bring up to date at the account's own time, as Core finds them: each job
  // that ended, each Stop and report that waits, and each kept machine that has to go.
  const behind = account => t.rt.persisted(`SELECT r.k FROM gateway_meta r JOIN gateway_meta c ON c.k = 'vm1/control'
    WHERE r.k > 'vm1/run/' AND r.k < 'vm1/run0' AND (SELECT account FROM access_account) = ? AND CASE json_extract(r.v, '$.state')
      WHEN 'running' THEN COALESCE(json_extract(r.v, '$.report_at'), json_extract(r.v, '$.expires'))
      WHEN 'pending' THEN COALESCE(json_extract(r.v, '$.report_at'), 0) WHEN 'kept' THEN json_extract(r.v, '$.stop') + 86400
    END <= json_extract(c.v, '$.at')`, account).length;
  // One command and the alarm that it set: how many jobs were behind before, the jobs that the request saved and kept,
  // those that it saved and undid, and those that its alarm saved.
  const command = async (account, work, most) => {
    const before = behind(account);
    const [cost, view] = await measured(async () => { const view = await work(); await idle(account); return view; }, most);
    return [[before, cost.jobs, cost.undone, cost.alarms.filter(([a]) => a === account).map(([, n]) => n)], view];
  };
  const finish = async (ask) => {
    for (let reads = 1; ; reads++) {
      const [{ saved }, view] = await measured(() => ask(whole));
      if (view.contract === 'gannet.computers.v1') return [reads, view];
      assert.ok(saved === 100 && reads < 10, `read ${reads} saved ${saved}`);
    }
  };

  // Each account has enough overdue jobs for what its requests and their alarms bring up to date before its checks.
  const few = names('a', 105), five = names('b', 5), some = names('a', 205), many = names('a', 305), ahead = names('a', 405);
  const most = names('a', 705), long = 100_000;
  const mixed = names('j', 408), live = mixed.filter((_, i) => i % 4 === 3), over = mixed.filter(id => !live.includes(id));
  const [small, large, pages, stops, writes, tied, conflict, lost, union, alarms] = await Promise.all([
    open('vm_overdue_105', [[100, few], [long, ['live']]]),
    open('vm_overdue_305', [[100, many], [long, ['live']]]),
    open('vm_overdue_pages', [[100, over], [long, live]]),
    open('vm_overdue_stop', [[100, most], [5003, ['next']], [long, ['stay', 'stop_1', 'stop_2']]]),
    open('vm_overdue_writes', [[100, ahead], [long, ['stay']]]),
    open('vm_overdue_tied', [[100, few.slice(5)], [5000, ['tie']], [long, ['stop_1']]]),
    open('vm_overdue_conflict', [[100, some], [long, ['stop_1']]]),
    open('vm_overdue_lost', [[100, some], [long, ['stop_1']]]),
    open('vm_overdue_union', [[100, some], [DAY + 50, five]]),
    open('vm_overdue_alarms', [[3600, some]], null),
  ]);
  const timed = [small, large, pages, stops, writes, tied, conflict, lost, union];
  // No alarm is left to run when the Worker starts again with the accounts' clocks moved.
  const moved = async (...moves) => {
    await idle(...timed.map(({ account }) => account));
    await later(t, ...moves);
  };
  for (const { control } of [lost, union]) await control({ at: 100 });
  await pages.ben('ben_ended');
  await moved([small.account, 5000], [large.account, 5000], [pages.account, 5000], [stops.account, 5000], [writes.account, 5000],
    [tied.account, 5000], [conflict.account, 5000], [lost.account, DAY + 100, { lost_stop: { delay: 5, report_after: 20 } }],
    [union.account, DAY + 100]);
  // What each account has to bring up to date before any request. A kept machine has to go a day after its job ended.
  assert.deepEqual(timed.map(({ account }) => behind(account)), [105, 305, over.length + 1, 705, 405, 101, 205, 205, 210]);

  // A growing backlog in front of one running job.
  const costs = {};
  for (const [{ account, ask }, ended] of [[small, few], [large, many]]) {
    const [cost, page] = await measured(() => ask(whole));
    assert.deepEqual([page.contract, ids(page), page.next, cost.saved], ['gannet.computers.jobs.v1', ['live'], null, 100]);
    costs[ended.length] = cost;
    const [next, same] = await measured(() => ask('?max_bytes=1&after=a'));
    assert.deepEqual([ids(same), same.next, next.saved], [['live'], null, Math.min(ended.length - 100, 100)]);
    const [, view] = await finish(ask);
    assert.deepEqual(ids(view), [...ended, 'live']);
    for (const id of ended) assert.deepEqual(facts(run(view, id)), ['kept', 0, 100, ['held', 'settled'], 100], id);
    assert.deepEqual(settled(t, account), ended);
  }
  console.log('T9 first page behind overdue jobs', JSON.stringify(costs));
  t.check('a page loads no more for a longer backlog', costs[305].loaded === costs[105].loaded, costs);
  // The page passes each job that has to wait in the index, once. The count of active jobs reads up to 101 more.
  t.check('a page reads one index row for each job that waits', costs[305].read <= costs[105].read + 200 + 101 + 8, costs);

  // Overdue jobs between running ones. The pages list every running job once, in order.
  {
    const { ask, ben } = pages;
    const [, one] = await measured(() => ask('?max_bytes=1'));
    assert.deepEqual([ids(one), one.next, one.active], [live.slice(0, 100), live[99], 101]);
    const [, two] = await measured(() => ask('?max_bytes=1&after=' + one.next));
    assert.deepEqual([ids(two), two.next], [live.slice(100), null]);
    // A member's only job ended last and still waits.
    assert.deepEqual(ids((await measured(() => ben()))[1]), []);
    const [reads, view] = await finish(ask);
    assert.deepEqual([reads, ids(view), view.active], [1, ['ben_ended', ...mixed], live.length]);
    t.check('pages between overdue jobs list every running job once', true);
  }

  // A Stop behind the backlog works at once. Its receipts follow those of the jobs that ended before it, and until
  // then no page offers the stopped job again. Each line below is one command and the alarm that it set.
  const stop = ({ ask }, id) => () => ask(whole, 'end_' + id, use('stop', id));
  const rows = view => view.runs.map(r => [r.id, ...facts(r)]);
  const waits = [['stop_1', 'running', 0, 5000, ['held'], undefined]];
  {
    const { account, ask } = stops;
    const [first, stopped] = await command(account, stop(stops, 'stop_1'), 101);
    assert.deepEqual([first, stopped.contract, stopped.next, rows(stopped)], [[705, [101], [], [100]], 'gannet.computers.jobs.v1', null, waits]);
    const [read, page] = await command(account, () => ask('?max_bytes=1'));
    assert.deepEqual([read, ids(page)], [[506, [100], [], []], ['next', 'stay', 'stop_2']]);
    const [replay, same] = await command(account, stop(stops, 'stop_1'));
    assert.deepEqual([replay, rows(same)], [[406, [100], [], [100]], waits]);
    // The machine can't be stopped twice, and a job whose time is over needs no Stop. A refused command undoes what it
    // brought up to date. The last 5 overdue jobs started last, so a704 is not among the 100 that this one takes.
    for (const [id, before] of [['stop_1', 206], [most.at(-1), 106]]) {
      const [again, refused] = await command(account, () => ask('?max_bytes=1', 'again', use('stop', id), 409));
      assert.deepEqual([again, refused.error], [[before, [], [100], [100]], 'not_running']);
    }
  }
  // Nothing that spends or deletes goes ahead of the overdue jobs while more are overdue than one request brings up to
  // date. Once 100 or fewer are left, a write first brings them up to date and then goes ahead.
  {
    const { account, ask } = writes;
    for (const [i, action] of [create(), use('fork', 'stay', { seconds: 60, max_fee: ZERO }), use('snapshot', 'stay', { name: 'disk', max_fee: day }), use('remove', ahead[0])].entries()) {
      const [write, refused] = await command(account, () => ask('?max_bytes=1', 'new', action, 409));
      assert.deepEqual([write, refused.error], [[405 - 100 * i, [], [100], [100]], 'reconciliation_required']);
    }
    const [write, view] = await command(account, () => ask(whole, 'new', create()));
    assert.deepEqual([write, run(view, 'new').state], [[5, [6], [], []], 'running']);
    for (const id of ahead) assert.deepEqual(facts(run(view, id)), ['kept', 0, 100, ['held', 'settled'], 100], id);
    assert.deepEqual(settled(t, account), ahead);
    t.check('writes wait until one request can bring the overdue jobs up to date', true);
  }
  // A job that ended in the same second still comes first, even if it is the only one that waits.
  {
    const [first, stopped] = await command(tied.account, stop(tied, 'stop_1'), 101);
    assert.deepEqual([first, rows(stopped)], [[101, [101], [], [2]], waits]);
    const view = await tied.ask(whole);
    assert.deepEqual([facts(run(view, 'tie')), facts(run(view, 'stop_1'))], [5000, 5000].map(end => ['kept', 0, end, ['held', 'settled'], end]));
    assert.ok(last(view, 'tie').sequence < last(view, 'stop_1').sequence);
  }
  // Then the inventory falls into conflict. The end of a job that has not settled isn't confirmed any more.
  {
    const [first, stopped] = await command(conflict.account, stop(conflict, 'stop_1'), 101);
    assert.deepEqual([first, rows(stopped)], [[205, [101], [], [100]], waits]);
    await conflict.control({ conflicting: true });
    const [doubt, unsure] = await command(conflict.account, stop(conflict, 'stop_1'));
    assert.deepEqual([doubt, rows(unsure)], [[6, [], [], []], [['stop_1', 'pending', 0, null, ['held', 'pending'], undefined]]]);
    await conflict.control({ conflicting: false });
    const [sure, kept] = await command(conflict.account, stop(conflict, 'stop_1'));
    assert.deepEqual([sure, rows(kept)], [[0, [], [], []], [['stop_1', 'kept', 0, 5000, ['held', 'pending', 'settled'], 5000]]]);
  }
  // Kept machines that have to go settled long ago, so a Stop doesn't wait for them. Here its answer gets lost.
  {
    const [first, pending] = await command(lost.account, stop(lost, 'stop_1'), 101);
    assert.deepEqual([first, pending.blocked, rows(pending)], [[205, [101], [], [100]], true, [['stop_1', 'pending', 0, null, ['held', 'pending'], undefined]]]);
  }

  // The first Stop still waits when the clock moves on.
  await moved([stops.account, 5004], [lost.account, DAY + 120]);
  {
    const { account, ask } = stops, machines = "SELECT v FROM gateway_meta WHERE k = 'vm1/attempt/stop_1' AND (SELECT account FROM access_account) = ?";
    assert.ok(!settled(t, account).includes('stop_1'));
    assert.equal(JSON.parse(t.rt.persisted(machines, account)[0].v).stop, 5000);
    // Little enough is overdue now, so a Stop settles in its own request, after the 5 jobs, the first Stop and next.
    const [second, stopped] = await command(account, stop(stops, 'stop_2'));
    assert.deepEqual([second, rows(stopped)], [[7, [8], [], []], [['stop_2', 'kept', 0, 5004, ['held', 'settled'], 5004]]]);
    const [replay, first] = await command(account, stop(stops, 'stop_1'));
    assert.deepEqual([replay, rows(first)], [[0, [], [], []], [['stop_1', 'kept', 0, 5000, ['held', 'settled'], 5000]]]);
    const view = await ask(whole);
    // Every job settled once, in the order in which they ended, and each for the time that it ran.
    const order = view.runs.filter(r => r.stop !== null).sort((a, b) => last(view, a.id).sequence - last(view, b.id).sequence);
    assert.deepEqual([order.slice(0, -3).map(r => r.id).sort(), order.slice(-3).map(r => r.id)], [most, ['stop_1', 'next', 'stop_2']]);
    for (const id of most) assert.deepEqual(facts(run(view, id)), ['kept', 0, 100, ['held', 'settled'], 100], id);
    assert.deepEqual(facts(run(view, 'next')), ['kept', 0, 5003, ['held', 'settled'], 5003]);
    assert.deepEqual(settled(t, account), [...most, 'next', 'stop_1', 'stop_2']);
    const [write, started] = await command(account, () => ask(whole, 'new', create()));
    assert.deepEqual([write, run(started, 'new').state], [[0, [1], [], []], 'running']);
    t.check('a Stop behind overdue jobs works at once and settles after them', true);
  }
  {
    const { account, ask } = lost;
    const [replay, answered] = await command(account, stop(lost, 'stop_1'));
    assert.deepEqual([replay, answered.blocked, rows(answered)], [[6, [6], [], []], false, [['stop_1', 'kept', 0, DAY + 105, ['held', 'pending', 'settled'], DAY + 105]]]);
    const [, view] = await finish(ask);
    assert.ok(some.every(id => run(view, id).state === 'removed'));
    assert.deepEqual(settled(t, account), [...some, 'stop_1']);
    t.check('a Stop waits for no kept machine that has to go', true);
  }
  // Ended jobs and machines that have to go are due together. Each request takes 100 of them in all.
  {
    const { account, ask } = union;
    const [, view] = await finish(ask);
    assert.ok(some.every(id => run(view, id).state === 'removed'));
    for (const id of five) assert.deepEqual(facts(run(view, id)), ['kept', 0, DAY + 50, ['held', 'settled'], DAY + 50], id);
    assert.deepEqual(settled(t, account), [...some, ...five]);
    t.check('ended jobs and machines that have to go share one limit', true);
  }

  // Alarms alone, on the real clock. The last command sets the first alarm, and no request helps.
  {
    const { account, ask } = alarms;
    await ask('?max_bytes=1', 'alive', create());
    t.rt.kill();
    await sleep(300);
    let changed = 0;
    t.rt.edit(db => {
      if (db.prepare('SELECT account FROM access_account').get()?.account !== account) return;
      for (const [kind, end] of [['run', 'expires'], ['attempt', 'stop']]) {
        changed += db.prepare(`UPDATE gateway_meta SET v = json_set(v, '$.${end}', json_extract(v, '$.start') + 1) WHERE k LIKE 'vm1/${kind}/a%' AND k NOT LIKE '%/alive'`).run().changes;
      }
    });
    assert.equal(changed, 2 * some.length);
    await sleep(1000);
    await t.rt.start();
    for (let i = 0; i < 100 && settled(t, account).length < some.length; i++) await sleep(100);
    const { jobs, undone, alarms: ran } = JSON.parse((await get(t.base() + '/meter')).text);
    assert.deepEqual([jobs, undone, ran], [[], [], [[account, 100], [account, 100], [account, 5]]]);
    const [reads, view] = await finish(ask);
    assert.deepEqual([reads, view.active], [1, 1]);
    for (const id of some) {
      const { state, start, stop, receipts } = run(view, id);
      assert.deepEqual([state, stop - start, receipts.map(r => r.status), receipts.at(-1).lines[0].quantity], ['kept', 1, ['held', 'settled'], 1], id);
    }
    assert.deepEqual(settled(t, account), some);
    t.check('alarms settle a backlog in batches of 100 without a request', true);
  }
}
