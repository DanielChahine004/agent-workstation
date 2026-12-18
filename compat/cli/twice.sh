#!/bin/sh
# Run capture_cli.py twice into separate dirs and diff them. Usage: COMPAT_PY_ROOT=DIR twice.sh OUTDIR
set -e
: "${COMPAT_PY_ROOT:?COMPAT_PY_ROOT is not set}"
d=$(cd "$(dirname "$0")" && pwd)
o=${1:?outdir}
mkdir -p "$o/a" "$o/b"
python3 "$d/capture_cli.py" "$o/a/transcript.json"
python3 "$d/capture_cli.py" "$o/b/transcript.json"
diff -r "$o/a" "$o/b" && echo IDENTICAL
