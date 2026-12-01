#!/usr/bin/env bash
# Sync user-facing version references with the version being released.
# Fails loudly if a reference goes missing so a stale link can't slip through.
# Usage: update-release-version.sh <version>
set -euo pipefail

VERSION="$1"

update() {
  local file="$1" pattern="$2" replacement="$3"
  grep -qE -- "$pattern" "$file" || {
    echo "::error::$file has no '$pattern' reference to update"
    exit 1
  }
  sed -i -E "s|$pattern|$replacement|g" "$file"
}

# README's pinned download example: version appears in both the tag and asset name.
update README.md 'releases/download/v[^/]*/odm_[^_[:space:]]*' "releases/download/v${VERSION}/odm_${VERSION}"
# Docs site version labels and example command.
update docs/public/install.sh '--version [0-9][^[:space:]]*' "--version ${VERSION}"
update docs/src/App.vue 'documents v[^[:space:]<]*' "documents v${VERSION}"
update docs/src/pages/HomePage.vue "edition v[^[:space:]']*" "edition v${VERSION}"
update docs/src/pages/DocsPage.vue "edition v[^[:space:]']*" "edition v${VERSION}"
update docs/src/pages/DocsPage.vue 'Reference manual · v[^[:space:]<]*' "Reference manual · v${VERSION}"
