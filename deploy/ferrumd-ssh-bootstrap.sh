#!/usr/bin/env bash
# Reference helper demonstrating how FerrumTerm (or any SSH client) uploads and executes
# a single self-contained `ferrumd` binary on a remote Linux machine over SSH --stdio.
#
# Usage:
#   ./deploy/ferrumd-ssh-bootstrap.sh user@host ./target/release/ferrumd [extra ferrumd flags...]
set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <user@host> <path/to/ferrumd> [ferrumd args...]" >&2
    exit 1
fi

TARGET_HOST="$1"
LOCAL_BIN="$2"
shift 2

REMOTE_BIN="/tmp/ferrumd"
LOCAL_HASH="$(sha256sum "$LOCAL_BIN" | awk '{print $1}')"
REMOTE_HASH="$(ssh -o BatchMode=yes "$TARGET_HOST" "sha256sum '$REMOTE_BIN' 2>/dev/null | awk '{print \$1}'" || true)"

if [[ "$LOCAL_HASH" != "$REMOTE_HASH" ]]; then
    echo "[ferrumd] Uploading $LOCAL_BIN -> $TARGET_HOST:$REMOTE_BIN ..." >&2
    scp -q "$LOCAL_BIN" "$TARGET_HOST:${REMOTE_BIN}.tmp.$$"
    ssh "$TARGET_HOST" "chmod 0700 '${REMOTE_BIN}.tmp.$$' && mv -f '${REMOTE_BIN}.tmp.$$' '$REMOTE_BIN'"
fi

exec ssh -T "$TARGET_HOST" "exec '$REMOTE_BIN' --stdio $*"
