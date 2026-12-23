#!/usr/bin/env bash
# Pin a published release and retain its signed checksum evidence.
#
#   scripts/pin-release.sh X.Y.Z [--pr]
#
# Without --pr, prepare a clean checkout for a manual PR. --pr creates or reuses the one
# release/pin-vX.Y.Z branch and PR based on current main. It never pushes to main or force
# pushes. Merge the PR after CI passes. RELEASE_PIN_TOKEN must be a repository-scoped
# fine-grained PAT (Contents: write, Pull requests: write); GITHUB_TOKEN is not a substitute.
# Main moving before branch creation restarts preparation, at most three times. An existing
# branch on an older main is refused for human review/rebase; no second PR is created.
set -euo pipefail
# Prevent git checkout from creating group- or world-writable files under umask 0002,
# without loosening a stricter caller umask such as 0077.
umask go-w

usage() {
  sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
}

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$root"
prepare=(python3 -I scripts/prepare-release-pin.py)
version=""
pr=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --pr) pr=1; shift ;;
    -h|--help) usage ;;
    -*) echo "pin-release: unknown option $1" >&2; usage ;;
    *) [[ -z "$version" ]] || usage; version="${1#v}"; shift ;;
  esac
done
[[ -n "$version" ]] || usage
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]] || { echo "pin-release: $version is not X.Y.Z or X.Y.Z-rc.N" >&2; exit 2; }

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  options=("$version")
  if [[ "$pr" -eq 1 ]]; then options+=(--pr); fi
  exec "${prepare[@]}" --run-wrapper "${options[@]}"
fi

pin_repo="${GH_REPO:-PakhomovAlexander/afactory}"
lock=.af/af.lock
evidence="$(python3 -I scripts/af-pin.py --evidence-path "$version")"
pin_paths=("$lock")
worktree_changes=" M $lock"
commit_changes=$'M\t'"$lock"
interrupted_refresh=""
if [[ -n "$evidence" ]]; then
  for name in SHA256SUMS SHA256SUMS.minisig; do
    path="$evidence/$name"
    pin_paths+=("$path")
    worktree_changes+=$'\n'"?? $path"
    commit_changes+=$'\nA\t'"$path"
    interrupted_refresh+="?? $path"$'\n'
  done
  interrupted_refresh="${interrupted_refresh%$'\n'}"
fi

pinned() {
  python3 -I - "${1:-$lock}" 3<&0 <<'PYPIN'
import pathlib, sys
sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path('scripts/performance').resolve()))
from perflab._vendor import tomli
print(tomli.loads(pathlib.Path(sys.argv[1]).read_text())['af']['version'])
PYPIN
}

working_status() {
  git --no-optional-locks status --porcelain --untracked-files=all
}

# Exact status excludes staged changes. The shared guard then rejects changes
# to non-pin bytes or retained history, and the helper checks publication bytes.
require_pin_changes() {
  [[ "$(working_status)" == "$worktree_changes" && -z "$(git diff --summary HEAD -- "$lock")" ]] || {
    echo "pin-release: the working tree does not match the expected pin refresh" >&2
    exit 1
  }
  python3 -I scripts/af-pin.py --only-pin-moved HEAD "$version"
}

refresh() {
  local current
  current="$(working_status)"
  case "$current" in
    "$worktree_changes")
      require_pin_changes
      "${prepare[@]}" "$version" --repo "$pin_repo" --check-exact
      ;;
    ""|"$interrupted_refresh")
      "${prepare[@]}" "$version" --repo "$pin_repo"
      ;;
    *)
      echo "pin-release: the working tree is not clean" >&2
      exit 1
      ;;
  esac
  require_pin_changes
}

status="$(working_status)"
if [[ -n "$status" && "$status" != "$worktree_changes" &&
      ( -z "$interrupted_refresh" || "$status" != "$interrupted_refresh" ) ]]; then
  echo "pin-release: the working tree is not clean" >&2
  exit 1
fi

if [[ "$pr" -eq 0 ]]; then
  if [[ -z "$status" && "$(pinned)" == "$version" ]]; then
    "${prepare[@]}" "$version" --repo "$pin_repo" --check
    echo "pin-release: $lock already pins af $version"
    exit 0
  fi
  refresh
  if [[ "$status" == "$worktree_changes" ]]; then
    echo "pin-release: $lock already pins af $version"
  else
    git --no-pager diff --stat
  fi
  exit 0
fi

# Require a credential whose pushes and PR events start CI. Never fall back to GITHUB_TOKEN,
# checkout's persisted credentials, an SSH bypass key, or the operator's credential helper.
if [[ "${RELEASE_PIN_AUTH:-pat}" == "github-app" ]]; then
  [[ "${AF_RELEASE_APP_TOKEN:-}" == ghs_* ]] || {
    echo "pin-release: --pr with RELEASE_PIN_AUTH=github-app requires AF_RELEASE_APP_TOKEN minted by the least-privilege release GitHub App; GITHUB_TOKEN cannot trigger PR CI" >&2
    exit 1
  }
  if [[ -n "${GITHUB_TOKEN:-}" && "$AF_RELEASE_APP_TOKEN" == "$GITHUB_TOKEN" ]]; then
    echo "pin-release: AF_RELEASE_APP_TOKEN must not be GITHUB_TOKEN" >&2
    exit 1
  fi
  export RELEASE_PIN_TOKEN="$AF_RELEASE_APP_TOKEN"
