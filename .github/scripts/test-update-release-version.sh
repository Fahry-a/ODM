#!/usr/bin/env bash
# Self-check for update-release-version.sh: runs the updater against copies of
# the version-bearing docs and asserts every reference was rewritten.
# Usage: test-update-release-version.sh [repo-root]
set -euo pipefail

ROOT="$(cd "${1:-$(dirname "$0")/../..}" && pwd)"
SCRIPT="$ROOT/.github/scripts/update-release-version.sh"
VERSION="9.8.7"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

FILES=(
  README.md
  docs/public/install.sh
  docs/src/App.vue
  docs/src/pages/HomePage.vue
  docs/src/pages/DocsPage.vue
)
for file in "${FILES[@]}"; do
  mkdir -p "$TMP/$(dirname "$file")"
  cp "$ROOT/$file" "$TMP/$file"
done

(cd "$TMP" && bash "$SCRIPT" "$VERSION") >/dev/null

assert_contains() {
  grep -Fq -- "$2" "$TMP/$1" || { echo "FAIL: $1 is missing '$2'"; exit 1; }
}
assert_contains README.md "releases/download/v${VERSION}/odm_${VERSION}_linux_amd64.tar.gz"
assert_contains docs/public/install.sh "--version ${VERSION}"
assert_contains docs/src/App.vue "documents v${VERSION}"
assert_contains docs/src/pages/HomePage.vue "edition v${VERSION}"
assert_contains docs/src/pages/DocsPage.vue "edition v${VERSION}"
assert_contains docs/src/pages/DocsPage.vue "Reference manual · v${VERSION}"

# Prerelease versions must not leave a stale suffix behind.
(cd "$TMP" && bash "$SCRIPT" "${VERSION}-rc1") >/dev/null
assert_contains README.md "releases/download/v${VERSION}-rc1/odm_${VERSION}-rc1_linux_amd64.tar.gz"

echo "update-release-version.sh: OK"
