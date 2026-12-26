#!/usr/bin/env node
// Checks the order of the ledger's steps with TLC. See SKILL.md.
//   node .claude/skills/verify-ledger-order/check.mjs              the covered code, the model, and each broken variant
//   node .claude/skills/verify-ledger-order/check.mjs --confirm    records that the model describes the code as it is now
//   node .claude/skills/verify-ledger-order/check.mjs --code-only  compares only the covered code, and says nothing about the model
//   node .claude/skills/verify-ledger-order/check.mjs --stale-ok   only warns when covered code changed, for CI
import { execFile } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const HERE = import.meta.dirname;
const REPO = path.resolve(HERE, '../../..');
const COVERED = path.join(HERE, 'covered.json');
const TLC = { url: 'https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar', sha256: '936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88' };

const SAFETY = ['MoneyIsConserved', 'NeverOverspent', 'OneResolution', 'ChargedForWork', 'ReleasedMeansNoWork', 'RowsAgree', 'AnswerNeverChanges', 'StoppedStartsNothing'];
/// These two speak about steps. The others hold in each state.
const STEPS = ['StoppedStartsNothing', 'NothingIsStranded'];
/// Each mistake, and the one property that must fail with it.
const BREAKS = {
  'the unused part is lost': 'MoneyIsConserved',
  'a hold ignores the balance': 'NeverOverspent',
  'a late worker settles again': 'OneResolution',
  'a live lease ignores row state': 'OneResolution',
  'a second reconciliation applies again': 'OneResolution',
  'unknown usage is charged in full': 'ChargedForWork',
  'an attempt is recorded after the call': 'ReleasedMeansNoWork',
  'a lost lease returns the money': 'ReleasedMeansNoWork',
  'no record counts as not started': 'ReleasedMeansNoWork',
  'a sent attempt counts as unsent': 'ReleasedMeansNoWork',
  'a settlement is two writes': 'RowsAgree',
  'abandon overwrites a settled row': 'RowsAgree',
  'a denial is forgotten': 'AnswerNeverChanges',
  'a repeat claims an older denial': 'AnswerNeverChanges',
  'there is no alarm': 'NothingIsStranded',
  'a stop comes before the first answer': 'AnswerNeverChanges',
  'a stop refuses nothing': 'StoppedStartsNothing',
  'a stop lets a denial in': 'StoppedStartsNothing',
  'a stop refuses every entry': 'NothingIsStranded',
};

const sha256 = (data) => crypto.createHash('sha256').update(data).digest('hex');

/// The text of a function or a match arm, from the line that begins with `start` to its closing brace. rustfmt sets the indent.
function code(file, start) {
  const lines = fs.readFileSync(path.join(REPO, file), 'utf8').split('\n');
  const from = lines.findIndex((l) => l.startsWith(start));
  if (from < 0) return null;
  const indent = /^ */.exec(lines[from])[0];
  const length = lines.slice(from).findIndex((l) => l === `${indent}}`);
  return lines.slice(from, from + length + 1).join('\n');
}

function changed({ code: covered }) {
  return Object.entries(covered).flatMap(([file, parts]) => Object.entries(parts).filter(([start, hash]) => sha256(code(file, start) ?? '') !== hash).map(([start]) => `${file}: ${start.trim()}`));
}

async function jar() {
  const file = path.join(process.env.XDG_CACHE_HOME ?? path.join(os.homedir(), '.cache'), `tla2tools-${TLC.sha256.slice(0, 12)}.jar`);
  if (!fs.existsSync(file)) {
    const data = Buffer.from(await (await fetch(TLC.url)).arrayBuffer());
    if (sha256(data) !== TLC.sha256) throw new Error('tla2tools.jar is not the pinned file');
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, data);
  }
  if (sha256(fs.readFileSync(file)) !== TLC.sha256) throw new Error(`${file} is not the pinned file`);
  return file;
}

