"""Shows what storage_rollback catches and what it survives. Usage: prove.py copy | worker"""
import os, re, subprocess, sys
GW = 'crates/gateway'; CASES = f'{GW}/test/cases.mjs'; ACCOUNT = f'{GW}/src/account.rs'
MAIN = '920922360bdd3649ffbc0db13f7a15bc8f9cf661'
def read(p): return open(p, encoding='utf-8').read()
def write(p, s): open(p, 'w', encoding='utf-8').write(s)
def swap(p, a, b):
    s = read(p); assert s.count(a) == 1, (p, a, s.count(a)); write(p, s.replace(a, b))
new = read(CASES); old = subprocess.run(['git', 'show', f'{MAIN}:{CASES}'], check=True, capture_output=True, text=True).stdout
swap(f'{GW}/test/run.mjs', 'C.storage_rollback(t, fs)', 'C.storage_rollback(t, damaged(fs))')
swap(f'{GW}/test/run.mjs', "import fs from 'node:fs';", "import fs from 'node:fs';\nimport { damaged } from './damage.mjs';")
wrong = 0
def build():
    subprocess.run(['worker-build', '--release'], cwd=GW, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
def case(what, expect, test='new', damage=''):
    global wrong
    write(CASES, new if test == 'new' else old)
    log = subprocess.run(['node', 'test/run.mjs', '--only', 'storage_rollback', '--no-lossy', '--routes', 'direct'], cwd=GW, env={**os.environ, 'DAMAGE': damage}, capture_output=True, text=True)
    lines = (log.stdout + log.stderr).splitlines()
    got = next((l.split()[0] for l in lines if re.match(r'(PASS|FAIL) exact/direct storage_rollback', l)), 'NONE')
    right = got == expect; wrong += not right
    print(f"{'ok ' if right else 'BAD'} {test:4} test, {what}: {got}", flush=True)
    for l in lines:
        if re.match(r'(PASS|FAIL) exact/direct storage_rollback|     [x!] |damaged ', l): print('      ' + l.strip()[:260], flush=True)
    if not right: print('\n'.join(lines[-40:]), flush=True)
def worker(what, edit):
    subprocess.run(['git', 'checkout', '-q', '--', 'src', f'{GW}/src'], check=True); edit(); print(f'== {what}', flush=True)
    print(subprocess.run(['git', 'diff', '--stat', '--', 'src', f'{GW}/src'], capture_output=True, text=True).stdout, flush=True); build()

build(); case('nothing broken', 'PASS')
if wrong: sys.exit('the unbroken Worker fails here')
if sys.argv[1] == 'copy':
    for damage in ('idle-credit', 'idle-receipt', 'idle-settlement-missing', 'idle-entries-missing', 'credits-swapped', 'own-credit'): case(f'copy with {damage}', 'FAIL', damage=damage)
    case('nothing broken', 'PASS', test='main')
    case('copy with own-credit', 'PASS', test='main', damage='own-credit')  # the gap this change closes
else:
    after = '''                return Err(Fail::Http(503, "schema_mismatch"));
            }
        }
        let sql = self.sql();'''
    def on_start(sql): return lambda: swap(ACCOUNT, after, after.replace('            }\n        }\n', f'            }}\n            self.sql().exec("{sql}", None)?;\n        }}\n'))
    worker('a start adds a picodollar to each monthly credit', on_start("UPDATE entry SET monthly_available = monthly_available + 1 WHERE kind = 'credit' AND monthly_available > 0"))
    case('a start adds a picodollar to each monthly credit', 'FAIL')
    worker('a start drops settlements', on_start("DELETE FROM entry WHERE kind = 'settle'"))
    case('a start drops settlements', 'FAIL')
    worker('a build accepts a newer schema', lambda: swap(ACCOUNT, 'if version.first().map(|r| r.v.as_str()) != Some(SCHEMA_VERSION) {', 'if version.is_empty() {'))
    case('a build accepts a newer schema', 'FAIL')
    refuse = '                return Err(Fail::Http(503, "schema_mismatch"));\n            }\n        }\n        let sql'
    worker('a refusing build drops settlements', lambda: swap(ACCOUNT, refuse, '''                self.sql().exec("DELETE FROM entry WHERE kind = 'settle'", None)?;\n''' + refuse))
    case('a refusing build drops settlements', 'FAIL')
    def rename():
        for p in subprocess.run(['git', 'ls-files', 'src/schema.sql', f'{GW}/src'], check=True, capture_output=True, text=True).stdout.split():
            if p.endswith(('.rs', '.sql')): write(p, re.sub(r'\b(FROM|INTO|UPDATE|JOIN|TABLE|REFERENCES|ON) entry\b', r'\1 ledger_row', read(p)))
    worker('internal only: the ledger table has another name', rename)
    case('internal only: the ledger table has another name', 'PASS')
    case('internal only: the ledger table has another name', 'FAIL', test='main')
sys.exit(1 if wrong else 0)
