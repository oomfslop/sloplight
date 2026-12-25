#!/usr/bin/env bash
set -euo pipefail

repository=$(CDPATH= cd -- "$(dirname -- "$0")/../../../.." && pwd -P)
# tests/ -> steamos/ -> linux/ -> packaging/ -> repository
build_root=$(mktemp -d /tmp/vibeshine-steamos-profile.XXXXXXXX)
trap 'rm -rf -- "$build_root"' EXIT

# Bash stands in for the host, as a program with a library outside of the system's own
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="$repository/scripts" python3 - "$(command -v bash)" "$build_root/payload" <<'EOF'
from pathlib import Path
import sys

from stage_linux import stage_steamos

stage_steamos({'server': sys.argv[1]}, Path(sys.argv[2]))
EOF

cd -- "$build_root/payload"
[[ $(find . -mindepth 1 -maxdepth 1 -printf '%f\n' | sort | tr '\n' ' ') == 'bin lib share ' ]]
[[ $(find . -name '*.service' -o -name '*.socket' -o -name '*.desktop' -o -name 'postinst' -o -name '*drm*') == \
  ./share/vibeshine/steamos/vibeshine-steamos.service ]]
test -f share/vibeshine/apps.json
test -x share/vibeshine/steamos/install-user.sh
for library in lib/*; do
  test -f "$library"
done
test ! -e lib/libc.so.6
[[ $(LD_LIBRARY_PATH="$PWD/lib" ldd bin/vibeshine) == *"=> $PWD/lib/"* ]]
printf 'SteamOS profile tests passed\n'
