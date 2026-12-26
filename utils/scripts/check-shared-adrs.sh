#!/bin/sh
# ADR-0015 and ADR-0017 are one text kept in two repositories: compare the copies here with knowledge-base's.
# usage: check-shared-adrs.sh [ref]   ref: a commit of knowledge-base, for a pair of changes not merged yet; its default branch if none
set -eu
cd "$(dirname "$0")/../../docs/design/adr"
theirs=$(mktemp)
trap 'rm -f "$theirs"' EXIT
status=0
for adr in 0015-*.md 0017-*.md; do
    # Not a pipe: its status would be cmp's alone, and a failed download would match an empty copy.
    curl -fsS -o "$theirs" "https://raw.githubusercontent.com/dutiona/knowledge-base/${1:-HEAD}/docs/design/adr/$adr" &&
        cmp "$theirs" "$adr" || status=1
done
exit $status
