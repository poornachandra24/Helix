#!/usr/bin/env bash
# Tests for check_docs_only.sh, run by CI before it relies on that script.
set -euo pipefail

SCRIPT="$(cd "$(dirname "$0")" && pwd)/check_docs_only.sh"
REPO=$(mktemp -d)
trap 'rm -rf "$REPO"' EXIT
cd "$REPO"
git init -q
git config user.name test
git config user.email test@example.com
mkdir -p src docs .github/workflows
printf '/// Adds one.\nfn f(x: &mut u8) {\n    *x += 1;\n}\n' > src/lib.rs
echo text | tee README.md docs/a.md docs/header.html Cargo.toml .github/workflows/ci.yml > /dev/null
git add -A
git commit -qm base
BASE=$(git rev-parse HEAD)
failed=0

# expect <true|false> <description>: commit the working tree, compare, and go back.
expect() {
  git add -A
  git commit -qm change --allow-empty
  local got
  got=$(bash "$SCRIPT" "$BASE" | tail -n 1)
  if [ "$got" = "docs_only=$1" ]; then
    echo "ok: $2"
  else
    echo "FAILED: $2: expected $1, got $got"
    failed=1
  fi
  git reset -q --hard "$BASE"
}

echo more >> README.md; echo more >> docs/a.md; expect true "Markdown and docs/"
echo more > "docs/with space é.md"; expect true "unusual file names"
echo 'syntax error' >> src/lib.rs; expect false "added Rust code"
sed -i.bak '/x += 1/d' src/lib.rs; rm src/lib.rs.bak; expect false "removed line starting with *"
echo '// note' >> src/lib.rs; expect false "Rust comment"
rm src/lib.rs; expect false "deleted Rust file"
git mv src/lib.rs docs/lib.md; expect false "code renamed to documentation"
echo more >> README.md; echo more >> Cargo.toml; expect false "documentation and code together"
echo more >> .github/workflows/ci.yml; expect false "workflow"
echo more >> docs/header.html; expect false "header of the crate documentation"
expect false "no change"
if bash "$SCRIPT" no-such-ref > /dev/null 2>&1; then
  echo "FAILED: an unknown base must be an error"
  failed=1
fi
exit "$failed"
