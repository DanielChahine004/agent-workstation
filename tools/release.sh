#!/bin/sh
# Build the four release binaries install.sh downloads, and write <asset>.sha256 beside each.
#   tools/release.sh [OUTDIR]        (default: dist/ in the repo root)
# Needs: cargo with the four rust targets (rustup target add ...), cargo-zigbuild, and zig on PATH (or $ZIG pointing at it;
# e.g. `python3 -m venv V && V/bin/pip install ziglang`, then a `zig` script running `V/bin/python -m ziglang "$@"`).
# Parallelism: .cargo/config.toml caps it; override with CARGO_BUILD_JOBS=N.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$root/dist}
die() { echo "release.sh: $*" >&2; exit 1; }

command -v cargo >/dev/null 2>&1 || die "cargo is not on PATH"
cargo zigbuild --help >/dev/null 2>&1 || die "cargo-zigbuild is not installed (cargo install cargo-zigbuild)"
if [ -n "${ZIG:-}" ]; then
  CARGO_ZIGBUILD_ZIG_PATH=$ZIG
  export CARGO_ZIGBUILD_ZIG_PATH
elif ! command -v zig >/dev/null 2>&1; then
  die "zig is not on PATH (set ZIG=/path/to/zig)"
fi
if command -v sha256sum >/dev/null 2>&1; then sum() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then sum() { shasum -a 256 "$1" | awk '{print $1}'; }
else die "neither sha256sum nor shasum is installed"; fi

mkdir -p "$out"
cd "$root"
# rust target, then the asset name install.sh asks for (job-<arch>-<os>)
for pair in x86_64-unknown-linux-musl:job-x86_64-linux aarch64-unknown-linux-musl:job-aarch64-linux \
            x86_64-apple-darwin:job-x86_64-darwin aarch64-apple-darwin:job-aarch64-darwin; do
  target=${pair%%:*}
  asset=${pair##*:}
  rustup target list --installed 2>/dev/null | grep -qx "$target" || die "rust target $target is not installed (rustup target add $target)"
  echo "== $target -> $asset"
  cargo zigbuild --release --locked --target "$target"
  bin=target/$target/release/job
  [ -s "$bin" ] || die "$bin was not produced"
  cp "$bin" "$out/$asset"
  echo "$(sum "$out/$asset")  $asset" > "$out/$asset.sha256"
done
echo "done: $out"
ls -l "$out"
