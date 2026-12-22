#!/bin/sh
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

# Runs the acceptance tests as real root, where the kernel grants FUSE
# passthrough. Without root it refuses (CAP_SYS_ADMIN in the first user
# namespace), so an ordinary run never tests the passthrough path.
#
#     crates/jjfsd/tests/acceptance/as_root.sh [test filter...]
#
# Relative paths, in the variables below and in the arguments, mean what they
# mean where the script is called: it does not change the directory.
#
# Builds as the calling user and runs only the built test binary with sudo. As
# root already, for example in a virtual machine without cargo, it runs the test
# binary that JJFSD_ACCEPTANCE_TESTS names. It works below a new directory in
# $TMPDIR (default /var/tmp), which has to be on a file system that can back
# passthrough: not an overlayfs.
#
# Fails if a scenario fails or is skipped, or if the manifest does not say that
# passthrough was active (and, in a second run with it off, inactive).
#
# JJFSD_* variables of the caller reach the tests, so JJFSD_ACCEPTANCE_BIN names
# the binary here too. The two that this script sets itself do not:
# JJFSD_ACCEPTANCE_PASSTHROUGH and JJFSD_ACCEPTANCE_MANIFEST. Traces of the
# differential tests go below the new directory unless JJFSD_DIFF_OUT says
# where: root must not write into the target directory, where later runs of the
# calling user could not replace its files.
#
# Known failure: as root a stop can end with status 1, EBUSY and the mount left
# behind (seen in the differential tests). An ordinary user's unmount falls back
# to a lazy one, root's does not.

set -eu

tests=${JJFSD_ACCEPTANCE_TESTS:-}
if [ -z "$tests" ]; then
    # In a subshell, so that only cargo runs in the crate's directory.
    tests=$(cd "$(dirname "$0")/../.." &&
        cargo test -p jjfsd --test acceptance --no-run --message-format=json |
        jq -r 'select(.reason == "compiler-artifact" and .target.name == "acceptance")
               | .executable // empty' | tail -n 1)
fi
# A bare name would be looked up in PATH.
case $tests in
'' | /*) ;;
*) tests=$PWD/$tests ;;
esac
[ -x "$tests" ] || { echo "no test binary: '$tests'" >&2; exit 1; }
work=$(mktemp -d "${TMPDIR:-/var/tmp}/jjfsd-as-root.XXXXXX")
sudo=
[ "$(id -u)" = 0 ] || sudo=sudo

# sudo drops the environment. Without these the run would silently test the
# built binary instead of the one the caller named.
set -- "$tests" "$@"
for name in $(env | sed -n 's/^\(JJFSD_[A-Z0-9_]*\)=.*/\1/p'); do
    case $name in
    JJFSD_ACCEPTANCE_TESTS | JJFSD_ACCEPTANCE_PASSTHROUGH | JJFSD_ACCEPTANCE_MANIFEST) ;;
    *) eval "set -- \"$name=\$$name\" \"\$@\"" ;;
    esac
done

status=0
for setting in on off; do
    manifest=$work/$setting.json
    echo "== passthrough $setting" >&2
    $sudo env "PATH=$PATH" "TMPDIR=$work" JJ_VFS_REQUIRE_E2E=1 \
        "JJFSD_ACCEPTANCE_PASSTHROUGH=$setting" \
        "JJFSD_ACCEPTANCE_MANIFEST=$manifest" \
        "JJFSD_DIFF_OUT=$work/traces" \
        "$@" || { echo "passthrough $setting: tests failed" >&2; status=1; }
    want=active
    [ "$setting" = on ] || want=inactive
    $sudo cat "$manifest" | jq -s -e --arg want "$want" '
        length > 0 and all(.[]; [.binary, .baseline, .candidate]
            | map(select(. != null) | .passthrough)
            | length > 0 and all(. == $want))' >/dev/null || {
        echo "passthrough $setting: the manifest does not say $want everywhere: $manifest" >&2
        status=1
    }
done
if [ "$status" = 0 ]; then
    # Root made what is in it.
    $sudo rm -rf -- "${work:?}"
    echo "passed with passthrough active, and with it off" >&2
else
    echo "manifests and leftovers: $work" >&2
fi
exit "$status"
