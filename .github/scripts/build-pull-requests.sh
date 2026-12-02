#!/usr/bin/env bash
# Build the per-release merged-PR list and append it to the release notes
# (/tmp/release-notes.md). PR numbers come from the commits between the
# previous v* tag and the tag being released; GitHub supplies the title,
# author and link.
#
# Usage: build-pull-requests.sh <version>
#   <version>  the version being released, e.g. "1.4.2"
# Writes to /tmp/release-notes.md (appends a "## Merged pull requests" section).
set -euo pipefail

TAG="v$1"
REPO="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"

# The tag immediately before this one by version, not simply the newest tag:
# overwrite mode can re-release an older tag.
PREV=$(git tag -l 'v*' | sort -V | awk -v tag="$TAG" '$0 == tag { exit } { prev = $0 } END { print prev }')
if [ -n "$PREV" ]; then
  RANGE="$PREV..$TAG"
else
  RANGE="$TAG"
fi

# Merge commits ("Merge pull request #12") and squash commits ("Title (#12)")
# are the two ways a PR lands in history. Other #references are ignored.
NUMBERS=$(git log --format='%s%n%b' "$RANGE" 2>/dev/null \
  | grep -oE 'Merge pull request #[0-9]+|\(#[0-9]+\)' \
  | grep -oE '[0-9]+' | sort -un || true)
[ -n "$NUMBERS" ] || { echo "No merged PRs for $TAG — skipping"; exit 0; }

LINES=""
while IFS= read -r n; do
  [ -z "$n" ] && continue
  row=$(gh api "repos/$REPO/pulls/$n" --jq '[.title, .user.login, .html_url] | @tsv' 2>/dev/null || true)
  if [ -z "$row" ]; then
    echo "PR #$n could not be fetched — skipping"
    continue
  fi
  IFS=$'\t' read -r title author url <<< "$row"
  LINES+="- $title by @$author in [#$n]($url)"$'\n'
done <<< "$NUMBERS"
[ -n "$LINES" ] || { echo "No PR details for $TAG — skipping"; exit 0; }

{
  echo ""
  echo "---"
  echo ""
  echo "### Merged pull requests"
  echo ""
  printf '%s' "$LINES"
} >> /tmp/release-notes.md

echo "Appended merged PRs for $TAG:"
tail -10 /tmp/release-notes.md
