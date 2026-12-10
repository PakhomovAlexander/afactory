#!/usr/bin/env python3
"""Inspect and validate local AFL Improvement Proposal records."""

import argparse
import hashlib
import json
import re
import sys
from datetime import date
from pathlib import Path


SCHEMA = "aflip-registry/1"
KINDS = {"process", "language", "tooling", "package"}
STATUSES = {"draft", "review", "deferred", "accepted", "rejected", "withdrawn", "superseded"}
APPROVED = {"accepted", "superseded"}
FIELDS = {
    "schema", "id", "title", "kind", "status", "steward", "next_action",
    "requires", "supersedes", "review", "decision", "availability",
}
SUMMARY = (
    "id", "title", "kind", "status", "steward", "next_action",
    "availability", "subject_sha256", "requires", "supersedes",
)
ID = re.compile(r"AFLIP-(\d{4}-\d{2}-\d{2})-[a-z0-9]+(?:-[a-z0-9]+)*", re.ASCII)


def unique_keys(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"duplicate JSON key {key!r}")
        obj[key] = value
    return obj


def fields(obj, required, label):
    if not isinstance(obj, dict):
        raise ValueError(f"{label} must be an object")
    missing = set(required) - obj.keys()
    extra = obj.keys() - set(required)
    if missing or extra:
        raise ValueError(f"{label} fields: missing {sorted(missing)}, unexpected {sorted(extra)}")


def text(value, label):
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{label} must be a nonempty string")
    return value


def identifiers(values, label):
    if not isinstance(values, list):
        raise ValueError(f"{label} must be an array of AFLIP IDs")
    for item in values:
        if not ID.fullmatch(text(item, label)):
            raise ValueError(f"invalid ID {item!r} in {label}")
    if len(set(values)) != len(values):
        raise ValueError(f"duplicate ID in {label}")


def subject_file(directory, name):
    path = directory / name
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"{name} must be a regular file in the proposal directory")
    return path.read_bytes()


def validate_authorship(record, digest):
    status = record["status"]
    review, decision = record["review"], record["decision"]
    if review is not None:
        fields(review, {"subject_sha256", "terra", "kimi", "evaluation"}, "review")
        for key in ("terra", "kimi", "evaluation"):
            text(review[key], f"review.{key}")
        if review["terra"] == review["kimi"]:
            raise ValueError("review.terra and review.kimi must identify distinct challenges")
        if review["evaluation"] in {review["terra"], review["kimi"]}:
            raise ValueError("the final evaluation must be distinct from both challenges")
        if review["subject_sha256"] != digest:
            raise ValueError("review.subject_sha256 must match the exact proposal.md bytes")
    if status in APPROVED and review is None:
        raise ValueError(f"{status} requires completed review")
    if status in {"draft", "review"}:
        if decision is not None:
            raise ValueError(f"{status} requires a null decision")
        return
    fields(decision, {"disposition", "by", "subject_sha256", "evidence", "reason"}, "decision")
    for key in ("by", "evidence", "reason"):
        text(decision[key], f"decision.{key}")
    if decision["subject_sha256"] != digest:
        raise ValueError("decision.subject_sha256 must match the exact proposal.md bytes")
    expected = "accepted" if status in APPROVED else status
    if decision["disposition"] != expected:
        raise ValueError(f"{status} requires decision.disposition {expected!r}")


def read_proposal(directory):
    if directory.is_symlink():
        raise ValueError("proposal directory must not be a symlink")
    record = json.loads(subject_file(directory, "record.json").decode("utf-8"), object_pairs_hook=unique_keys)
    fields(record, FIELDS, "record")
    if record["schema"] != "aflip/1":
        raise ValueError("expected record schema aflip/1")
    proposal_id = text(record["id"], "id")
    match = ID.fullmatch(proposal_id)
    if not match or proposal_id != f"AFLIP-{directory.name}":
        raise ValueError("id must be AFLIP- followed by the YYYY-MM-DD-topic directory name")
    date.fromisoformat(match[1])
    for key in ("title", "kind", "status", "steward", "next_action"):
        text(record[key], key)
    if record["kind"] not in KINDS or record["status"] not in STATUSES:
        raise ValueError(f"unknown kind {record['kind']!r} or status {record['status']!r}")
    for key in ("requires", "supersedes"):
        identifiers(record[key], key)
        if proposal_id in record[key]:
            raise ValueError(f"proposal includes itself in {key}")
    source = subject_file(directory, "proposal.md")
    body = source.decode("utf-8")
    expected = [
        f"# {proposal_id} — {record['title']}", "", f"Kind: {record['kind']}",
        "Requires: " + (", ".join(record["requires"]) or "none"),
        "Supersedes: " + (", ".join(record["supersedes"]) or "none"),
    ]
    if body.splitlines()[:5] != expected:
        raise ValueError("proposal.md header must match id, title, kind, requires and supersedes")
    digest = "sha256:" + hashlib.sha256(source).hexdigest()
    validate_authorship(record, digest)
    availability = record["availability"]
    if not isinstance(availability, list):
        raise ValueError("availability must be an array")
    if availability and record["status"] not in APPROVED:
        raise ValueError("recording availability requires an accepted design")
    seen = set()
    for claim in availability:
        fields(claim, {"surface", "version", "scope", "evidence"}, "availability entry")
        for key, value in claim.items():
            text(value, f"availability.{key}")
        identity = (claim["surface"], claim["version"], claim["scope"])
        if identity in seen:
            raise ValueError(f"duplicate availability claim {identity}")
        seen.add(identity)
    return {**record, "subject_sha256": digest, "body": body}


