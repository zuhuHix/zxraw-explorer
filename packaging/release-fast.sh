#!/usr/bin/env bash
# Fast cross-machine release builder (~1-2 min warm vs ~30 min cold GitHub Actions).
#
# Builds Windows (zip, Setup installer, SHA256SUMS.txt) on pc-hummer and Linux (AppImage,
# .deb, SHA256SUMS-linux.txt) inside an Ubuntu 24.04 Docker container on gl752v IN PARALLEL
# using permanent warm Cargo target caches, verifies all six SHA-256 checksums locally, and
# uploads them directly to GitHub Releases.
#
# Usage:
#   packaging/release-fast.sh <x.y.z> [--publish] [--skip-bump] [--dry-run]
#
# Options:
#   --publish    Publish the GitHub release immediately (default: creates a draft release).
#                Published releases auto-skip release.yml on the tag push.
#   --skip-bump  Use the current HEAD commit (must already be at version <x.y.z> and pushed
#                to origin/main) without bumping, committing, or pushing main.
#   --dry-run    Build both platforms and verify checksums locally, but do not tag or upload.
#
# Environment overrides:
#   ZXRAW_WIN_HOST     SSH host for Windows builder (default: pc-hummer)
#   ZXRAW_WIN_REPO     Repo path on Windows builder (default: C:\Users\Hummer\zxraw-release-builder)
#   ZXRAW_WIN_TARGET   Persistent Cargo target dir on Windows (default: C:\Users\Hummer\zxraw-release-target)
#   ZXRAW_LINUX_HOST   SSH host for Linux builder (default: gl752v)
#   ZXRAW_LINUX_BASE   Builder base dir on Linux host (default: /home/gl752v/zxraw-builder)
#   ZXRAW_LINUX_IMAGE  Docker image name (default: zxraw-builder:ubuntu24)
set -euo pipefail

die() { echo "release-fast.sh: $*" >&2; exit 1; }

usage() {
    sed -n '2,24p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

VERSION=""
PUBLISH=0
SKIP_BUMP=0
DRY_RUN=0
while (($#)); do
    case "$1" in
        --publish) PUBLISH=1 ;;
        --skip-bump) SKIP_BUMP=1 ;;
        --dry-run) DRY_RUN=1 ;;
        -h|--help) usage; exit 0 ;;
        -*) usage >&2; die "unknown option: $1" ;;
        *) [[ -z "$VERSION" ]] || die "more than one version given"; VERSION="$1" ;;
    esac
    shift
done

[[ -n "$VERSION" ]] || { usage >&2; exit 2; }
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    die "version must look like 1.2.3 (no 'v' prefix): $VERSION"

for tool in git ssh scp gh sha256sum python3 iconv base64; do
    command -v "$tool" >/dev/null 2>&1 || die "missing required tool: $tool"
done

WIN_HOST="${ZXRAW_WIN_HOST:-pc-hummer}"
WIN_REPO="${ZXRAW_WIN_REPO:-C:\\Users\\Hummer\\zxraw-release-builder}"
WIN_TARGET="${ZXRAW_WIN_TARGET:-C:\\Users\\Hummer\\zxraw-release-target}"
LINUX_HOST="${ZXRAW_LINUX_HOST:-gl752v}"
LINUX_BASE="${ZXRAW_LINUX_BASE:-/home/gl752v/zxraw-builder}"
LINUX_IMAGE="${ZXRAW_LINUX_IMAGE:-zxraw-builder:ubuntu24}"
REPO_SLUG="zuhuHix/zxraw-explorer"
TAG="v$VERSION"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/.." && pwd)"
cd "$repo"

t_start="$(date +%s)"

if (( ! SKIP_BUMP )); then
    if [[ -n "$(git status --porcelain --untracked-files=no)" ]]; then
        die "working tree has uncommitted tracked changes; commit or stash them first (or pass --skip-bump)"
    fi
    echo "==> Bumping version to $VERSION..."
    bash "$here/bump-version.sh" "$VERSION"
    if [[ -n "$(git status --porcelain -- Cargo.toml Cargo.lock packaging/zxraw.iss)" ]]; then
        git commit -m "Release $VERSION" -- Cargo.toml Cargo.lock packaging/zxraw.iss
    fi
    if (( ! DRY_RUN )); then
        echo "==> Pushing main to origin..."
        git push origin HEAD:main
    fi
