import assert from 'node:assert/strict';
import { test } from 'node:test';
import { assertPendingReconciliation } from './prompt.mjs';

const expected = ['claim', 'cut'];
const row = (request, changes = {}) => ({ request, result: { applied: false, state: 'pending', ...changes } });
const reply = (json, status = 200) => ({ status, json });
const complete = [row('claim'), row('cut')];

test('rollback reconciliation accounts for both pending requests in either order', () => {
  assertPendingReconciliation(reply(complete), expected);
  assertPendingReconciliation(reply([...complete].reverse()), expected);
});

for (const [label, response] of [
  ['an empty response', reply([])],
  ['a missing request', reply([row('claim')])],
  ['a duplicate request', reply([row('claim'), row('claim')])],
  ['an unexpected request', reply([...complete, row('extra')])],
  ['a settlement', reply([row('claim'), row('cut', { applied: true, state: 'settled' })])],
  ['a result in another state', reply([row('claim'), row('cut', { state: 'released' })])],
  ['a per-request failure', reply([row('claim'), { request: 'cut', error: 422 }])],
  ['a per-request error alongside a pending result', reply([row('claim'), { ...row('cut'), error: 422 }])],
  ['a failed HTTP response', reply(complete, 503)],
]) {
  test(`rollback reconciliation rejects ${label}`, () => {
    assert.throws(() => assertPendingReconciliation(response, expected), { code: 'ERR_ASSERTION' });
  });
}
