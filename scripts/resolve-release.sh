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

duplicate_intent_trigger=false
intent_id=""
reuse_attested=false
attested_run_id=""
attested_artifact_run_id=""
attested_target_digests=""
queue_script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/release-queue.py"
resolve_lease_file=""

queue_cmd() {
  local queue_token="${AF_RELEASE_APP_TOKEN:-${GH_TOKEN:-}}"
  GH_TOKEN="$queue_token" python3 -I "$queue_script" --repo "${GH_REPO:-${GITHUB_REPOSITORY:-}}" "$@"
}

release_resolve_lease() {
  if [[ -n "$resolve_lease_file" && -f "$resolve_lease_file" ]]; then
    queue_cmd release-lease --lease-file "$resolve_lease_file" >/dev/null 2>&1 || true
    rm -f "$resolve_lease_file"
    resolve_lease_file=""
  fi
}
trap release_resolve_lease EXIT

acquire_resolve_lease() {
  [[ "${AF_ENABLE_DURABLE_RELEASE_QUEUE:-false}" == "true" && -n "$intent_id" && "$duplicate_intent_trigger" != "true" ]] || return 0
  if [[ -n "$resolve_lease_file" && -f "$resolve_lease_file" ]]; then
    return 0
  fi
  resolve_lease_file="$(mktemp)"
  chmod 600 "$resolve_lease_file"
  queue_cmd acquire-lease \
    --holder-id "release-resolve-${GITHUB_RUN_ID:-0}-${GITHUB_RUN_ATTEMPT:-1}" \
    --intent-id "$intent_id" \
    --lease-file "$resolve_lease_file" >/dev/null
}

dedup_release_intent() {
  local trigger_event="$1"
  [[ "${AF_ENABLE_DURABLE_RELEASE_QUEUE:-false}" == "true" ]] || return 0
  local dedup_out
  dedup_out="$(mktemp)"
  queue_cmd dedup-trigger \
    --tag "$candidate" --sha "$head" --run-id "${GITHUB_RUN_ID:-0}" \
    --event "$trigger_event" --version "$version" --github-output "$dedup_out" >/dev/null
  duplicate_intent_trigger="$(sed -n 's/^duplicate_intent_trigger=//p' "$dedup_out" | tail -1)"
  intent_id="$(sed -n 's/^intent_id=//p' "$dedup_out" | tail -1)"
  rm -f "$dedup_out"
  [[ "$duplicate_intent_trigger" == "true" ]] || duplicate_intent_trigger=false
}

push_tag_ref() {
  local ref="refs/tags/$candidate"
  if [[ -n "${AF_RELEASE_APP_TOKEN:-}" ]]; then
    [[ "$AF_RELEASE_APP_TOKEN" == ghs_* ]] || {
      echo "resolve-release: AF_RELEASE_APP_TOKEN must be a GitHub App installation token (ghs_*)" >&2
      return 1
    }
    if [[ -n "${GITHUB_TOKEN:-}" && "$AF_RELEASE_APP_TOKEN" == "$GITHUB_TOKEN" ]]; then
      echo "resolve-release: AF_RELEASE_APP_TOKEN must not be GITHUB_TOKEN" >&2
      return 1
    fi
    local repo="${GH_REPO:-${GITHUB_REPOSITORY:-}}"
    local origin_url
    origin_url="$(git config --get remote.origin.url || true)"
    if [[ "$origin_url" == "https://github.com/$repo.git" || "$origin_url" == "https://github.com/$repo" ]]; then
      GIT_TERMINAL_PROMPT=0 GIT_ASKPASS=false git \
        -c protocol.allow=never -c protocol.https.allow=always -c http.followRedirects=false \
        -c http.extraheader= -c credential.helper= \
        -c 'credential.helper=!f() { echo username=x-access-token; echo password=$AF_RELEASE_APP_TOKEN; }; f' \
        push "https://github.com/$repo.git" "$ref"
      return $?
    fi
  fi
  git push origin "$ref"
}

if [[ "$GITHUB_REF_TYPE" == tag ]]; then
  tag="$GITHUB_REF_NAME"
  [[ "$tag" == "$candidate" ]] || { echo "tag $tag does not match version $version" >&2; exit 1; }
  check_release_source
  dedup_release_intent push_tag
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
      # Claim durable intent BEFORE pushing the tag so an App-authenticated tag push
      # cannot race ahead and create a competing authoritative run.
      dedup_release_intent push_main
      if [[ "$duplicate_intent_trigger" == "true" ]]; then
        tag="$candidate"
        remote="$head"
      else
        git config user.name "github-actions[bot]"
        git config user.email "41898282+github-actions[bot]@users.noreply.github.com"
        mkdir -p target/release-tests
        python3 "$policy" prepare "$head" "$version" target/release-tests/binding.json
        git tag -a "$candidate" -F target/release-tests/binding.json "$head"
        acquire_resolve_lease
        if [[ -n "$resolve_lease_file" ]]; then
          queue_cmd mark-operation --lease-file "$resolve_lease_file" --effect tag --status in_progress >/dev/null
        fi
        if push_tag_ref; then
          remote="$head"
        else
          # A concurrent creator may have won. Never force or silently swallow a network error.
          remote="$(remote_commit)"
          [[ -n "$remote" ]] || { echo "tag push failed and no remote tag exists" >&2; exit 1; }
        fi
      fi
    elif [[ "$remote" == "$head" ]]; then
      dedup_release_intent push_main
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
if [[ -n "$tag" && "$duplicate_intent_trigger" != "true" && "${AF_ENABLE_DURABLE_RELEASE_QUEUE:-false}" == "true" && -n "$intent_id" ]]; then
  acquire_resolve_lease
  queue_cmd mark-operation --lease-file "$resolve_lease_file" --effect tag --status completed --sha "$head" >/dev/null
  queue_cmd transition --lease-file "$resolve_lease_file" --state Qualifying --peeled-tag-sha "$head" --landed-sha "$head" --note "tag $tag confirmed" >/dev/null
  release_resolve_lease
