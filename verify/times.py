import json,subprocess,datetime as d
R='TogetherWeOwn/gannet-core'; p=lambda s:d.datetime.fromisoformat(s.replace('Z','+00:00'))
def run(r,a):
    j=json.loads(subprocess.check_output(['gh','api',f'repos/{R}/actions/runs/{r}/attempts/{a}/jobs?per_page=100']))['jobs']
    i=json.loads(subprocess.check_output(['gh','api',f'repos/{R}/actions/runs/{r}/attempts/{a}']))
    s=p(i['run_started_at']); e=max(p(x['completed_at']) for x in j)
    return i['name'],i['head_sha'][:7],s,e,sum((p(x['completed_at'])-p(x['started_at'])).total_seconds() for x in j),len(j)
for label,rs in {'main 9209223':[(51459096537,1),(51459096464,1)],'main a538a0c':[(51453914359,1),(51453914327,1)],'head 00eb02f':[(51480431883,1),(51480431890,1)]}.items():
    x=[run(*r) for r in rs]
    for n,h,s,e,c,k in x: print(f'  {label} {n:7} {h} elapsed {(e-s).total_seconds():.0f}s runner {c:.0f}s jobs {k}')
    print(label,'both: elapsed',(max(i[3] for i in x)-min(i[2] for i in x)).total_seconds(),'runner',sum(i[4] for i in x))
