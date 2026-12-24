#!/usr/bin/env python3
"""Which tests caught each deliberate break. python3 kills.py CACHE BEFORE_RUN-ATTEMPT AFTER_RUN-ATTEMPT"""
import json, re, sys
cache, *runs = sys.argv[1:]
ANSI = re.compile(r'\x1b\[[0-9;]*m')
def kills(run):
    out, name = {}, None
    for j in json.load(open(f'{cache}/{run}-jobs.json'))['jobs']:
        name = None
        for line in open(f"{cache}/{j['id']}.log", encoding='utf-8-sig', errors='replace'):
            s = ANSI.sub('', line.rstrip('\n').split(' ', 1)[-1])
            if m := re.match(r'== mutant ([\w-]+):', s): name = m[1]; out[name] = set()
            elif name and (m := re.match(r'  (?:test (.+) \.\.\. FAILED|not ok \d+ - (.+))$', s)): out[name].add(m[1] or m[2])
            elif s.startswith('all mutants killed'): name = None
            if m := re.match(r'ok     (.+?): (.*?)(?:, \{|$)', s): out.setdefault('planted: ' + m[1], set()).add(m[2])
    return out
a, b = map(kills, runs)
print(len(a), 'breaks before,', len(b), 'after; only before:', sorted(a.keys() - b.keys()), 'only after:', sorted(b.keys() - a.keys()))
print('breaks nothing caught:', [k for r in (a, b) for k, v in r.items() if not v])
same = [k for k in a if a[k] == b.get(k)]
print(len(same), 'caught by exactly the same tests')
for k in a:
    if k in b and a[k] != b[k]: print(' ', k, '| only before', sorted(a[k] - b[k]), '| only after', sorted(b[k] - a[k]))
