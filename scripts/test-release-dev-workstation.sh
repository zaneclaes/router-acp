#!/usr/bin/env bash
set -euo pipefail

# Exercise the real release entrypoint with isolated Cargo/GitHub boundaries.
# Archives, compression, checksums and executable payloads use real tools.
producer="$(cd "$(dirname "$0")" && pwd)/release-dev-workstation.sh"
fixture="$(mktemp -d "${TMPDIR:-/tmp}/router-release-test.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT
export RELEASE_FIXTURE="$fixture"
export RELEASE_REAL_TAR="$(command -v tar)"
mkdir -p "$fixture/bin" "$fixture/published"
cat >"$fixture/bin/git" <<'SH'
#!/usr/bin/env bash
case "$*" in
  'rev-parse --show-toplevel') printf '%s\n' "$RELEASE_FIXTURE" ;;
  'status --porcelain') ;;
  'rev-parse HEAD') printf '%040d\n' 1 ;;
  'branch -r --contains '*) echo 'origin/main' ;;
  *) exit 2 ;;
esac
SH
cat >"$fixture/bin/uname" <<'SH'
#!/usr/bin/env bash
case "$1" in -s) echo Linux ;; -m) echo x86_64 ;; *) exit 2 ;; esac
SH
cat >"$fixture/bin/cargo" <<'SH'
#!/usr/bin/env bash
set -eu
mkdir -p target/release
while [ "$#" -gt 0 ]; do
  if [ "$1" = --bin ]; then
    shift
    if [ "${RELEASE_OMIT_RUNNER:-0}" != 1 ] || [ "$1" != router-resource-run ]; then
      printf '#!/bin/sh\nprintf "%%s\\n" "%s"\n' "$1" >"target/release/$1"
      chmod +x "target/release/$1"
    fi
  fi
  shift
done
SH
cat >"$fixture/bin/gh" <<'SH'
#!/usr/bin/env bash
set -eu
case "$1 $2" in
  'release view') exit 1 ;;
  'release create') cp "$4" "$5" "$RELEASE_FIXTURE/published/" ;;
  *) exit 2 ;;
esac
SH
cat >"$fixture/bin/tar" <<'SH'
#!/usr/bin/env bash
set -eu
# BSD tar lacks GNU metadata switches. Strip only these on macOS; keep the
# actual archive operands and real extraction. Linux exercises GNU unchanged.
if "$RELEASE_REAL_TAR" --version | grep -q bsdtar; then
  args=()
  for arg in "$@"; do
    case "$arg" in --sort=*|--mtime=*|--owner=*|--group=*|--numeric-owner) ;; *) args+=("$arg") ;; esac
  done
  exec "$RELEASE_REAL_TAR" "${args[@]}"
fi
exec "$RELEASE_REAL_TAR" "$@"
SH
if ! command -v sha256sum >/dev/null; then
  cat >"$fixture/bin/sha256sum" <<'SH'
#!/usr/bin/env bash
exec shasum -a 256 "$@"
SH
fi
chmod +x "$fixture/bin/"*
export PATH="$fixture/bin:$PATH"
bash "$producer"
cd "$fixture/published"
sha256sum --check router-acp-x86_64-unknown-linux-gnu.tar.gz.sha256
mkdir extracted
tar -xzf router-acp-x86_64-unknown-linux-gnu.tar.gz -C extracted
for binary in router-acp router-resource-run; do
  cmp "$fixture/target/release/$binary" "extracted/$binary"
  test "$("extracted/$binary")" = "$binary"
done
cd "$fixture"
rm -rf "$fixture/target" "$fixture/published"
mkdir "$fixture/published"
if RELEASE_OMIT_RUNNER=1 bash "$producer" >"$fixture/refusal.log" 2>&1; then
  echo 'FAIL: a build missing its resource runner was published' >&2
  exit 1
fi
test -z "$(ls -A "$fixture/published")"
echo 'PASS: paired executable archive and checksum; missing companion refuses publication'
