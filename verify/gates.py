import json,subprocess,sys,re
R='TogetherWeOwn/gannet-core'; gh=lambda *a:subprocess.check_output(['gh',*a],text=True)
runs=json.loads(gh('run','list','-R',R,'-b',sys.argv[1],'-L','60','--json','databaseId,name,status,conclusion'))
for r in sorted(runs,key=lambda r:r['name']):
    js=json.loads(gh('api',f"repos/{R}/actions/runs/{r['databaseId']}/jobs?per_page=100"))['jobs']
    if not js: print(f"{r['name']} | {r['databaseId']} | no jobs, run {r['conclusion']}"); continue
    parts={}
    for j in js:
        if not j['name'].startswith('gannet-'): parts.setdefault(re.sub(r' \(.*','',j['name']),[]).append(j['conclusion'] or j['status'])
    for j in js:
        if j['name'].startswith('gannet-'):
            log=gh('api','--allow-escape-sequences',f"repos/{R}/actions/jobs/{j['id']}/logs") if j['status']=='completed' and j['steps'] else ''
            m=re.search(r'RESULTS: (.*)',log)
            print(f"{r['name']} | {r['databaseId']} | {j['name']} -> {j['conclusion'] or j['status']} | RESULTS={m[1] if m else None}")
    print('    ',{k:(v[0] if len(set(v))==1 else v) for k,v in parts.items()})