/// Runs TLC in a scratch folder. `violated` names the property that failed.
async function tlc(jar, { mistake = 'none', requests, properties }) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ledger-tlc-'));
  try {
    fs.copyFileSync(path.join(HERE, 'Ledger.tla'), path.join(dir, 'Ledger.tla'));
    const line = (p) => `${STEPS.includes(p) ? 'PROPERTY' : 'INVARIANT'} ${p}`;
    fs.writeFileSync(path.join(dir, 'Ledger.cfg'), ['SPECIFICATION Spec', 'CONSTANTS', `  Requests = {${requests}}`, '  Credit = 3', '  Prices = {1, 2}', `  Break = "${mistake}"`, 'CHECK_DEADLOCK FALSE', ...properties.map(line), ''].join('\n'));
    const { stdout, status } = await new Promise((resolve) => {
      execFile('java', ['-XX:+UseParallelGC', '-Xmx2g', `-Djava.io.tmpdir=${dir}`, '-cp', jar, 'tlc2.TLC', '-workers', 'auto', '-config', 'Ledger.cfg', 'Ledger.tla'], { cwd: dir, maxBuffer: 1 << 28 }, (error, stdout) => resolve({ stdout: error?.code === 'ENOENT' ? 'java 11 or later is not on PATH' : stdout, status: error ? error.code : 0 }));
    });
    const violated = /(?:Invariant|Action property) (\w+) is violated/.exec(stdout)?.[1] ?? (stdout.includes('Temporal properties were violated') ? 'NothingIsStranded' : null);
    const states = /([\d,]+) distinct states found, 0 states left/.exec(stdout)?.[1];
    if (!violated && (status !== 0 || !states)) throw new Error(stdout.slice(-3000));
    return { violated, states, steps: [...stdout.matchAll(/^State \d+: <(\w+)/gm)].map((m) => m[1]) };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

const record = JSON.parse(fs.readFileSync(COVERED, 'utf8'));
if (process.argv.includes('--confirm')) {
  for (const [file, parts] of Object.entries(record.code)) {
    for (const start of Object.keys(parts)) {
      const text = code(file, start);
      if (text === null) throw new Error(`${file} has no ${start}. Correct covered.json and the table in SKILL.md.`);
      parts[start] = sha256(text);
    }
  }
  fs.writeFileSync(COVERED, `${JSON.stringify(record, null, 2)}\n`);
  console.log('recorded the covered code. Commit covered.json.');
  process.exit(0);
}

let failed = false;
const say = (ok, text) => {
  failed ||= !ok;
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${text}`);
};
const stale = changed(record);
if (stale.length && process.argv.includes('--stale-ok')) console.log(`::warning::The model of the ledger's steps may be out of date. Use the skill verify-ledger-order. Changed: ${stale.join(', ')}`);
else say(!stale.length, stale.length ? `covered code changed since the last commit of covered.json. Compare it with the model:\n     ${stale.join('\n     ')}` : 'the covered code is what the model was last compared with');
if (process.argv.includes('--code-only')) process.exit(failed ? 1 : 0);
const tool = await jar();
for (const [requests, properties] of [['r1, r2', SAFETY], ['r1', ['NothingIsStranded']]]) {
  const { violated, states, steps } = await tlc(tool, { requests, properties });
  say(!violated, violated ? `${violated} fails: ${steps.join(', ')}` : `true in all ${Number(states.replaceAll(',', '')).toLocaleString('en')} states of requests ${requests}: ${properties.join(', ')}`);
  // Every later run takes for granted that this one passed. In a model with this fault, a later run may have no end.
  if (violated) {
    console.log('     stopped here, so the other checks of the model did not run');
    process.exit(1);
  }
}
for (const [mistake, property] of Object.entries(BREAKS)) {
  const { violated, steps } = await tlc(tool, { mistake, requests: property === 'NothingIsStranded' ? 'r1' : 'r1, r2', properties: [property] });
  say(violated === property, violated ? `${property} fails when ${mistake}: ${steps.join(', ')}` : `${property} does not fail when ${mistake}`);
}
process.exitCode = failed ? 1 : 0;