def check_relations(records, relation):
    # Count prerequisites, then remove them in dependency order.
    counts = {}
    users = {key: [] for key in records}
    for key, item in records.items():
        counts[key] = len(item[relation])
        for target in item[relation]:
            if target not in records:
                raise ValueError(f"{key} has unknown {relation} target {target}")
            if relation == "requires" and item["status"] in APPROVED and records[target]["status"] not in APPROVED:
                raise ValueError(f"{key} requires {target}, which has no accepted decision")
            users[target].append(key)
    ready = [key for key, count in counts.items() if count == 0]
    while ready:
        for user in users[ready.pop()]:
            counts[user] -= 1
            if counts[user] == 0:
                ready.append(user)
    blocked = [key for key, count in counts.items() if count]
    if blocked:
        raise ValueError(f"cycle in {relation} prevents resolving {', '.join(blocked)}")
    if relation == "supersedes":
        for key, item in records.items():
            successors = [user for user in users[key] if records[user]["status"] in APPROVED]
            if item["status"] == "superseded":
                if len(successors) != 1:
                    raise ValueError(f"{key} requires exactly one accepted full successor, found {successors}")
            elif successors:
                raise ValueError(f"{key} must be marked superseded alongside its accepted successor {successors[0]}")


def load(root):
    if root.is_symlink() or not root.is_dir():
        raise ValueError(f"missing or invalid proposals directory: {root}")
    records = {}
    for directory in sorted(root.iterdir()):
        if not directory.is_dir() and not directory.is_symlink():
            continue
        try:
            item = read_proposal(directory)
        except (OSError, ValueError) as exc:
            raise ValueError(f"{directory.name}: {exc}") from exc
        if item["id"] in records:
            raise ValueError(f"duplicate proposal ID {item['id']}")
        records[item["id"]] = item
    for relation in ("requires", "supersedes"):
        check_relations(records, relation)
    return records


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("list", "show", "check"):
        cmd = commands.add_parser(name)
        cmd.add_argument("--json", action="store_true")
        if name == "list":
            cmd.add_argument("--status", choices=sorted(STATUSES))
        if name == "show":
            cmd.add_argument("id", metavar="ID")
    args = parser.parse_args()
    try:
        records = load(Path(__file__).resolve().parent / "proposals")
        if args.command == "list":
            rows = [{k: v[k] for k in SUMMARY} for v in records.values()
                    if args.status is None or v["status"] == args.status]
            payload = {"proposals": rows}
            human = "\n".join(f"{p['id']}  [{p['status']}]  {p['title']}" for p in rows)
        elif args.command == "show":
            if args.id not in records:
                raise ValueError(f"unknown AFLIP ID {args.id!r}")
            row = records[args.id]
            payload = {"proposal": row}
            lines = [
                f"Status        {row['status']}",
                f"Steward       {row['steward']}",
                f"Next action   {row['next_action']}",
                f"Subject       {row['subject_sha256']}",
            ]
            if row["availability"]:
                for claim in row["availability"]:
                    lines.append(f"Available     {claim['surface']} · {claim['version']} · {claim['scope']} · {claim['evidence']}")
            else:
                lines.append("Availability  No release or activation recorded")
            human = "\n".join(lines) + "\n\n" + row["body"]
        else:
            payload = {"count": len(records)}
            human = f"Validated {len(records)} proposal(s)."
    except (OSError, ValueError) as exc:
        if args.json:
            print(json.dumps({"schema": SCHEMA, "ok": False, "error": str(exc)}))
        else:
            print(f"AFLIP registry: {exc}", file=sys.stderr)
        return 1
    print(json.dumps({"schema": SCHEMA, "ok": True, **payload}) if args.json else human)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
