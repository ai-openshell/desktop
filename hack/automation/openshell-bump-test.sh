#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# openshell-bump-test.sh: offline tests for openshell-test-inputs.sh, openshell-bump.sh and
# open-openshell-bump-pr.sh.
#
# Usage: openshell-bump-test.sh
#
# Run from the root of the repository; part of workflows:check. Each case runs the scripts in a
# scratch repository with a local bare `origin`, and with stubs for curl (GHCR), gh (GitHub) and
# cargo on PATH, so nothing touches the network. Needs git and jq. Exits 1 on any failure.
set -euo pipefail

root=$(pwd -P)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

OLD=1111111111111111111111111111111111111111
NEW=2222222222222222222222222222222222222222
SHORT=${NEW:0:8}
BRANCH=openshell-pin/$NEW

fail=0
ok() { echo "ok $1"; }
bad() {
  echo "FAIL $1: $2"
  fail=1
}

# --- stubs -------------------------------------------------------------------------------------

mkdir -p "$tmp/bin"

# curl: answers the GHCR token and manifest requests with STUB_TOKEN_STATUS and
# STUB_MANIFEST_STATUS (000 is a connection failure). Fails when the token is on its command line.
cat >"$tmp/bin/curl" <<'EOF'
#!/usr/bin/env bash
args=("$@")
out=/dev/null url=
while [ $# -gt 0 ]; do
  case $1 in
  --output) out=$2; shift ;;
  --config | --write-out | --max-time | --retry) shift ;;
  -*) ;;
  *) url=$1 ;;
  esac
  shift
done
cat >/dev/null # the config, with the token
for a in "${args[@]}"; do case $a in *secret-token*) echo "token on the command line" >&2; exit 99 ;; esac; done
case $url in
*/token\?*) status=${STUB_TOKEN_STATUS:-200}; body='{"token":"registry-token"}' ;;
*/manifests/*) status=${STUB_MANIFEST_STATUS:-200}; body='{}' ;;
*) status=404; body='' ;;
esac
[ "$status" != 000 ] || { echo "curl: (7) Failed to connect" >&2; printf 000; exit 7; }
printf '%s' "$body" >"$out"
printf '%s' "$status"
EOF

# gh: pull requests live in $STUB_PRS (a JSON array); `api .../compare/` answers
# STUB_COMPARE (a status, or 404). Every call is appended to $STUB_LOG.
cat >"$tmp/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "gh $*" >>"$STUB_LOG"
jqexpr=. head= state=open search= title= base=
cmd="$1 ${2:-}"
shift
case $cmd in
"api "*)
  case $1 in
  */compare/*)
    [ "${STUB_COMPARE:-behind}" != 404 ] || { echo "gh: Not Found (HTTP 404)" >&2; exit 1; }
    echo "${STUB_COMPARE:-behind}" ;;
  */pulls) echo "" ;;
  *) echo "unexpected gh api $*" >&2; exit 1 ;;
  esac
  ;;
"pr list")
  shift
  while [ $# -gt 0 ]; do
    case $1 in
    --head) head=$2; shift ;;
    --state) state=$2; shift ;;
    --search) search=${2%% *}; shift ;;
    --jq) jqexpr=$2; shift ;;
    -R | --json | --limit) shift ;;
    esac
    shift
  done
  jq -r --arg head "$head" --arg state "$state" --arg search "$search" '
    [.[] | select($head == "" or .headRefName == $head)
         | select($state == "all" or (.state | ascii_downcase) == $state)
         | select($search == "" or (.title | contains($search)))]' "$STUB_PRS" | jq -r "$jqexpr"
  ;;
"pr create")
  shift
  while [ $# -gt 0 ]; do
    case $1 in
    --head) head=$2; shift ;;
    --title) title=$2; shift ;;
    --base) base=$2; shift ;;
    -R | --body-file) shift ;;
    esac
    shift
  done
  n=$(($(jq length "$STUB_PRS") + 100))
  jq --arg head "$head" --arg title "$title" --argjson n "$n" \
    '. + [{number: $n, state: "OPEN", url: "https://example.test/pull/\($n)", headRefName: $head, title: $title}]' \
    "$STUB_PRS" >"$STUB_PRS.new"
  mv "$STUB_PRS.new" "$STUB_PRS"
  echo "https://example.test/pull/$n"
  ;;
