// Wraps `fs` so that putting the copy back loses or changes ledger entries. DAMAGE names the loss.
import { Runtime } from './runtime.mjs';
const ACCT = 'acct_exact_direct_rollback', IDLE = 'acct_exact_direct_rollback_idle';
const credit = (sum) => `UPDATE entry SET monthly_available = ${sum} WHERE kind = 'credit' AND monthly_available > 0`;
const DAMAGES = {
  'idle-credit': [[IDLE, credit('monthly_available + 1')]],
  'idle-receipt': [[IDLE, "UPDATE entry SET receipt = replace(receipt, '0.000760000000', '0.000760000001') WHERE kind = 'settle'"]],
  'idle-settlement-missing': [[IDLE, "DELETE FROM entry WHERE kind = 'settle'"]],
  'idle-entries-missing': [[IDLE, 'DELETE FROM entry']],
  'credits-swapped': [[IDLE, credit('9007199254740995')], [ACCT, credit('7000000000000')]],
  'own-credit': [[ACCT, credit('monthly_available + 1')]],
};
export function damaged(fs) {
  const edits = DAMAGES[process.env.DAMAGE];
  if (!edits) return fs;
  return { ...fs, cpSync(from, to, options) {
    fs.cpSync(from, to, options);
    if (!from.endsWith('.restore-point')) return;
    for (const [account, sql] of edits) {
      let rows = 0;
      new Runtime({ persist: to }).edit((db) => {
        if (!db.prepare("SELECT 1 FROM sqlite_master WHERE name = 'account'").get()) return;
        if (db.prepare('SELECT account FROM account').get()?.account === account) rows += Number(db.prepare(sql).run().changes);
      });
      console.log(`damaged ${rows} entries of ${account}`);
      if (!rows) throw new Error('the damage changed nothing');
    }
  } };
}