else
    tree_version="$(python3 -I -c '
import tomllib
with open("Cargo.toml", "rb") as f:
    print(tomllib.load(f)["workspace"]["package"]["version"])
')"
    [[ "$tree_version" == "$VERSION" ]] ||
        die "Cargo.toml has version $tree_version, not $VERSION"
fi

COMMIT_SHA="$(git rev-parse HEAD)"
echo "==> Building $TAG ($COMMIT_SHA) in parallel on $WIN_HOST (Windows) and $LINUX_HOST (Linux)..."

log_dir="$(mktemp -d "${TMPDIR:-/tmp}/zxraw-release-fast.XXXXXX")"
trap 'rm -rf "$log_dir"' EXIT

win_log="$log_dir/windows.log"
linux_log="$log_dir/linux.log"
win_time_file="$log_dir/win.secs"
linux_time_file="$log_dir/linux.secs"

build_windows() {
    local t0 t1 ps_cmd enc
    t0="$(date +%s)"
    ps_cmd=$(cat <<EOF
\$ErrorActionPreference = 'Stop'
\$repo = '$WIN_REPO'
\$target = '$WIN_TARGET'
\$sha = '$COMMIT_SHA'
\$ver = '$VERSION'
git -C \$repo fetch origin main --tags
git -C \$repo checkout --force --detach \$sha
Set-Location \$repo
& .\packaging\release.ps1 -Version \$ver -SkipTests -TargetDir \$target
if (\$LASTEXITCODE -ne 0) { exit \$LASTEXITCODE }
EOF
)
    enc="$(printf '%s' "$ps_cmd" | iconv -t UTF-16LE | base64 -w0)"
    ssh -o BatchMode=yes -o ConnectTimeout=10 "$WIN_HOST" \
        "powershell -NoProfile -EncodedCommand $enc" >"$win_log" 2>&1
    t1="$(date +%s)"
    echo $((t1 - t0)) >"$win_time_file"
}

build_linux() {
    local t0 t1
    t0="$(date +%s)"
    ssh -o BatchMode=yes -o ConnectTimeout=10 "$LINUX_HOST" bash -s -- \
        "$LINUX_BASE" "$LINUX_IMAGE" "$COMMIT_SHA" >"$linux_log" 2>&1 <<'REMOTE'
set -euo pipefail
base="$1"
image="$2"
sha="$3"
git -C "$base/repo" fetch origin main --tags
git -C "$base/repo" checkout --force --detach "$sha"
mkdir -p "$base/target" "$base/cargo/registry" "$base/cargo/git" "$base/cache"
docker run --rm \
    -v "$base/repo:/work/repo" \
    -v "$base/target:/work/target" \
    -v "$base/cargo/registry:/usr/local/cargo/registry" \
    -v "$base/cargo/git:/usr/local/cargo/git" \
    -v "$base/cache:/cache" \
    -e CARGO_TARGET_DIR=/work/target \
    -e XDG_CACHE_HOME=/cache \
    -e CARGO_PROFILE_DEV_DEBUG=0 \
    -e RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    "$image" \
    bash packaging/linux/build-linux.sh
REMOTE
    t1="$(date +%s)"
    echo $((t1 - t0)) >"$linux_time_file"
}

build_windows &
win_pid=$!
build_linux &
linux_pid=$!

win_rc=0
linux_rc=0
wait "$win_pid" || win_rc=$?
wait "$linux_pid" || linux_rc=$?

if (( win_rc != 0 )); then
    echo "=== WINDOWS BUILD FAILED (exit $win_rc) ===" >&2
    tail -n 60 "$win_log" >&2
fi
if (( linux_rc != 0 )); then
    echo "=== LINUX BUILD FAILED (exit $linux_rc) ===" >&2
    tail -n 60 "$linux_log" >&2
fi
(( win_rc == 0 && linux_rc == 0 )) || exit 1