"auth token") echo "secret-token" ;;
*) echo "unexpected gh $cmd" >&2; exit 1 ;;
esac
EOF

# cargo: `update` points the lockfile's OpenShell sources at the manifest's rev; `metadata` passes.
cat >"$tmp/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
sub=$1
manifest=
while [ $# -gt 0 ]; do
  [ "$1" != --manifest-path ] || manifest=$2
  shift
done
case $sub in
update)
  rev=$(grep -v '^#' "$manifest" | grep -oE 'rev = "[0-9a-f]{40}"' | head -1 | grep -oE '[0-9a-f]{40}')
  lock="$(dirname "$manifest")/Cargo.lock"
  sed -E -i.bak "s/(git[+]https:\/\/github\.com\/ai-openshell\/openshell[^#]*#)[0-9a-f]{40}/\1$rev/" "$lock"
  rm -f "$lock.bak"
  ;;
metadata) ;;
*) echo "unexpected cargo $sub" >&2; exit 1 ;;
esac
EOF
chmod +x "$tmp/bin/"*

# --- the scratch repository --------------------------------------------------------------------

new_repo() { # <dir>: a clone of a fresh bare origin with main pinned at $OLD
  local dir=$1
  rm -rf "$dir" "$dir.git"
  git init --quiet --bare --initial-branch=main "$dir.git"
  git init --quiet --initial-branch=main "$dir"
  (
    cd "$dir"
    git config user.name Test
    git config user.email test@example.test
    git remote add origin "$dir.git"
    mkdir -p hack/automation tests/kit
    cp "$root"/hack/openshell-rev.sh "$root"/hack/openshell-bump.sh "$root"/hack/openshell-test-inputs.sh hack/
    cp "$root"/hack/automation/open-openshell-bump-pr.sh hack/automation/
    cat >Cargo.toml <<TOML
[workspace.package]
repository = "https://github.com/ai-openshell/openshell"

[workspace.dependencies]
# pinned at https://github.com/ai-openshell/openshell rev = "$OLD"
openshell-core = { git = "https://github.com/ai-openshell/openshell", rev = "$OLD", default-features = false }
openshell-sdk = { git = "https://github.com/ai-openshell/openshell.git", rev = "$OLD" }
serde = "1"
TOML
    cat >Cargo.lock <<LOCK
[[package]]
name = "openshell-core"
version = "0.0.0"
source = "git+https://github.com/ai-openshell/openshell?rev=$OLD#$OLD"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
LOCK
    cat >tests/kit/Cargo.toml <<TOML
[dependencies]
openshell-testkit = { git = "https://github.com/ai-openshell/openshell", rev = "$OLD" }
TOML
    cat >tests/kit/Cargo.lock <<LOCK
[[package]]
name = "openshell-testkit"
version = "0.0.0"
source = "git+https://github.com/ai-openshell/openshell?rev=$OLD#$OLD"
LOCK
    git add -A
    git commit --quiet -m init
    git push --quiet origin main
  )
}

repo="$tmp/desktop"
run_open() { # <args...>: run the PR opener in $repo; output in $tmp/out, status in $rc
  rc=0
  (cd "$repo" && PATH="$tmp/bin:$PATH" STUB_LOG="$tmp/gh.log" STUB_PRS="$tmp/prs.json" \
    GHCR_TOKEN=secret-token hack/automation/open-openshell-bump-pr.sh "$@") >"$tmp/out" 2>&1 || rc=$?
}
prs() { jq length "$tmp/prs.json"; }
remote_branch() { git -C "$repo" ls-remote --heads origin "refs/heads/$BRANCH" | cut -f1; }
reset() { # fresh repository and no pull requests
  new_repo "$repo"
  echo '[]' >"$tmp/prs.json"
  : >"$tmp/gh.log"
  unset STUB_TOKEN_STATUS STUB_MANIFEST_STATUS STUB_COMPARE
}
expect() { # <name> <condition...>
  local name=$1
  shift
  if "$@"; then ok "$name"; else bad "$name" "status $rc; output: $(cat "$tmp/out")"; fi
}

# --- openshell-test-inputs.sh ------------------------------------------------------------------

