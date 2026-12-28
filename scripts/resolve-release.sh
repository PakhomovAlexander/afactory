#!/usr/bin/env bash
# Select only the version-bump commit on main; an ordinary later push cannot steal its tag.
set -euo pipefail
policy="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/release-test-policy.py"

version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)"
[[ -n "$version" ]] || { echo "Cargo.toml has no workspace version" >&2; exit 1; }
head="$(git rev-parse HEAD)"
[[ "$head" == "$GITHUB_SHA" ]] || { echo "checkout differs from triggering commit" >&2; exit 1; }
tag=""
candidate="v$version"

# Prefer the peeled commit for annotated tags; lightweight tags already name the commit.
remote_commit() {
  local refs
  refs="$(git ls-remote origin "refs/tags/$candidate" "refs/tags/$candidate^{}")" || return 1
  printf '%s\n' "$refs" | awk '/\^\{\}$/ { peeled=$1 } NF == 2 { direct=$1 } END { print (peeled ? peeled : direct) }'
}

# Even a last-millisecond main advance must not become approved release bytes. The
# preparation declaration names the exact first parent; refuse before tag/publication.
check_release_source() {
  python3 -I -B - "$head" "$version" <<'PYSOURCE'
import sys
from pathlib import Path

root = Path.cwd()
sys.path.insert(0, str(root / 'scripts/performance'))
from perflab import kernel_guard

try:
    kernel_guard.check_tag_source(root, *sys.argv[1:])
except (ValueError, OSError) as error:
    sys.exit(str(error))
PYSOURCE
  python3 -I scripts/release-contract.py --verify-bound
  python3 -I scripts/release_policy.py --verify-release-targets "$version"
}

if [[ "$GITHUB_REF_TYPE" == tag ]]; then
  tag="$GITHUB_REF_NAME"
  [[ "$tag" == "$candidate" ]] || { echo "tag $tag does not match version $version" >&2; exit 1; }
  check_release_source
else
  # fetch-depth: 2 supplies the first parent for squash, merge and fast-forward commits.
  parent_manifest="$(git show HEAD^:Cargo.toml)"
  previous="$(printf '%s\n' "$parent_manifest" | sed -n 's/^version = "\(.*\)"$/\1/p' | head -1)"
  [[ -n "$previous" ]] || { echo "parent has no workspace version" >&2; exit 1; }
  if [[ "$previous" == "$version" ]]; then
    echo "workspace version unchanged; ordinary main validation"
  elif ! awk -v version="$version" 'index($0, "## [" version "]") == 1 { found=1 } END { exit !found }' CHANGELOG.md; then
    echo "no changelog section for $version; not a release commit"
  else
    remote="$(remote_commit)"
    if [[ -z "$remote" ]]; then
      check_release_source
      git config user.name "github-actions[bot]"
      git config user.email "41898282+github-actions[bot]@users.noreply.github.com"
      mkdir -p target/release-tests
      python3 "$policy" prepare "$head" "$version" target/release-tests/binding.json
      git tag -a "$candidate" -F target/release-tests/binding.json "$head"
      if git push origin "refs/tags/$candidate"; then
        remote="$head"
      else
        # A concurrent creator may have won. Never force or silently swallow a network error.
        remote="$(remote_commit)"
        [[ -n "$remote" ]] || { echo "tag push failed and no remote tag exists" >&2; exit 1; }
      fi
    fi
    if [[ "$remote" == "$head" ]]; then
      tag="$candidate"
    else
      echo "$candidate already names another commit; ordinary main validation"
    fi
  fi
fi

# Resolve from the remote tag object after creation/races, never from moving PR labels.
if [[ -n "$tag" ]]; then
  if [[ -n "$(remote_commit)" ]]; then
    git fetch -q origin "refs/tags/$tag"
    # FETCH_HEAD is the object the remote currently advertises. Refuse a moved local tag.
    if git show-ref --verify --quiet "refs/tags/$tag"; then
      [[ "$(git rev-parse "refs/tags/$tag")" == "$(git rev-parse FETCH_HEAD)" ]] || {
        echo "release tag object changed" >&2; exit 1;
      }
    else
      git tag "$tag" "$(git rev-parse FETCH_HEAD)"
    fi
  fi
fi
if [[ -n "$tag" ]]; then check_release_source; fi
prerelease=false
[[ "$version" == *-* ]] && prerelease=true
{
  echo "tag=$tag"
  echo "version=$version"
  echo "prerelease=$prerelease"
  echo "reuse_attested=false"
  echo "duplicate_intent_trigger=false"
  echo "attested_artifact_run_id="
  echo "attested_target_digests="
} >> "$GITHUB_OUTPUT"
mkdir -p target/release-tests
python3 "$policy" resolve "$head" "$version" "$tag" target/release-tests/plan.json
