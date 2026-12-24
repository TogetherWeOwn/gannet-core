#!/bin/bash
# run.sh LABEL TREE(base|head) VARIANT DAMAGE CASES: runs those cases of one side's tests against one Worker, in a network
# namespace of its own so that fixed ports do not collide.
. ~/.nvm/nvm.sh >/dev/null; nvm use 24.22.3 >/dev/null
label=$1 tree=$2 variant=$3 damage=$4 cases=$5
d=/home/user/r/$label; mkdir -p /home/user/r; rm -rf $d; rsync -a --exclude target --exclude .git /home/user/$tree/ $d/
[ $variant = good ] || { rm -rf $d/crates/gateway/build; cp -r /home/user/w/$variant/crates/gateway/build $d/crates/gateway/; }
cp /home/user/box/damage.mjs $d/crates/gateway/test/
python3 - $d/crates/gateway/test/run.mjs <<'P'
import sys; p=sys.argv[1]; s=open(p).read()
n=s.count('C.storage_rollback(t, fs')
assert n==1; s=s.replace('C.storage_rollback(t, fs','C.storage_rollback(t, damaged(fs)').replace("import fs from 'node:fs';","import fs from 'node:fs';\nimport { damaged } from './damage.mjs';",1); open(p,'w').write(s)
P
cd $d/crates/gateway
sudo -E unshare -n bash -c "ip link set lo up; exec sudo -E -u $(id -un) env EXTRA="${EXTRA:-}" PATH=$PATH HOME=$HOME DAMAGE=$damage timeout 300 node test/run.mjs --no-lossy --routes direct ${EXTRA:-} --only $cases" >$d/out.log 2>&1
code=$?
{ echo "### $label: $tree tests, Worker $variant, copy damage '${damage}' -> exit $code"; grep -E '^(PASS|FAIL) |^     [x!]|^damaged|^Error' $d/out.log | cut -c1-230; } | tee $d/result.txt
grep -qE '^(PASS|FAIL) ' $d/out.log || tail -15 $d/out.log
