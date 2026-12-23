#!/usr/bin/env bash
# Test the language packages against a stub model server.
#   cargo build --workspace && libnyq/test.sh [python] [typescript] [kotlin] [swift]
# NYQ_LIB_DIR: where libnyq_ffi and nyq were built [default: target/debug].
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
export NYQ_LIB_DIR=${NYQ_LIB_DIR:-$here/../target/debug}
NYQ_LIB_DIR=$(cd "$NYQ_LIB_DIR" && pwd)
case "$(uname -s)" in Darwin) ext=dylib ;; *) ext=so ;; esac
export NYQ_LIBRARY=$NYQ_LIB_DIR/libnyq_ffi.$ext NYQ_HELPER=$NYQ_LIB_DIR/nyq
export PYTHONDONTWRITEBYTECODE=1
[ $# -gt 0 ] || set -- python typescript kotlin swift

# The stub prints its port and stops when its stdin (fd 9) closes.
work=$(mktemp -d)
trap 'exec 9>&-; rm -rf "$work"' EXIT
mkfifo "$work/in"
python3 "$here/python/tests/stub.py" <"$work/in" >"$work/port" &
exec 9>"$work/in"
until [ -s "$work/port" ]; do sleep 0.1; done
export NYQ_BASE_URL=http://127.0.0.1:$(cat "$work/port")/v1

for language in "$@"; do
    echo "== $language"
    # A Gradle daemon may keep the port of an earlier run, and Gradle does not
    # know that the tests depend on the library: always run them.
    case $language in
        python) (cd "$here/python" && python3 -m unittest discover tests) ;;
        typescript) (cd "$here/typescript" && npm ci --no-audit --no-fund && npm test) ;;
        kotlin) (cd "$here/kotlin" && "${GRADLE:-gradle}" --console=plain --no-daemon test --rerun) ;;
        swift) (cd "$here/swift" && swift test) ;;
        *) echo "unknown language $language" >&2; exit 2 ;;
    esac
done
