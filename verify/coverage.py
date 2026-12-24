#!/usr/bin/env python3
"""Names of everything that ran, from raw job logs. usage: coverage.py LOGROOT base_ci,base_replay head_ci,head_replay"""
import re,sys,glob,collections as C
root=sys.argv[1]
def load(runs):
    c=C.defaultdict(C.Counter); per=C.defaultdict(lambda:C.defaultdict(list)); checks=0
    for r in runs.split(','):
        for f in sorted(glob.glob(f'{root}/{r}/*.txt')):
            job=re.sub(r'^\d+_','',f.split('/')[-1][:-4]); binary=''; mutant=False
            for l in open(f,encoding='utf-8',errors='replace'):
                l=re.sub(r'^\S+Z ','',l.rstrip('\n')); l=re.sub(r'\x1b\[[0-9;]*m','',l)
                def add(k,n): c[k][n]+=1; per[k][n].append(job)
                if m:=re.match(r'\s+Running (?:unittests )?(\S+)',l): binary=m[1]
                elif m:=re.match(r'\s+Doc-tests (\S+)',l): binary='doc '+m[1]
                if m:=re.match(r'== mutant (\S+): ',l): add('mutant started',m[1])
                elif m:=re.match(r'SURVIVED: (\S+)',l): add('mutant survived',m[1])
                elif l=='killed by:': add('mutant killed','n')
                elif l.startswith('the original passes'): add('original control',job)
                elif m:=re.match(r'test (.+?) \.\.\. (ok|FAILED|ignored)',l): add('rust '+m[2],m[1])
                elif m:=re.match(r'(✔|✖|﹣) (.+?) \([\d.]+ms\)',l): add('node '+m[1],m[2])
                elif m:=re.match(r'(PASS|FAIL) (\w+/\w+ \S+) \((\d+)/(\d+)',l): add('case '+m[1],m[2]); checks+=int(m[4])
                elif m:=re.match(r'(ok    |MISSED) (.+?): ',l): add('planted '+m[1].strip(),m[2])
                elif m:=re.match(r'\s*ℹ (tests|skipped|fail) (\d+)',l): c['node total '+m[1]][job]+=int(m[2])
                elif re.search(r'order.*(ok|match|checks?)|^(ok|PASS) ',l) and 'verify-ledger' not in l and job in('replay-ledger','gannet-replay'): add('order line',l[:120])
    return c,per,checks
b,bp,bc=load(sys.argv[2]); h,hp,hc=load(sys.argv[3])
print(f"{'kind':22}{'base':>12}{'head':>12}   (distinct/total)")
for k in sorted(set(b)|set(h)):
    if k.startswith('node total'): print(f"{k:22}{sum(b[k].values()):>12}{sum(h[k].values()):>12}"); continue
    print(f"{k:22}{len(b[k]):>6}/{sum(b[k].values()):<5}{len(h[k]):>6}/{sum(h[k].values()):<5}")
    if k in('original control','mutant killed'): continue
    d=[(n,b[k][n],h[k][n]) for n in set(b[k])|set(h[k]) if b[k][n]!=h[k][n]]
    for n,x,y in sorted(d)[:12]: print(f'      differs: {n[:110]}  base {x} head {y}')
print('acceptance checks',bc,hc)
print('shards:',{k:dict(C.Counter(j for js in hp[k].values() for j in js)) for k in('mutant started','case PASS','planted ok')})
