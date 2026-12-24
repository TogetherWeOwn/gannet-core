#!/bin/bash
# build.sh NAME: a Worker with one break, in /home/user/w/NAME
set -e; export PATH=$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH; . ~/.nvm/nvm.sh >/dev/null; nvm use 24.22.3 >/dev/null
d=/home/user/w/$1; mkdir -p /home/user/w; rm -rf $d; rsync -a --exclude .git /home/user/head/ $d/; python3 /home/user/box/variants.py $1 $d
cd $d/crates/gateway; worker-build --release >/home/user/w/$1.log 2>&1 && echo "built $1 $(sha256sum build/index_bg.wasm | cut -c1-12)" || { tail -15 /home/user/w/$1.log; exit 1; }
