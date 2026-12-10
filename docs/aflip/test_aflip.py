"""Run public registry commands against isolated proposal fixtures."""

import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class RegistryTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.script = self.root / "aflip.py"
        shutil.copyfile(Path(__file__).with_name("aflip.py"), self.script)

    def cli(self, *args, error=None):
        result = subprocess.run(
            [sys.executable, "-I", self.script, *args, "--json"],
            capture_output=True, text=True, cwd=self.root, check=False,
        )
        self.assertEqual(result.returncode, 0 if error is None else 1, result.stdout + result.stderr)
        doc = json.loads(result.stdout)
        self.assertEqual(doc["schema"], "aflip-registry/1")
        self.assertIs(doc["ok"], error is None)
        if error is not None:
            self.assertEqual(set(doc), {"schema", "ok", "error"})
            self.assertIn(error, doc["error"])
        return doc

    def directory(self, record):
        return self.root / "proposals" / record["id"].removeprefix("AFLIP-")

    def save(self, record):
        (self.directory(record) / "record.json").write_text(json.dumps(record), encoding="utf-8")

    def create(self, slug, status="draft", supersedes=()):
        name = f"AFLIP-2026-12-09-{slug}"
        r = dict(schema="aflip/1", id=name, title=slug, kind="language", status=status,
                 steward="fixture author", next_action="inspect", requires=[],
                 supersedes=list(supersedes), review=None, decision=None, availability=[])
        directory = self.directory(r)
        directory.mkdir(parents=True)
        body = (f"# {name} — {slug}\n\nKind: language\nRequires: none\n"
                f"Supersedes: {', '.join(supersedes) or 'none'}\n\nFixture behavior.\n").encode()
        (directory / "proposal.md").write_bytes(body)
        if status in {"accepted", "superseded"}:
            digest = "sha256:" + hashlib.sha256(body).hexdigest()
            r["review"] = dict(subject_sha256=digest, terra="fixture/terra", kimi="fixture/kimi",
                               evaluation="fixture/evaluation")
            r["decision"] = dict(disposition="accepted", by="fixture editor", subject_sha256=digest,
                                 evidence="fixture/decision", reason="fixture evidence reviewed")
        self.save(r)
        return r

    def test_cold_reader_discovers_drafts_and_opens_exact_subject(self):
        second = self.create("second")
        first = self.create("first")
        self.assertEqual(self.cli("check")["count"], 2)
        summaries = self.cli("list", "--status", "draft")["proposals"]
        self.assertEqual([p["id"] for p in summaries], [first["id"], second["id"]])
        self.assertEqual(self.cli("list", "--status", "accepted")["proposals"], [])
        p = self.cli("show", first["id"])["proposal"]
        self.assertEqual(p["status"], "draft")
        self.assertEqual(p["subject_sha256"], "sha256:" + hashlib.sha256(p["body"].encode()).hexdigest())
        self.assertEqual(summaries[0]["subject_sha256"], p["subject_sha256"])
        self.cli("show", "AFLIP-2026-12-09-absent", error="unknown AFLIP ID")

    def test_template_intake(self):
        proposal_id = "AFLIP-2026-12-10-example-diagnostic"
        title = "Improve the example diagnostic"
        directory = self.root / "proposals" / proposal_id.removeprefix("AFLIP-")
        directory.mkdir(parents=True)
        template = Path(__file__).with_name("template")
        for name in ("proposal.md", "record.json"):
            shutil.copyfile(template / name, directory / name)
        record = json.loads((directory / "record.json").read_text(encoding="utf-8"))
        record.update(id=proposal_id, title=title, steward="fixture author",
                      next_action="Compare the current and proposed message.")
        self.save(record)
        proposal = directory / "proposal.md"
        body = proposal.read_text(encoding="utf-8")
        body = body.replace("AFLIP-YYYY-MM-DD-your-topic — Proposal title",
                            f"{proposal_id} — {title}", 1)
        sections = body.split("\n## ")
        example_paragraphs = (
            "In the 1.0 example CLI, `example --count -1` fails without naming the argument.",
            "Name `--count` and say it requires a nonnegative integer.",
            "Expect `example --count 0` to succeed and `example --count -1` to name the argument.",
            "Record the CLI version and its diagnostic test when released.",
            "The generic error is shorter. Test whether naming the argument aids repair.",
        )
        self.assertEqual(len(sections) - 1, len(example_paragraphs))
        body = "\n## ".join([
            sections[0],
            *(f"{section.splitlines()[0]}\n\n{paragraph}\n"
              for section, paragraph in zip(sections[1:], example_paragraphs)),
        ])
        proposal.write_text(body, encoding="utf-8")
        self.assertEqual(self.cli("check")["count"], 1)
        self.assertEqual(self.cli("list", "--status", "draft")["proposals"][0]["id"], proposal_id)
        opened = self.cli("show", proposal_id)["proposal"]
        self.assertEqual(opened["body"], body)
        self.assertEqual(opened["next_action"], record["next_action"])
        self.assertIsNone(opened["review"])
        self.assertIsNone(opened["decision"])
        self.assertEqual(opened["availability"], [])

    def test_accepted_design_and_scoped_release_evidence(self):
        r = self.create("typed", "accepted")
        self.assertEqual(self.cli("show", r["id"])["proposal"]["availability"], [])
        r["availability"] = [
            dict(surface="simulator", version="1.2.0", scope="offline", evidence="fixture/sim"),
            dict(surface="runtime", version="1.2.0", scope="local connector", evidence="fixture/live"),
        ]
        self.save(r)
        self.assertEqual(self.cli("list")["proposals"][0]["availability"], r["availability"])
        draft = self.create("draft-with-claim")
        draft["availability"] = r["availability"]
        self.save(draft)
        self.cli("check", error="availability requires an accepted design")

    def test_edited_body_invalidates_review_then_decision(self):
        r = self.create("altered", "accepted")
        body = self.directory(r) / "proposal.md"
        updated = body.read_bytes() + b"Changed semantics.\n"
        body.write_bytes(updated)
        self.cli("check", error="review.subject_sha256")
        r["review"]["subject_sha256"] = "sha256:" + hashlib.sha256(updated).hexdigest()
        self.save(r)
        self.cli("check", error="decision.subject_sha256")

    def test_acceptance_requires_distinct_review_references(self):
        r = self.create("challenges", "accepted")
        r["review"]["kimi"] = r["review"]["terra"]
        self.save(r)
        self.cli("check", error="distinct challenges")
        r["review"]["kimi"] = "fixture/kimi"
        r["review"]["evaluation"] = r["review"]["kimi"]
        self.save(r)
        self.cli("check", error="final evaluation must be distinct")
        del r["review"]["kimi"]
        self.save(r)
        self.cli("check", error="kimi")
        r["review"] = None
        self.save(r)
        self.cli("check", error="requires completed review")

    def test_supersession_requires_reciprocal_status_and_one_successor(self):
        first = self.create("old", "accepted")
        first["availability"] = [
            dict(surface="simulator", version="1.2.0", scope="offline", evidence="fixture/sim"),
        ]
        self.save(first)
        successor = self.create("next", "accepted", supersedes=[first["id"]])
        self.cli("check", error="must be marked superseded")
        first["status"] = "superseded"
        self.save(first)
        self.assertEqual(self.cli("check")["count"], 2)
        predecessor = self.cli("show", first["id"])["proposal"]
        self.assertEqual(predecessor["decision"], first["decision"])
        self.assertEqual(predecessor["availability"], first["availability"])
        fork = self.create("fork", "accepted", supersedes=[first["id"]])
        self.cli("check", error="exactly one accepted full successor")
        shutil.rmtree(self.directory(fork))
        shutil.rmtree(self.directory(successor))
        self.cli("check", error="exactly one accepted full successor")


if __name__ == "__main__":
    unittest.main()