else
  [[ "${RELEASE_PIN_TOKEN:-}" == github_pat_* ]] || {
    echo "pin-release: --pr requires RELEASE_PIN_TOKEN, a fine-grained PAT with Contents and Pull requests write on this repository; GITHUB_TOKEN cannot trigger PR CI" >&2
    exit 1
  }
fi
export GH_TOKEN="$RELEASE_PIN_TOKEN"
export GH_HOST=github.com
repo="${GH_REPO:-$(gh repo view --json nameWithOwner -q .nameWithOwner)}"
# Bind API and Git publication to the same repository, before any Git network operation.
[[ "$repo" =~ ^[A-Za-z0-9-]+/[A-Za-z0-9_.-]+$ ]] || {
  echo "pin-release: expected GH_REPO=OWNER/REPO on github.com" >&2; exit 1;
}
pin_repo="$repo"
remote_url="https://github.com/$repo.git"
origin="$(git config --get-all remote.origin.url || true)"
[[ "$origin" == "$remote_url" || "$origin" == "${remote_url%.git}" ]] || {
  echo "pin-release: origin must be credential-free HTTPS for GH_REPO on github.com; SSH, embedded credentials and other repositories are refused" >&2
  exit 1
}
# A URL rewrite could silently select SSH or another endpoint even for an explicit HTTPS
# URL. Scoped credential/HTTP settings could override the transport policy below. Refuse them
# rather than allowing ambient credentials to acquire publication authority.
if git config --get-regexp '^url\..*\.(insteadof|pushinsteadof)$|^credential\..*\.|^http\..*\.' >/dev/null; then
  echo "pin-release: URL rewrites or scoped credential/HTTP settings are configured; use a clean checkout for PAT-only publication" >&2
  exit 1
fi
branch="release/pin-v$version"
remote_git() {
  GIT_TERMINAL_PROMPT=0 GIT_ASKPASS=false git \
    -c protocol.allow=never -c protocol.https.allow=always -c http.followRedirects=false \
    -c http.extraheader= -c credential.helper= \
    -c 'credential.helper=!f() { echo username=x-access-token; echo password=$RELEASE_PIN_TOKEN; }; f' "$@"
}

# --state all prevents recreating a closed PR. A racing creator is re-read once on failure.
find_pr() {
  gh pr list --repo "$repo" --head "$branch" --state all \
    --json url,state,headRefOid,baseRefName --limit 2
}
pr_result() {
  python3 - "$1" "$2" <<'PYPR'
import json, sys
rows = json.loads(sys.argv[1])
if (len(rows) != 1 or rows[0]['state'] != 'OPEN'
        or rows[0]['baseRefName'] != 'main' or rows[0]['headRefOid'] != sys.argv[2]):
    sys.exit('pin-release: existing PR is closed, ambiguous or has another base/head; review it by hand')
print('pin-release: pin PR awaiting CI and human merge: ' + rows[0]['url'])
PYPR
}

require_upgrade() {
  python3 - "$1" "$version" <<'PYORDER'
import re, sys
def order(version):
    match = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:-rc\.(\d+))?", version)
    if not match:
        sys.exit('pin-release: main has an invalid release pin; review it by hand')
    major, minor, patch, rc = match.groups()
    return (int(major), int(minor), int(patch), rc is None, int(rc or 0))
if order(sys.argv[1]) > order(sys.argv[2]):
    sys.exit('pin-release: main pins newer af %s; refusing downgrade to %s'
             % (sys.argv[1], sys.argv[2]))
PYORDER
}

commit_refresh() {
  local base="$1" commit
  refresh
  commit="$("${prepare[@]}" --commit "$base" "$version" "${pin_paths[@]}")"
  require_pin_changes
  [[ "$(git rev-parse HEAD)" == "$base" ]] && ! git symbolic-ref -q HEAD || {
    echo "pin-release: checkout changed during commit preparation" >&2; exit 1;
  }
  # The files already match the commit. Advance detached HEAD and its index
  # without rewriting any working-tree files or staging an intermediate edit.
  git reset -q --mixed "$commit"
  [[ -z "$(working_status)" ]] || { echo "pin-release: checkout changed during commit" >&2; exit 1; }
}

# A dirty automated retry is only admissible on the detached main snapshot
# selected by the prior invocation. Verify and finish it before switching tips.
resumed_base=""
if [[ -n "$status" ]]; then
  resumed_base="$(git rev-parse --verify HEAD)"
  if git symbolic-ref -q HEAD || [[ "$(git rev-parse --verify origin/main)" != "$resumed_base" ]]; then
    echo "pin-release: the working tree is not clean on the detached main snapshot" >&2
    exit 1
  fi
  require_upgrade "$(git show "$resumed_base:$lock" | pinned /dev/fd/3)"
  commit_refresh "$resumed_base"
