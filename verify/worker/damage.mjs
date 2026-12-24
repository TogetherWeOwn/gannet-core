// Damages the storage right after the case puts the restore point back, before the Worker starts.
import { DatabaseSync } from 'node:sqlite';
import path from 'node:path';
export function damaged(fs) {
  const want = process.env.DAMAGE;
  if (!want) return fs;
  return new Proxy(fs, { get(target, key) {
    if (key !== 'cpSync') return target[key];
    return (from, to, o) => {
      target.cpSync(from, to, o);
      if (!String(from).endsWith('.restore-point')) return;
      const dir = path.join(to, 'v3', 'do');
      for (const f of target.readdirSync(dir, { recursive: true }).filter((f) => f.endsWith('.sqlite'))) {
        const db = new DatabaseSync(path.join(dir, f));
        try {
          if (!db.prepare("SELECT 1 FROM sqlite_master WHERE name = 'entry'").get()) continue;
          const text = JSON.stringify(db.prepare('SELECT event_key, receipt FROM entry').all());
          const who = text.includes('idle-settled') ? 'idle' : text.includes('rb-1') ? 'own' : 'other';
          if (who !== want) continue;
          const last = db.prepare("SELECT seq FROM entry WHERE kind = 'settle' ORDER BY seq DESC LIMIT 1").get();
          if (!last) continue;
          db.prepare('UPDATE entry SET receipt = replace(receipt, \'settled\', \'settlee\') WHERE seq = ?').run(last.seq);
          console.log(`damaged ${who} account, entry ${last.seq}`);
        } finally { db.close(); }
      }
    };
  } });
}
