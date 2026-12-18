// Synthetic T2 and T9. All assertions go through the Worker, including a signed,
// independent view of the simulator. No control response or credential goes to Web.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { parseReceipts } from '../../../packages/contract/index.js';
import { MODEL, ZERO, fund, setPlan, state } from './cases.mjs';
import { call, chat, provision, system, user } from './runtime.mjs';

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