fi
prerelease=false
[[ "$version" == *-* ]] && prerelease=true
mkdir -p target/release-tests
python3 "$policy" resolve "$head" "$version" "$tag" target/release-tests/plan.json
if [[ -n "$tag" && "$duplicate_intent_trigger" != "true" &&
      "${AF_ENABLE_EXACT_SHA_REUSE:-false}" == "true" &&
      -n "${AF_RELEASE_ATTESTATION_FILE:-}" && -n "${AF_RELEASE_ATTESTATION_SIG:-}" &&
      -n "${AF_RELEASE_TAG_BINDING_FILE:-}" ]]; then
  attest_script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/release-attestation.py"
  attest_pubkey="${AF_RELEASE_ATTESTATION_PUBKEY:-}"
  attest_pubkey_tmp=""
  if [[ -z "$attest_pubkey" && -f crates/af/keys/attestation.pub ]]; then
    attest_pubkey="crates/af/keys/attestation.pub"
  elif [[ -z "$attest_pubkey" && -n "${AF_ATTESTATION_PUBLIC_KEY:-}" ]]; then
    attest_pubkey_tmp="$(mktemp)"
    chmod 600 "$attest_pubkey_tmp"
    printf '%s\n' "$AF_ATTESTATION_PUBLIC_KEY" > "$attest_pubkey_tmp"
    attest_pubkey="$attest_pubkey_tmp"
  fi
  if [[ -n "$attest_pubkey" ]]; then
    attest_out="$(mktemp)"
    python3 -I "$attest_script" verify \
      --attestation "$AF_RELEASE_ATTESTATION_FILE" \
      --signature "$AF_RELEASE_ATTESTATION_SIG" \
      --public-key "$attest_pubkey" \
      --remote-tag-binding "$AF_RELEASE_TAG_BINDING_FILE" \
      --final-tagged-plan target/release-tests/plan.json \
      --repository "${GH_REPO:-${GITHUB_REPOSITORY:-}}" \
      --trusted-orchestration-sha "${AF_TRUSTED_ORCHESTRATION_SHA:-$head}" \
      --min-revocation-epoch "${AF_ATTESTATION_REVOCATION_EPOCH:-1}" \
      --github-output "$attest_out" >/dev/null || true
    reuse_attested="$(sed -n 's/^reuse_attested=//p' "$attest_out" | tail -1)"
    attested_run_id="$(sed -n 's/^attested_run_id=//p' "$attest_out" | tail -1)"
    rm -f "$attest_out"
  fi
  [[ -n "$attest_pubkey_tmp" ]] && rm -f "$attest_pubkey_tmp"
  if [[ "$reuse_attested" == "true" ]]; then
    [[ "$AF_RELEASE_ATTESTATION_FILE" -ef target/release-tests/attestation.json ]] || \
      cp -f "$AF_RELEASE_ATTESTATION_FILE" target/release-tests/attestation.json
    [[ "$AF_RELEASE_ATTESTATION_SIG" -ef target/release-tests/attestation.json.minisig ]] || \
      cp -f "$AF_RELEASE_ATTESTATION_SIG" target/release-tests/attestation.json.minisig
    attested_artifact_run_id="$attested_run_id"
    attested_target_digests="$(python3 -I -B - target/release-tests/attestation.json <<'PYDIGESTS'
import json, sys
from pathlib import Path

stmt = json.loads(Path(sys.argv[1]).read_text(encoding='utf-8'))
print(json.dumps({a['target']: a['tarball_sha256'] for a in stmt['artifacts']}, sort_keys=True, separators=(',', ':')))
PYDIGESTS
)"
  else
    reuse_attested=false
    attested_run_id=""
    attested_artifact_run_id=""
    attested_target_digests=""
  fi
fi
{
  echo "tag=$tag"
  echo "version=$version"
  echo "prerelease=$prerelease"
  echo "intent_id=$intent_id"
  echo "duplicate_intent_trigger=$duplicate_intent_trigger"
  echo "reuse_attested=$reuse_attested"
  echo "attested_run_id=$attested_run_id"
  echo "attested_artifact_run_id=$attested_artifact_run_id"
  echo "attested_target_digests=$attested_target_digests"
} >> "$GITHUB_OUTPUT"