reset
inputs() { # <token status> <manifest status> <expected exit>
  local got=0
  (cd "$repo" && PATH="$tmp/bin:$PATH" STUB_TOKEN_STATUS=$1 STUB_MANIFEST_STATUS=$2 GHCR_TOKEN=secret-token \
    hack/openshell-test-inputs.sh "$NEW") >"$tmp/out" 2>&1 || got=$?
  if [ "$got" = "$3" ]; then ok "test-inputs $1/$2 -> $3"; else bad "test-inputs $1/$2" "exit $got, want $3: $(cat "$tmp/out")"; fi
}
inputs 200 200 0
inputs 200 404 3
inputs 401 200 4
inputs 403 200 4
inputs 200 403 4
inputs 200 401 4
inputs 500 200 5
inputs 200 500 5
inputs 000 200 5
got=0
(cd "$repo" && hack/openshell-test-inputs.sh "${NEW:0:39}") >/dev/null 2>&1 || got=$?
[ "$got" = 2 ] && ok "test-inputs short sha -> 2" || bad "test-inputs short sha" "exit $got"
got=0
(cd "$repo" && hack/openshell-test-inputs.sh ABCDEF0123456789ABCDEF0123456789ABCDEF01) >/dev/null 2>&1 || got=$?
[ "$got" = 2 ] && ok "test-inputs uppercase sha -> 2" || bad "test-inputs uppercase sha" "exit $got"

# --- openshell-bump.sh -------------------------------------------------------------------------

reset
rc=0
(cd "$repo" && PATH="$tmp/bin:$PATH" GHCR_TOKEN=secret-token hack/openshell-bump.sh "$NEW") >"$tmp/out" 2>&1 || rc=$?
expect bump-succeeds test "$rc" = 0
expect bump-pin [ "$(cd "$repo" && hack/openshell-rev.sh)" = "$NEW" ]
expect bump-keeps-comment-and-repository grep -q "^# pinned at https://github.com/ai-openshell/openshell rev = \"$OLD\"" "$repo/Cargo.toml"
expect bump-only-revs [ "$(git -C "$repo" diff --numstat | awk '{ a += $1 } END { print a }')" = 5 ]
expect bump-leaves-registry grep -q 'registry+https://github.com/rust-lang/crates.io-index' "$repo/Cargo.lock"

rc=0
(cd "$repo" && PATH="$tmp/bin:$PATH" hack/openshell-bump.sh "$NEW" --skip-test-inputs-check) >"$tmp/out" 2>&1 || rc=$?
expect bump-refuses-dirty-cargo-files grep -q 'uncommitted changes' "$tmp/out"

reset
rc=0
(cd "$repo" && PATH="$tmp/bin:$PATH" STUB_MANIFEST_STATUS=404 GHCR_TOKEN=secret-token hack/openshell-bump.sh "$NEW") >"$tmp/out" 2>&1 || rc=$?
expect bump-missing-inputs-exit-3 test "$rc" = 3
expect bump-missing-inputs-no-change test -z "$(git -C "$repo" status --porcelain)"

reset
rc=0
(cd "$repo" && PATH="$tmp/bin:$PATH" hack/openshell-bump.sh "$OLD" --skip-test-inputs-check) >"$tmp/out" 2>&1 || rc=$?
expect bump-same-pin-noop grep -q 'already' "$tmp/out"

# --- open-openshell-bump-pr.sh -----------------------------------------------------------------

reset
STUB_MANIFEST_STATUS=404 run_open "$NEW"
expect open-missing-inputs-exit-3 test "$rc" = 3
expect open-missing-inputs-no-pr [ "$(prs)" = 0 -a -z "$(remote_branch)" ]

reset
STUB_TOKEN_STATUS=403 run_open "$NEW"
expect open-auth-failure-exit-4 test "$rc" = 4
expect open-auth-failure-says-auth grep -q 'authenticate' "$tmp/out"

reset
STUB_COMPARE=diverged run_open "$NEW"
expect open-not-on-main-fails grep -q 'not on ai-openshell/openshell main' "$tmp/out"
expect open-not-on-main-no-pr [ "$rc" = 1 -a "$(prs)" = 0 -a -z "$(remote_branch)" ]

reset
STUB_COMPARE=404 run_open "$NEW"
expect open-unknown-commit-fails grep -q 'is not a commit of' "$tmp/out"

