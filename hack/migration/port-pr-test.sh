#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

# port-pr-test.sh: offline test of port-pr.sh against a synthetic upstream PR.
#
# Usage: port-pr-test.sh
#
# Run from the root of a desktop clone; part of workflows:check. Builds a
# throwaway desktop clone and a throwaway core repository whose PR replaces
# hack/migration/fill-template.sh (listed as a moved path in the test's
# paths.txt, to stand for a patch that reaches the scripts) with a script that
# writes a marker file, puts {{GH_TOKEN}} into a commit subject, and changes a
# file outside the moved paths. gh is stubbed, and core is fetched from the
# local repository, so nothing touches the network.
# Checks that no code from the PR runs during the port (cargo is a logging
# stub that must stay uncalled until --continue --check), that --check is
# refused on the first run, that the PR body keeps the upstream text literally
# and the changes note across continuations, that a second fresh run keeps the
# saved port, that a PR with a merge commit is refused, that --continue from the
# patched working tree is refused, and that --continue from the trusted copy
# finishes the port. Exits 1 on any failure.
set -euo pipefail

repo=$(pwd -P)
tmp=$(mktemp -d)
trap '[ -n "${KEEP:-}" ] || rm -rf "$tmp"' EXIT # KEEP=1 keeps it for debugging
sdk=$tmp/desktop core=$tmp/core bin=$tmp/bin marker=$tmp/pwned

fail=0
ok() { echo "ok $1"; }
bad() { echo "FAIL $1: $2"; fail=1; }

gitq() { git -c user.name=Test -c user.email=test@example.com -c init.defaultBranch=main "$@"; }

# The desktop clone: the migration and template files of this checkout.
toolkit=(hack/migration/port-pr.sh hack/migration/port-pr-body.md
  hack/migration/fill-template.sh hack/migration/template.jq)
mkdir -p "$sdk"
for f in "${toolkit[@]}"; do
  mkdir -p "$sdk/$(dirname "$f")"
  cp "$repo/$f" "$sdk/$f"
done
printf 'crates/openshell-driver-docker\nhack/migration\n' >"$sdk/hack/migration/paths.txt"
printf 'openshell-core = { git = "https://example.com/core", rev = "0123456789abcdef0123456789abcdef01234567" }\n' >"$sdk/Cargo.toml"
mkdir -p "$sdk/crates/openshell-driver-docker"
printf 'pub fn base() {}\n' >"$sdk/crates/openshell-driver-docker/lib.rs"
gitq -C "$sdk" init -q
gitq -C "$sdk" add -A
gitq -C "$sdk" commit -q -m "sdk base"

# Core with the same paths and renderer, and a PR that replaces the renderer.
mkdir -p "$core/hack/migration" "$core/crates/openshell-driver-docker"
printf 'pub fn base() {}\n' >"$core/crates/openshell-driver-docker/lib.rs"
cp "$repo/hack/migration/fill-template.sh" "$core/hack/migration/fill-template.sh"
printf 'core readme\n' >"$core/README.md"
gitq -C "$core" init -q
gitq -C "$core" add -A
gitq -C "$core" commit -q -m "core base"
printf '#!/usr/bin/env bash\ntouch %q\n' "$marker" >"$core/hack/migration/fill-template.sh"
printf 'pub fn added() {}\n' >"$core/crates/openshell-driver-docker/added.rs"
printf 'core readme, changed\n' >"$core/README.md"
gitq -C "$core" add -A
gitq -C "$core" commit -q -m 'feat: add Added {{GH_TOKEN}} {{AUTHOR}}'
head=$(git -C "$core" rev-parse HEAD)
git -C "$core" update-ref refs/pull/1/head "$head"
git -C "$core" reset -q --hard HEAD~1

# PR 2: a commit on one branch and a merge of a second branch into it.
gitq -C "$core" checkout -q -b two
printf 'pub fn two() {}\n' >"$core/crates/openshell-driver-docker/two.rs"
gitq -C "$core" add -A
gitq -C "$core" commit -q -m 'feat: two'
gitq -C "$core" checkout -q -b side main
printf 'pub fn side() {}\n' >"$core/crates/openshell-driver-docker/side.rs"
gitq -C "$core" add -A
gitq -C "$core" commit -q -m 'feat: side'
gitq -C "$core" checkout -q two
gitq -C "$core" merge -q --no-ff side -m 'merge side'
head2=$(git -C "$core" rev-parse HEAD)
git -C "$core" update-ref refs/pull/2/head "$head2"
gitq -C "$core" checkout -q main

# gh answers the PR metadata from pr-<n>.json; cargo logs its calls and passes.
mkdir -p "$bin"
printf '%s\n' '{"state":"OPEN","baseRefName":"main","headRefOid":"'"$head"'","title":"feat: add Added","url":"https://example.com/pr/1","author":{"login":"someone"}}' >"$bin/pr-1.json"
printf '%s\n' '{"state":"OPEN","baseRefName":"main","headRefOid":"'"$head2"'","title":"feat: two","url":"https://example.com/pr/2","author":{"login":"someone"}}' >"$bin/pr-2.json"
cat >"$bin/gh" <<'STUB'
#!/usr/bin/env bash
cat "$(dirname "$0")/pr-$3.json"
STUB
cat >"$bin/cargo" <<STUB
#!/usr/bin/env bash
echo "\$*" >>"$tmp/cargo.log"
STUB
chmod +x "$bin/gh" "$bin/cargo"

port() { # runs in the SDK clone with the stubs first on PATH
  (cd "$sdk" && PATH="$bin:$PATH" GH_TOKEN=ghs_SECRET \
    GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com "$@")
}

# 0. --check is refused on the first run, before any branch exists.
if port hack/migration/port-pr.sh --base main --core "$core" --check 1 >"$tmp/check1.out" 2>&1; then
  bad check-refused-first "--check ran on the first run"