fi

for attempt in 1 2 3; do
  remote_git fetch -q "$remote_url" refs/heads/main:refs/remotes/origin/main
  base="$(git rev-parse origin/main)"
  if [[ "$resumed_base" != "$base" ]]; then
    git checkout -q --detach "$base"
    resumed_base=""
  fi
  if [[ -z "$resumed_base" && "$(pinned)" == "$version" ]]; then
    # Even the idempotent path verifies every signed target digest.
    "${prepare[@]}" "$version" --repo "$pin_repo" --check
    echo "pin-release: $lock on main already pins af $version"
    exit 0
  fi
  if [[ -z "$resumed_base" ]]; then
    require_upgrade "$(pinned)"
  fi
  prs="$(find_pr)" || { echo "pin-release: cannot inspect pin PRs; repository is not pinned" >&2; exit 1; }
  existing="$(remote_git ls-remote --heads "$remote_url" "refs/heads/$branch")"
  if [[ -n "$existing" ]]; then
    remote_git fetch -q "$remote_url" "refs/heads/$branch"
    git checkout -q --detach FETCH_HEAD
    [[ "$(git show -s --format=%P HEAD)" == "$base" ]] || {
      echo "pin-release: existing $branch is not based on current main; review/rebase its PR by hand; repository is not pinned" >&2
      exit 1
    }
    [[ "$(git diff --name-status --no-renames "$base" HEAD)" == "$commit_changes" &&
        -z "$(git diff --summary "$base" HEAD -- "$lock")" ]] || {
      echo "pin-release: existing branch is not pin-only" >&2; exit 1;
    }
    python3 -I scripts/af-pin.py --only-pin-moved "$base" "$version"
    # A branch is reusable only if its bytes equal a fresh signed release refresh, not
    # merely because its digests look well-formed. Do not repair or rewrite a published ref.
    if ! "${prepare[@]}" "$version" --repo "$pin_repo" --check-exact; then
      echo "pin-release: existing branch does not match the signed release refresh; review by hand; repository is not pinned" >&2
      exit 1
    fi
    [[ -z "$(git status --porcelain)" ]] || {
      echo "pin-release: existing branch does not match the signed release refresh; review by hand; repository is not pinned" >&2
      exit 1
    }
  else
    [[ "$prs" == '[]' ]] || { echo "pin-release: a pin PR already exists without its branch; review it by hand" >&2; exit 1; }
    if [[ -z "$resumed_base" ]]; then
      commit_refresh "$base"
    fi
    resumed_base=""
    remote_git fetch -q "$remote_url" refs/heads/main:refs/remotes/origin/main
    if [[ "$(git rev-parse origin/main)" != "$base" ]]; then
      echo "pin-release: main moved during attempt $attempt; starting over" >&2
      continue
    fi
    # The pin branch is the only authorized ref, even with ambient push.followTags=true.
    if ! remote_git push --no-follow-tags -q "$remote_url" "HEAD:refs/heads/$branch"; then
      echo "pin-release: pin branch push refused; repository is not pinned; rerun to inspect a racing creator" >&2
      exit 1
    fi
  fi
  # Main may have advanced while the branch push was in flight. Keep the single branch
  # for human review, but do not open a PR pretending it was prepared on the new main.
  remote_git fetch -q "$remote_url" refs/heads/main:refs/remotes/origin/main
  [[ "$(git rev-parse origin/main)" == "$base" ]] || {
    echo "pin-release: main moved after branch publication; review/rebase $branch by hand; repository is not pinned" >&2
    exit 1
  }
  head="$(git rev-parse HEAD)"
  if [[ "$prs" != '[]' ]]; then
    pr_result "$prs" "$head"
    exit $?
  fi
  body="Pin af $version using the published release's signed archive digests.

The refresh changes .af/af.lock's [af] and [af.digests] tables and adds the original signed checksum evidence for releases that require it. The refresh and only-pin-moved checks passed. The complete diff changes only this release pin, so default fast validation (functional, e2e, uix) applies. Perf-class validation is NOT RUN under fast; the separate Performance measurement retains its normal policy. Human merge after CI is required; publication alone has not pinned the repository.

<!-- af-pr-lines:v1 -->
<!-- /af-pr-lines -->"
  if ! gh pr create --repo "$repo" --base main --head "$branch" \
      --title "Pin af $version in .af/af.lock" --body "$body"; then
    prs="$(find_pr)" || { echo "pin-release: cannot create or inspect CI-triggering PR; repository is not pinned" >&2; exit 1; }
    if [[ "$prs" == '[]' ]]; then
      echo "pin-release: cannot create CI-triggering PR; check RELEASE_PIN_TOKEN permissions; repository is not pinned (branch retained for retry)" >&2
      exit 1
    fi
  else
    prs="$(find_pr)"
  fi
  pr_result "$prs" "$head"
  exit $?
done
echo "pin-release: main kept moving after three attempts; nothing published; repository is not pinned" >&2
exit 1
