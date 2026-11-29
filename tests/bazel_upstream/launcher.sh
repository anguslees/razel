#!/usr/bin/env bash
#
# Runs an upstream test script from where it is in @io_bazel's runfiles.
#
# Upstream scripts find their helpers relative to their own path, e.g.
# "$(dirname "${BASH_SOURCE[0]}")/../integration_test_setup.sh", so they must
# not run from the mirrored package.
#
# Usage: launcher.sh <rlocation path of the upstream script> [args...]

# --- begin runfiles.bash initialization v3 ---
set -uo pipefail; set +e; f=bazel_tools/tools/bash/runfiles/runfiles.bash
source "${RUNFILES_DIR:-/dev/null}/$f" 2>/dev/null || \
  source "$(grep -sm1 "^$f " "${RUNFILES_MANIFEST_FILE:-/dev/null}" | cut -f2- -d' ')" 2>/dev/null || \
  source "$0.runfiles/$f" 2>/dev/null || \
  source "$(grep -sm1 "^$f " "$0.runfiles_manifest" | cut -f2- -d' ')" 2>/dev/null || \
  source "$(grep -sm1 "^$f " "$0.exe.runfiles_manifest" | cut -f2- -d' ')" 2>/dev/null || \
  { echo>&2 "ERROR: cannot find $f"; exit 1; }; f=; set -e
# --- end runfiles.bash initialization v3 ---

script="$(rlocation "$1")" || { echo >&2 "ERROR: cannot find $1"; exit 1; }
shift
exec "$script" "$@"