reset
run_open "$NEW" --dry-run
expect open-dry-run-succeeds test "$rc" = 0
expect open-dry-run-writes-nothing [ "$(prs)" = 0 -a -z "$(remote_branch)" ]
expect open-dry-run-no-push-or-create test -z "$(grep 'pr create' "$tmp/gh.log" || true)"
expect open-dry-run-prints-body grep -q "Moves the OpenShell pin from \`$OLD\` to \`$NEW\`" "$tmp/out"
expect open-dry-run-cleans-worktrees [ "$(git -C "$repo" worktree list | wc -l | tr -d ' ')" = 1 ]

reset
run_open "$NEW"
expect open-fresh-succeeds test "$rc" = 0
expect open-fresh-one-pr [ "$(prs)" = 1 ]
head=$(remote_branch)
expect open-fresh-pushed test -n "$head"
git -C "$repo" fetch --quiet origin
expect open-fresh-one-commit [ "$(git -C "$repo" rev-list --count "origin/main..$head")" = 1 ]
expect open-fresh-signed-off grep -qx 'Signed-off-by: Test <test@example.test>' <(git -C "$repo" log -1 --format=%B "$head")
expect open-fresh-title [ "$(git -C "$repo" log -1 --format=%s "$head")" = "build(deps): bump the OpenShell pin to $SHORT" ]
expect open-fresh-cargo-only [ "$(git -C "$repo" diff --name-only origin/main "$head" | tr '\n' ' ')" = "Cargo.lock Cargo.toml tests/kit/Cargo.lock tests/kit/Cargo.toml " ]
expect open-fresh-pin [ "$(git -C "$repo" show "$head:tests/kit/Cargo.lock" | grep -c "#$NEW")" = 1 ]

# Again: the pull request exists, so nothing happens.
run_open "$NEW"
expect open-rerun-noop [ "$rc" = 0 -a "$(prs)" = 1 -a "$(remote_branch)" = "$head" ]
expect open-rerun-says-exists grep -q 'exists for' "$tmp/out"

# The pull request was closed: it stays closed.
jq '.[0].state = "CLOSED"' "$tmp/prs.json" >"$tmp/prs.new" && mv "$tmp/prs.new" "$tmp/prs.json"
run_open "$NEW"
expect open-closed-not-reopened [ "$rc" = 0 -a "$(prs)" = 1 ]

# The push worked but opening the pull request did not: the next run reuses the branch.
echo '[]' >"$tmp/prs.json"
run_open "$NEW"
expect open-retry-reuses-branch [ "$rc" = 0 -a "$(prs)" = 1 -a "$(remote_branch)" = "$head" ]
expect open-retry-says-reuse grep -q 'without a pull request' "$tmp/out"

# A branch with something else in it is not proposed.
reset
(
  cd "$repo"
  git checkout --quiet -b scratch
  sed -i.bak "s/$OLD/$NEW/g" Cargo.toml Cargo.lock tests/kit/Cargo.toml tests/kit/Cargo.lock
  rm -f ./*.bak tests/kit/*.bak
  echo extra >README.md
  git add -A
  git commit --quiet --signoff -m tampered
  git push --quiet origin "HEAD:refs/heads/$BRANCH"
  git checkout --quiet main
)
run_open "$NEW"
expect open-tampered-branch-refused [ "$rc" = 1 -a "$(prs)" = 0 ]
expect open-tampered-branch-names-file grep -q README.md "$tmp/out"

# Another open pull request proposes the commit already.
reset
echo "[{\"number\": 54, \"state\": \"OPEN\", \"url\": \"https://example.test/pull/54\", \"headRefName\": \"build/openshell-pin-x/someone\", \"title\": \"build(deps): bump the OpenShell pin to $SHORT\"}]" >"$tmp/prs.json"
run_open "$NEW"
expect open-other-proposal-noop [ "$rc" = 0 -a "$(prs)" = 1 -a -z "$(remote_branch)" ]
expect open-other-proposal-named grep -q '#54' "$tmp/out"

# main pins the commit already.
reset
run_open "$OLD"
expect open-already-pinned-noop [ "$rc" = 0 -a "$(prs)" = 0 -a -z "$(git -C "$repo" ls-remote --heads origin "refs/heads/openshell-pin/$OLD")" ]
expect open-already-pinned-says grep -q 'already' "$tmp/out"

[ "$fail" -eq 0 ] && echo "openshell bump tests passed"
exit "$fail"
