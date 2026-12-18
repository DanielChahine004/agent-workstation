#!/bin/sh
# Capture N times into OUTDIR/1 ... OUTDIR/N and diff each against the first. Usage: COMPAT_PY_ROOT=<checkout> repeat.sh N OUTDIR
# Prints IDENTICAL when all N captures are byte-identical; exits 1 on a difference. Long: run it through `job run --check`.
set -e
n=${1:?N}
o=${2:?outdir}
d=$(cd "$(dirname "$0")" && pwd)
i=1
while [ "$i" -le "$n" ]; do
  python3 "$d/capture_http.py" --out "$o/$i"
  i=$((i + 1))
done
i=2
bad=0
while [ "$i" -le "$n" ]; do
  diff -r "$o/1" "$o/$i" || bad=1
  i=$((i + 1))
done
if [ "$bad" = 0 ]; then echo "IDENTICAL: $n captures"; else echo "DIFFERENT"; exit 1; fi
