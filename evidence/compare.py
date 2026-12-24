#!/usr/bin/env python3
"""Compares CI runs of TogetherWeOwn/gannet-core: the same tests on both sides, and how long each took.

  python3 compare.py --before RUN[/ATTEMPT],... --after RUN[/ATTEMPT],... [--cache DIR]

Reads only `gh api`. Start with the ci runs, then use the replay runs. Test identity comes from the logs.
"""
import argparse, collections, concurrent.futures as cf, datetime as dt, json, os, re, statistics as st, subprocess
REPO = 'TogetherWeOwn/gannet-core'
GROUP = {'core': 'gannet-core-check', 'gateway': 'gannet-gateway-check', 'replay': 'gannet-replay'}
ap = argparse.ArgumentParser()
ap.add_argument('--before', required=True); ap.add_argument('--after', required=True); ap.add_argument('--cache', default='ci-logs')
opt = ap.parse_args(); os.makedirs(opt.cache, exist_ok=True)
ANSI = re.compile(r'\x1b\[[0-9;]*m')
ts = lambda s: dt.datetime.fromisoformat(s.replace('Z', '+00:00')).timestamp()

def gh(path, name, *flags):
    file = os.path.join(opt.cache, name)
    if not os.path.exists(file):
        data = subprocess.run(['gh', 'api', *flags, f'repos/{REPO}/actions/{path}'], check=True, capture_output=True).stdout
        open(file + '.tmp', 'wb').write(data); os.rename(file + '.tmp', file)
    return open(file, encoding='utf-8-sig', errors='replace').read()

def group(job):
    if job == 'gannet-core-check' or job.startswith('core-'): return 'core'
    if job.startswith(('gannet-gateway-check', 'gateway')): return 'gateway'
    return 'replay'

def tests(log):
    """Every test that ran and passed, once for each time it ran."""
    found, killed = collections.Counter(), 0
    for line in log.splitlines():
        s = ANSI.sub('', line.split(' ', 1)[1] if ' ' in line else '').rstrip()
        for kind, pattern in (('mutant', r'== mutant ([\w-]+): '), ('step', r'== ((?!mutant|scripts/mutants).+)'), ('rust', r'test (.+ \.\.\. (?:ok|ignored.*))$'),
                              ('rust quiet', r'(test result: ok\. \d+ passed; 0 failed; \d+ ignored)'), ('node', r'\s*✔ (.+) \([\d.]+m?s\)$'),
                              ('planted', r'ok     (.+?): '), ('order', r'ok   (.+?(?: when [^:]+| states .*)?)(?::|$)')):
            if m := re.match(pattern, s): found[kind, m[1]] += 1; break
        if m := re.match(r'PASS (\S+ \S+) \((\d+)/(\d+),', s): found['case', m[1]] += 1; found['check', m[1]] += int(m[2])
        if m := re.match(r'\s+"(requests|comparisons|differences|trace)": (.+?),?$', s): found['replay', f'{m[1]} {m[2]}'] += m[1] != 'comparisons'
        if re.match(r'(FAIL|MISSED|SURVIVED)|not ok|✖|test .+ FAILED$', s) : found['failed', s[:80]] += 1
    return +found

def run(spec):
    rid, _, attempt = spec.partition('/'); attempt = attempt or '1'
    meta = json.loads(gh(f'runs/{rid}/attempts/{attempt}', f'{rid}-{attempt}.json'))
    jobs = json.loads(gh(f'runs/{rid}/attempts/{attempt}/jobs?per_page=100', f'{rid}-{attempt}-jobs.json'))['jobs']
    with cf.ThreadPoolExecutor(8) as pool:
        logs = list(pool.map(lambda j: gh(f"jobs/{j['id']}/logs", f"{j['id']}.log", '--allow-escape-sequences'), jobs))
    out = {}
    for job, log in zip(jobs, logs):
        g = out.setdefault(group(job['name']), dict(start=ts(meta['run_started_at']), end=0, machine=0, tests=collections.Counter(), jobs=[]))
        took = ts(job['completed_at']) - ts(job['started_at'])
        g['end'] = max(g['end'], ts(job['completed_at'])); g['machine'] += took; g['tests'] += tests(log)
        g['jobs'].append((round(took), job['name'], job['conclusion']))
    whole = max(ts(j['completed_at']) for j in jobs) - ts(meta['run_started_at'])
    return dict(id=f'{rid}/{attempt}', sha=meta['head_sha'][:7], whole=whole, groups=out, ok=meta['conclusion'])

both = {side: [run(s) for s in getattr(opt, side).split(',')] for side in ('before', 'after')}
def spread(v): return f'median {st.median(v):.0f} s, range {min(v):.0f} to {max(v):.0f} s, n={len(v)}'
base = both['before'][0]['groups']
for g in base:
    print(f'\n## {GROUP[g]}')
    for side, runs in both.items():
        for r in runs:
            x = r['groups'][g]; kinds = collections.Counter()
            for (kind, _), n in x['tests'].items(): kinds[kind] += n
            missing, extra = base[g]['tests'] - x['tests'], x['tests'] - base[g]['tests']
            again = {k: n for k, n in extra.items() if k in base[g]['tests']}  # a control that each shard repeats
            extra = {k: n for k, n in extra.items() if k not in again}
            print(f"{side:6} {r['id']} {r['sha']} {r['ok']}: wait {x['end'] - x['start']:.0f} s, runners {x['machine']:.0f} s, {dict(kinds)}, "
                  + ('same tests' if not missing and not extra else f'missing {dict(missing)} extra {extra}') + (f', more of {again}' if again else ''))
            if side == 'after': print('       ', ', '.join(f'{n} {t}s{"" if c == "success" else " " + str(c)}' for t, n, c in sorted(x['jobs'], reverse=True)))
        print(f"{side:6} elapsed {spread([r['groups'][g]['end'] - r['groups'][g]['start'] for r in runs])}")
        print(f"{side:6} runner seconds {spread([r['groups'][g]['machine'] for r in runs])}")
print('\n## whole workflow')
for side, runs in both.items():
    print(f"{side:6} elapsed {spread([r['whole'] for r in runs])}")
    print(f"{side:6} runner seconds {spread([sum(g['machine'] for g in r['groups'].values()) for r in runs])}")
