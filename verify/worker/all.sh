#!/bin/bash
# Builds what is missing, then runs every combination, three at a time in separate network namespaces.
cd /home/user; mkdir -p w
V="refusal-on-record refusal-takes-credit accepts-newer-schema refusing-build-writes start-harms-other-accounts"
for v in $V; do ls w/$v/crates/gateway/build/index_bg.wasm >/dev/null 2>&1 && grep -q Finished w/$v.log && echo "have $v" || echo $v >> todo; done
[ -f todo ] && xargs -a todo -P 4 -n 1 bash box/build.sh; rm -f todo
S=storage_rollback R=streams_third_refused,t7_wallet_and_disabled
for t in head base; do
  for x in other own idle; do echo "copy-$x-$t $t good $x streams_third_refused,$S"; done
  for v in refusal-on-record refusal-takes-credit; do echo "$v-$t $t $v none $R"; done
  for v in accepts-newer-schema refusing-build-writes; do echo "$v-$t $t $v none $S"; done
  echo "start-harms-other-$t $t start-harms-other-accounts none streams_third_refused,$S"
done > jobs
xargs -a jobs -P 3 -L 1 bash box/run.sh >/dev/null; echo ALL-RUN