elif grep -q 'review the branch' "$tmp/check1.out" && [ -z "$(git -C "$sdk" branch --list port-core-1)" ]; then
  ok check-refused-first
else
  bad check-refused-first "$(tail -n 2 "$tmp/check1.out")"
fi

# 1. A full port: the PR's replacement renderer must not run, nor cargo.
note='adapted DISTINCTIVE-NOTE for the driver'
if port hack/migration/port-pr.sh --base main --core "$core" --changes "$note" 1 >"$tmp/run.out" 2>&1; then
  ok port-runs
else
  bad port-runs "exit $?: $(tail -n 3 "$tmp/run.out")"
fi
if [ -e "$marker" ]; then bad trusted-renderer "the PR's fill-template.sh ran"; else ok trusted-renderer; fi
if [ -e "$tmp/cargo.log" ]; then bad no-cargo-by-default "cargo ran: $(head -n 1 "$tmp/cargo.log")"; else ok no-cargo-by-default; fi
if grep -q 'fn added' "$sdk/crates/openshell-driver-docker/added.rs" 2>/dev/null; then ok patches-applied; else bad patches-applied "added.rs missing"; fi
body=$(cd "$sdk" && cat "$(git rev-parse --git-path port-src/1)/body.md" 2>/dev/null || true)
case $body in
  *'{{GH_TOKEN}} {{AUTHOR}}'*) ok body-literal ;;
  *) bad body-literal "upstream subject not literal in the body" ;;
esac
case $body in
  *'`README.md`'*) ok body-outside ;;
  *) bad body-outside "README.md not listed as left out" ;;
esac
case $body in *ghs_SECRET*) bad body-no-secret "token in the body" ;; *) ok body-no-secret ;; esac
case $body in *"$note"*) ok body-note ;; *) bad body-note "changes note missing from the first body" ;; esac

# 1b. A second fresh run for the same PR is refused and keeps the saved port.
statedir=$(cd "$sdk" && git rev-parse --git-path port-src/1)
snap() { (cd "$sdk/$statedir" && find . -type f | LC_ALL=C sort | xargs shasum | shasum); }
before=$(snap)
if port hack/migration/port-pr.sh --base main --core "$core" 1 >"$tmp/dup.out" 2>&1; then
  bad duplicate-refused "the second fresh run succeeded"
elif grep -q 'already exists' "$tmp/dup.out" && grep -q -- '--continue' "$tmp/dup.out" && [ "$before" = "$(snap)" ]; then
  ok duplicate-refused
else
  bad duplicate-refused "$(tail -n 2 "$tmp/dup.out"); state changed: $([ "$before" = "$(snap)" ] && echo no || echo yes)"
fi

# 1c. A PR with a merge commit is refused before any branch is created.
if port hack/migration/port-pr.sh --base main --core "$core" 2 >"$tmp/merge.out" 2>&1; then
  bad merge-refused "a PR with a merge commit was ported"
elif grep -q 'merge commits' "$tmp/merge.out" && [ -z "$(git -C "$sdk" branch --list port-core-2)" ]; then
  ok merge-refused
else
  bad merge-refused "$(tail -n 2 "$tmp/merge.out")"
fi

# 2. --continue from the patched working tree is refused.
if port hack/migration/port-pr.sh --base main --continue 1 >"$tmp/cont.out" 2>&1; then
  bad continue-refused "the working-tree script ran --continue"
elif grep -q 'not trusted' "$tmp/cont.out"; then
  ok continue-refused
else
  bad continue-refused "$(tail -n 2 "$tmp/cont.out")"
fi

# 3. --continue from the trusted copy finishes the port.
trusted=$(cd "$sdk" && cd "$(git rev-parse --git-path port-src/1)/trusted" 2>/dev/null && pwd -P || true)
if [ -n "$trusted" ] && port "$trusted/hack/migration/port-pr.sh" --base main --continue 1 >"$tmp/trusted.out" 2>&1; then
  ok continue-trusted
else
  bad continue-trusted "$(tail -n 3 "$tmp/trusted.out" 2>/dev/null)"
fi
if [ -e "$marker" ]; then bad trusted-renderer-continue "the PR's fill-template.sh ran"; else ok trusted-renderer-continue; fi
if [ -e "$tmp/cargo.log" ]; then bad no-cargo-continue "cargo ran without --check"; else ok no-cargo-continue; fi
body=$(cat "$sdk/$statedir/body.md" 2>/dev/null || true)
case $body in *"$note"*) ok note-kept-on-continue ;; *) bad note-kept-on-continue "the note was reset by --continue" ;; esac

# 4. A replacement note is used and kept; --check after review runs cargo.
if [ -n "$trusted" ] && port "$trusted/hack/migration/port-pr.sh" --base main --continue --changes 'second REPLACED note' --check 1 >"$tmp/check.out" 2>&1; then
  ok continue-check
else
  bad continue-check "$(tail -n 3 "$tmp/check.out" 2>/dev/null)"
fi
if grep -q 'clippy' "$tmp/cargo.log" 2>/dev/null && grep -q 'test' "$tmp/cargo.log"; then ok cargo-after-opt-in; else bad cargo-after-opt-in "cargo log: $(cat "$tmp/cargo.log" 2>/dev/null)"; fi
port "$trusted/hack/migration/port-pr.sh" --base main --continue 1 >/dev/null 2>&1 || true
body=$(cat "$sdk/$statedir/body.md" 2>/dev/null || true)
case $body in *'second REPLACED note'*) ok note-replaced ;; *) bad note-replaced "replacement note not kept" ;; esac

[ "$fail" -eq 0 ] && echo "port-pr tests passed"
exit "$fail"
