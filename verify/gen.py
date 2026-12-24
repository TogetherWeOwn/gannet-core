#!/usr/bin/env python3
"""Makes one workflow per scenario from the PR's own ci.yml and replay.yml.

Only three things change: the trigger, the steps of the jobs that do the work (a stub), and what the scenario names.
The three gate jobs are copied byte for byte unless the scenario is about their `needs`.
usage: gen.py REPO OUTDIR BRANCH"""
import re, sys, pathlib
repo, out, branch = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), sys.argv[3]
GATES = {'gannet-core-check', 'gannet-gateway-check', 'gannet-replay'}

def jobs(text):
    head, body = text.split('\njobs:\n', 1)
    parts = re.split(r'(?m)^(?=  [a-z][\w-]*:\n)', body)
    return [(re.match(r'  ([\w-]+):', p)[1], p) for p in parts if re.match(r'  [\w-]+:', p)]

STUB = '''    steps:
      - env:
          INDEX: ${{ strategy.job-index }}
          TOTAL: ${{ strategy.job-total }}
        run: |
          echo "STUB %s shard $((INDEX + 1))/$TOTAL"
          %s
'''
def stub(name, text, run='true'):
    text = text.split('    steps:\n')[0]
    return text + STUB % (name, run) + '\n'

# scenario -> (jobs that fail in one place, how)
FAIL = {'core-mutants': 3, 'gateway-cases': 2, 'replay-planted': 5}
SKIP = {'core-mutants', 'gateway-lossy', 'replay-planted'}
DROP = {'core-mutants', 'gateway-lossy', 'replay-planted'}
SCEN = ['control', 'one-shard-fails', 'part-skipped', 'part-not-in-needs', 'part-deleted', 'empty-matrix', 'odd-list', 'cancelled']

for src in ('ci', 'replay'):
    text = (repo / f'.github/workflows/{src}.yml').read_text()
    for s in SCEN:
        body = ''
        for name, job in jobs(text):
            if name in GATES:
                if s == 'part-not-in-needs':
                    new = re.sub(r'needs: \[(.*)\]', lambda m: 'needs: [' + ', '.join(n for n in m[1].split(', ') if n not in DROP) + ']', job)
                    assert new != job; job = new
                body += job.rstrip('\n') + '\n\n'
                continue
            if s == 'part-deleted' and name in DROP: continue
            run = 'true'
            if s == 'one-shard-fails' and name in FAIL: run = f'test "$((INDEX + 1))" != {FAIL[name]}'
            if s == 'cancelled' and name in FAIL: run = 'sleep 600'
            job = stub(name, job, run)
            if s == 'part-skipped' and name in SKIP: job = job.replace('    runs-on:', '    if: false\n    runs-on:', 1)
            if s == 'empty-matrix': job = re.sub(r'shard: \[.*\]', "shard: ${{ fromJSON('[]') }}", job)
            if s == 'odd-list': job = re.sub(r'shard: \[.*\]', 'shard: [1, 1, 7]', job)
            body += job
        # A stub never defines the anchors the real steps share.
        assert '*gateway' not in body and '*shard' not in body
        (out / f'gate-{src}-{s}.yml').write_text(f'name: gate {src} {s}\n\non:\n  push:\n    branches: [{branch}]\n\npermissions:\n  contents: read\n\njobs:\n' + body.rstrip('\n') + '\n')
