#!/usr/bin/env bash
# Prints "docs_only=true" as its last line if every file changed since <base_ref> is documentation.
# In all other cases, also when unsure, it prints "docs_only=false" or fails, and CI runs fully.
#
# Rust files always count as code, even if only comments changed: telling the two apart needs a
# real parser, a mistake would skip every check, and doc comments are checked by CI as well.
set -euo pipefail

BASE_REF="${1:?Usage: $0 <base_ref>}"

CHANGED_FILES=$(git -c core.quotePath=false diff --name-only --no-renames "$BASE_REF"...HEAD)

if [ -z "$CHANGED_FILES" ]; then
  echo "No files changed."
  echo "docs_only=false"
  exit 0
fi

while IFS= read -r file; do
  case "$file" in
    docs/header.html) ;; # built into the crate documentation
    docs/* | *.md | LICENSE) continue ;;
  esac
  echo "Not documentation: $file"
  echo "docs_only=false"
  exit 0
done <<< "$CHANGED_FILES"

echo "Only documentation changed."
echo "docs_only=true"
