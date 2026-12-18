#!/bin/sh
# Install the `job` workload manager: download the release binary for this OS and CPU to ~/.local/bin/job, then run `job install`.
#   curl -fsSL https://github.com/OWNER/REPO/releases/latest/download/install.sh | sh
#   curl -fsSL .../install.sh | sh -s -- --yes        (arguments after `--` go to `job install`)
#   curl -fsSL .../install.sh | sh -s -- --version v0.3.0 [--repo OWNER/REPO]
# --version TAG installs that release instead of the latest; --repo OWNER/REPO takes the builds of another repository (a fork).
# JOB_RELEASE_URL replaces the folder the binary is downloaded from (asset names: job-<arch>-<os>, e.g. job-x86_64-linux, each with a <name>.sha256 file).
set -eu

# release.yml writes the repository that publishes the release into this line, so the install.sh of a fork installs the fork's builds
default_repo="DanielChahine004/agent-workstation"
die() { echo "install.sh: $*" >&2; exit 1; }

repo="$default_repo"
version=""
n=$#
while [ "$n" -gt 0 ]; do
  a=$1; shift; n=$((n - 1))
  case "$a" in
    --version) [ "$n" -gt 0 ] || die "--version needs a release tag"; version=$1; shift; n=$((n - 1)) ;;
    --version=*) version=${a#--version=} ;;
    --repo) [ "$n" -gt 0 ] || die "--repo needs OWNER/REPO"; repo=$1; shift; n=$((n - 1)) ;;
    --repo=*) repo=${a#--repo=} ;;
    *) set -- "$@" "$a" ;;
  esac
done
case "$repo" in
  */*/*|*[!A-Za-z0-9._/-]*|/*|*/) die "--repo must look like OWNER/REPO, got: $repo" ;;
  */*) ;;
  *) die "--repo must look like OWNER/REPO, got: $repo" ;;
esac
case "$version" in
  *[!A-Za-z0-9._+-]*) die "--version must be a release tag such as v0.3.0, got: $version" ;;
esac
if [ -n "${JOB_RELEASE_URL:-}" ]; then
  base="$JOB_RELEASE_URL"
elif [ -n "$version" ]; then
  base="https://github.com/$repo/releases/download/$version"
else
  base="https://github.com/$repo/releases/latest/download"
fi

command -v curl >/dev/null 2>&1 || die "curl is not installed"
[ -n "${HOME:-}" ] || die "HOME is not set"

os=$(uname -s | tr '[:upper:]' '[:lower:]')
case "$os" in
  linux|darwin) ;;
  *) die "unsupported OS: $os (Linux and macOS only)" ;;
esac
arch=$(uname -m)
case "$arch" in
  x86_64|amd64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) die "unsupported CPU: $arch (x86_64 and aarch64 only)" ;;
esac
asset="job-$arch-$os"

dest="$HOME/.local/bin"
mkdir -p "$dest"
# the download goes to a temp file in the destination folder (one filesystem, so the final rename is atomic) and replaces nothing until it is checked
tmp=$(mktemp "$dest/.job-download.XXXXXX")
sumfile=$(mktemp "${TMPDIR:-/tmp}/job-sum.XXXXXX")
trap 'rm -f "$tmp" "$sumfile"' EXIT
echo "downloading $base/$asset"
curl -fsSL "$base/$asset" -o "$tmp" || die "cannot download $base/$asset"
curl -fsSL "$base/$asset.sha256" -o "$sumfile" || die "cannot download the checksum $base/$asset.sha256"
[ -s "$tmp" ] || die "the download of $asset is empty; $dest/job is unchanged"
want=$(awk 'NR==1 {print $1}' "$sumfile")
[ -n "$want" ] || die "$asset.sha256 holds no checksum; $dest/job is unchanged"
if command -v sha256sum >/dev/null 2>&1; then
  got=$(sha256sum "$tmp" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
  got=$(shasum -a 256 "$tmp" | awk '{print $1}')
else
  die "neither sha256sum nor shasum is installed, so the download cannot be checked"
fi
[ "$got" = "$want" ] || die "checksum of $asset does not match $asset.sha256 (got $got, want $want); $dest/job is unchanged"
chmod +x "$tmp"
"$tmp" --version >/dev/null 2>&1 || die "the downloaded $asset does not run (--version failed); $dest/job is unchanged"
mv -f "$tmp" "$dest/job"
echo "installed $dest/job"

if [ "$os" = darwin ]; then
  line='export PATH="$HOME/.local/bin:$PATH"'
  if ! grep -qsF "$line" "$HOME/.zprofile"; then
    echo "$line" >> "$HOME/.zprofile"
    echo "added ~/.local/bin to PATH in ~/.zprofile (open a new terminal to use \`job\`)"
  fi
fi

exec "$dest/job" install "$@"