win_secs="$(cat "$win_time_file")"
linux_secs="$(cat "$linux_time_file")"
echo "==> Builds complete: Windows ${win_secs}s | Linux ${linux_secs}s"

dist="$repo/dist"
mkdir -p "$dist"
setup_name="ZXraw-Explorer-$VERSION-Setup-x64.exe"
zip_name="ZXraw-Explorer-$VERSION-x64.zip"
appimage_name="ZXraw-Explorer-$VERSION-x86_64.AppImage"
deb_name="zxraw_${VERSION}_amd64.deb"

echo "==> Fetching all 6 artifacts over Tailscale/LAN..."
t_fetch0="$(date +%s)"
win_dist_scp="${WIN_REPO//\\//}/dist"
scp -q "$WIN_HOST:/$win_dist_scp/$setup_name" \
       "$WIN_HOST:/$win_dist_scp/$zip_name" \
       "$WIN_HOST:/$win_dist_scp/SHA256SUMS.txt" \
       "$dist/" &
scp_win_pid=$!
scp -q "$LINUX_HOST:$LINUX_BASE/repo/dist/$appimage_name" \
       "$LINUX_HOST:$LINUX_BASE/repo/dist/$deb_name" \
       "$LINUX_HOST:$LINUX_BASE/repo/dist/SHA256SUMS-linux.txt" \
       "$dist/" &
scp_linux_pid=$!
wait "$scp_win_pid"
wait "$scp_linux_pid"
t_fetch1="$(date +%s)"

echo "==> Verifying SHA-256 checksums..."
(
    cd "$dist"
    sha256sum -c SHA256SUMS.txt
    sha256sum -c SHA256SUMS-linux.txt
    grep -q "  $setup_name$" SHA256SUMS.txt ||
        die "SHA256SUMS.txt does not list $setup_name"
)

files=(
    "$dist/$setup_name"
    "$dist/$zip_name"
    "$dist/SHA256SUMS.txt"
    "$dist/$appimage_name"
    "$dist/$deb_name"
    "$dist/SHA256SUMS-linux.txt"
)

if (( DRY_RUN )); then
    t_end="$(date +%s)"
    echo
    echo "Dry run complete in $((t_end - t_start))s (Windows ${win_secs}s, Linux ${linux_secs}s, fetch $((t_fetch1 - t_fetch0))s)."
    ls -lh "${files[@]}"
    exit 0
fi

echo "==> Uploading $TAG to GitHub Releases..."
t_up0="$(date +%s)"
if is_draft="$(gh release view "$TAG" --repo "$REPO_SLUG" --json isDraft --jq .isDraft 2>/dev/null)"; then
    if [[ "$is_draft" != true ]]; then
        die "release $TAG is already published; refusing to overwrite"
    fi
    gh release upload "$TAG" "${files[@]}" --clobber --repo "$REPO_SLUG"
    if (( PUBLISH )); then
        gh release edit "$TAG" --draft=false --repo "$REPO_SLUG"
    fi
else
    draft_args=()
    (( PUBLISH )) || draft_args+=(--draft)
    gh release create "$TAG" "${files[@]}" \
        --repo "$REPO_SLUG" \
        --target "$COMMIT_SHA" \
        --title "ZXraw Explorer $VERSION" \
        --generate-notes \
        "${draft_args[@]}"
fi
t_up1="$(date +%s)"

git fetch origin "refs/tags/$TAG:refs/tags/$TAG" >/dev/null 2>&1 || true

t_end="$(date +%s)"
echo
echo "Done in $((t_end - t_start))s total:"
echo "  Windows build ($WIN_HOST):   ${win_secs}s"
echo "  Linux build ($LINUX_HOST):    ${linux_secs}s"
echo "  Artifact fetch:              $((t_fetch1 - t_fetch0))s"
echo "  GitHub release upload:       $((t_up1 - t_up0))s"
if (( PUBLISH )); then
    echo "  Published: https://github.com/$REPO_SLUG/releases/tag/$TAG"
else
    echo "  Draft ready: https://github.com/$REPO_SLUG/releases/tag/$TAG"
    echo "  Publish with: gh release edit $TAG --draft=false --repo $REPO_SLUG"
fi
