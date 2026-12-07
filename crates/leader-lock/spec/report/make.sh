#!/usr/bin/env bash
# Makes the ITF traces, traces.html and the PNGs of this folder again.
# Needs quint (set QUINT, or have it on PATH) and python3. The PNGs also
# need node and `npm install` in tools/.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
spec=$(cd "$here/.." && pwd)
quint=${QUINT:-quint}
out=$here/traces
rm -f "$out"/*.itf.json
cd "$spec"
"$quint" test leader_lock.qnt --main=leader_lock_tests --out-itf="$out/fixed_{test}.itf.json" >/dev/null
"$quint" test leader_lock.qnt --main=leader_lock_pre_fix_tests --out-itf="$out/pre_{test}.itf.json" >/dev/null
# Random runs that break MutualExclusion. These seeds give short traces.
"$quint" run leader_lock.qnt --main=leader_lock_server_kills --invariant=MutualExclusion \
  --max-steps=60 --max-samples=20000 --mbt --seed=3 --out-itf="$out/random_server_kill.itf.json" >/dev/null 2>&1 || true
"$quint" run leader_lock.qnt --main=leader_lock_long_lease --invariant=MutualExclusion \
  --max-steps=80 --max-samples=50000 --mbt --seed=6 --out-itf="$out/random_long_lease.itf.json" >/dev/null 2>&1 || true
# Only the traces in the manifest stay.
keep=$(python3 -c 'import json,sys; print("\n".join(c["trace"].split("/")[-1] for s in json.load(open(sys.argv[1]))["sections"] for c in s["charts"]))' "$here/manifest.json")
for f in "$out"/*.itf.json; do grep -qxF "$(basename "$f")" <<<"$keep" || rm "$f"; done
python3 "$spec/trace_view.py" --html "$here/traces.html" "$here/manifest.json"
python3 "$here/readme.py"
if [[ -d $here/tools/node_modules ]]; then
  rm -f "$here"/png/*.png
  node "$here/tools/snapshot.mjs" "$here/traces.html" "$here/manifest.json" "$here/png"
  node "$here/tools/page-check.mjs" "$here/traces.html" >/dev/null
fi
echo "wrote $here/traces.html"
