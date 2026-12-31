#!/usr/bin/env bash
# Copyright 2026 Google LLC
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
# https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Picks the default seeds of the random tests (the extras in write_model.rs and
# excludes_parity_with_jj_lib.rs; see crates/jjfsd/tests/write_support/seeds.rs).
#
# Runs each of the first COUNT seeds of each test alone, in its own binary and
# in on_core, under line coverage, and prints for each test extra seeds that,
# with the first ten, reach every line of the crates of this repository that
# the COUNT seeds reach: picked greedily, the seed that adds the most lines
# first, so not always the fewest. Paste them into the test's plan. Run it again
# after a change to a generator of the tests or to the code they reach.
#
# Needs Linux, cargo-llvm-cov and the llvm-tools component of the toolchain.
# Usage: ci/pick-seeds.sh [COUNT, default 300]
set -euo pipefail

count=${1:-300}
cd "$(dirname "$0")/.."
work=$(mktemp -d "${TMPDIR:-/tmp}/pick-seeds.XXXXXX")
trap 'rm -rf "$work"' EXIT

eval "$(cargo llvm-cov show-env --export-prefix)"
# json-render-diagnostics: compiler errors go to stderr, rendered.
if ! cargo test --no-run -p jjfsd --all-features --message-format=json-render-diagnostics \
  --test write_model --test on_core --test excludes_parity_with_jj_lib \
  >"$work/build.json" 2>"$work/build.log"; then
  tail -n 100 "$work/build.log" >&2
  echo "pick-seeds: the instrumented build failed" >&2
  exit 1
fi
python3 -c '
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m["target"]["kind"] == ["test"]:
        print(m["target"]["name"], m["executable"])
' <"$work/build.json" >"$work/binaries"
tools=$(dirname "$(rustc --print target-libdir)")/bin

# binary, test, seed variable, count variable, first seed
tests() {
  for name in random_sequences_never_lose_hide_or_upload_wrongly \
    random_sequences_with_changing_excludes_never_lose_hide_or_upload_wrongly \
    random_sequences_with_hard_links_never_lose_hide_or_upload_wrongly; do
    echo "write_model $name MODEL_SEED MODEL_COUNT 1"
    echo "on_core write_model::$name MODEL_SEED MODEL_COUNT 1"
  done
  for name in random_excludes_and_gitignores_change_like_stock_jj \
    random_excludes_and_gitignores_at_create_equal_stock_jj; do
    echo "excludes_parity_with_jj_lib $name PARITY_SEED PARITY_CASES 0"
    echo "on_core excludes_parity_with_jj_lib::$name PARITY_SEED PARITY_CASES 0"
  done
}

# Writes the lines that seed $6 of test $2 reaches to $work/cov/<test>/<binary>/<seed>.
# Fails if the seed fails, or if it leaves no profile or no lines.
one() {
  set -euo pipefail
  local binary test=$2 seed_var=$3 count_var=$4 seed=$6 out raw
  binary=$(awk -v name="$1" '$1 == name { print $2 }' "$work/binaries")
  out="$work/cov/${test##*::}/$1"
  raw="$out/raw-$seed"
  mkdir -p "$raw"
  if ! env "$seed_var=$seed" "$count_var=1" LLVM_PROFILE_FILE="$raw/%p.profraw" \
    "$binary" --exact "$test" >"$raw/log" 2>&1; then
    tail -n 20 "$raw/log" >&2
    echo "pick-seeds: seed $seed of $test failed; fix that first" >&2
    return 1
  fi
  "$tools/llvm-profdata" merge -sparse "$raw"/*.profraw -o "$raw/profdata"
  "$tools/llvm-cov" export -format=lcov -instr-profile="$raw/profdata" "$binary" \
    -ignore-filename-regex='/(tests|\.cargo|rustc|nix)/' |
    awk -F'[:,]' -v b="$1" '/^SF:/ { f = $2 } /^DA:/ { if ($3 > 0) print b ":" f ":" $2 }' >"$out/$seed"
  if [ ! -s "$out/$seed" ]; then
    echo "pick-seeds: seed $seed of $test reached no line" >&2
    return 1
  fi
  rm -rf "$raw"
}
export -f one
export work tools

tests | while read -r binary test seed_var count_var first; do
  seq "$first" $((first + count - 1)) | sed "s|^|$binary $test $seed_var $count_var $first |"
done | xargs -P "$(nproc)" -L 1 bash -c 'one "$@"' _

python3 - "$work/cov" <<'EOF'
import os, sys
work = sys.argv[1]
for test in sorted(os.listdir(work)):
    lines = {}
    for binary in os.listdir(os.path.join(work, test)):
        folder = os.path.join(work, test, binary)
        for seed in os.listdir(folder):
            with open(os.path.join(folder, seed)) as f:
                lines.setdefault(int(seed), set()).update(f.read().split())
    seeds = sorted(lines)
    reached = set().union(*lines.values())
    covered = set().union(*(lines[s] for s in seeds[:10]))
    extras = []
    while len(covered) < len(reached):
        best = max(seeds, key=lambda s: (len(lines[s] - covered), -s))
        extras.append(best)
        covered |= lines[best]
    print(f"{test}: {len(reached)} lines; extras {sorted(extras)}")
EOF
