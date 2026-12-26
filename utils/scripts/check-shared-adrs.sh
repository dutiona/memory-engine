#!/bin/sh
# ADR-0015 and ADR-0017 are one text kept in two repositories: compare the copies here with knowledge-base's.
# usage: check-shared-adrs.sh [ref]   ref: a commit of knowledge-base, for a pair of changes not merged yet; its default branch if none
set -eu
cd "$(dirname "$0")/../../docs/design/adr"
status=0
for adr in 0015-*.md 0017-*.md; do
    # A failed download leaves nothing to compare, so it fails too.
    curl -fsS "https://raw.githubusercontent.com/dutiona/knowledge-base/${1:-HEAD}/docs/design/adr/$adr" | cmp - "$adr" || status=1
done
exit $status
