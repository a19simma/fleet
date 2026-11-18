"""Checks on release.yml: publishing gates and job permissions."""

import json
import os
import re
import pathlib
import subprocess
import tempfile
import unittest

WORKFLOW = pathlib.Path(__file__).resolve().parents[1] / "workflows" / "release.yml"
PUSH_TAG = "github.event_name == 'push' && github.ref_type == 'tag'"
FORGEJO = WORKFLOW.parents[2] / ".forgejo" / "workflows" / "release.yml"
RUNNER_SERVER_URL = "http://forgejo:3000"
PUBLIC_BASE = "https://git.simonmalm.com/simon/fleet-releases/releases/download/v0.5.1"
EXPR = re.compile(r"\$\{\{\s*(.*?)\s*\}\}")


def load(path=WORKFLOW):
    out = subprocess.run(
        [
            "ruby",
            "-ryaml",
            "-rjson",
            "-e",
            "puts JSON.generate(YAML.load_file(ARGV[0]))",
            str(path),
        ],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    return json.loads(out.stdout)


class ReleaseWorkflow(unittest.TestCase):
    def setUp(self):
        self.doc = load()
        self.jobs = self.doc["jobs"]

    def test_signing_job_runs_only_on_a_tag_push(self):
        cond = self.jobs["sign-update-manifest"]["if"]
        self.assertIn(PUSH_TAG, cond)

    def test_publishing_output_excludes_dispatch(self):
        publishing = self.jobs["plan"]["outputs"]["publishing"]
        self.assertIn(PUSH_TAG, publishing)

    def test_host_and_signing_depend_on_publishing(self):
        for name in ("host", "sign-update-manifest"):
            cond = self.jobs[name]["if"]
            self.assertIn("needs.plan.outputs.publishing == 'true'", cond)

    def test_dry_run_job_is_read_only(self):
        perms = self.jobs["update-manifest-dry-run"].get("permissions")
        self.assertEqual(perms, {"contents": "read"})

    def test_signing_job_declares_its_own_permissions(self):
        perms = self.jobs["sign-update-manifest"].get("permissions")
        self.assertEqual(perms, {"contents": "write"})

    def test_host_creates_the_release_as_a_draft(self):
        steps = self.jobs["host"]["steps"]
        create = [s for s in steps if s.get("name") == "Create GitHub Release"]
        self.assertEqual(len(create), 1)
        self.assertIn("gh release create", create[0]["run"])
        self.assertIn("--draft", create[0]["run"])

    def test_only_tag_push_reaches_publish(self):
        job = self.jobs["publish-release"]
        self.assertIn(PUSH_TAG, job["if"])
        self.assertIn("needs.sign-update-manifest.result == 'success'", job["if"])
        self.assertIn("sign-update-manifest", job["needs"])
        self.assertIn("--draft=false", json.dumps(job["steps"]))

    def test_nothing_else_publishes_the_release(self):
        for name, job in self.jobs.items():
            text = json.dumps(job.get("steps", []))
            if name != "publish-release":
                self.assertNotIn("--draft=false", text, name)
                self.assertNotIn("release edit", text, name)

    def test_signing_secrets_appear_only_in_the_sign_step(self):
        holders = []
        for name, job in self.jobs.items():
            self.assertNotIn("secrets.FLEET_UPDATE", json.dumps(job.get("env", {})), name)
            for step in job.get("steps", []):
                if "secrets.FLEET_UPDATE" in json.dumps(step):
                    holders.append((name, step.get("name")))
        self.assertEqual(holders, [("sign-update-manifest", "Sign")])
        self.assertNotIn("secrets.FLEET_UPDATE", json.dumps(
            {k: v for k, v in self.doc.items() if k != "jobs"}
        ))

    def test_signing_runs_after_repack_and_before_upload(self):
        names = [s.get("name") for s in self.jobs["sign-update-manifest"]["steps"]]
        order = ["Repack the archives", "Write the manifest", "Sign", "Upload repacked archives, manifest and signature"]
        idx = [names.index(n) for n in order]
        self.assertEqual(idx, sorted(idx))

    def test_manifest_targets_equal_the_dist_linux_targets(self):
        scripts = WORKFLOW.parents[1] / "scripts"
        dist = (WORKFLOW.parents[2] / "dist-workspace.toml").read_text()
        listed = re.search(r"^targets = \[(.*)\]$", dist, re.M).group(1)
        linux = {t for t in re.findall(r'"([^"]+)"', listed) if "linux" in t}
        manifest = (scripts / "build_release_manifest.sh").read_text()
        named = set(re.findall(r'--target "([a-z0-9_.-]+)=', manifest))
        self.assertEqual(named, linux)
        repack = (scripts / "repack_release_archives.sh").read_text()
        repacked = set(re.search(r"for target in (.*); do", repack).group(1).split())
        self.assertEqual(repacked, linux)


class WorkflowScripts(unittest.TestCase):
    def test_directly_invoked_scripts_are_executable(self):
        root = WORKFLOW.parents[2]
        listing = subprocess.run(
            ["git", "ls-files", "-s", ".github/scripts"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=True,
        ).stdout
        modes = {}
        for line in listing.splitlines():
            meta, path = line.split("\t", 1)
            modes[path] = meta.split()[0]
        invoked = set()
        for workflow in WORKFLOW.parent.glob("*.yml"):
            for line in workflow.read_text().splitlines():
                match = re.match(r"\s*(?:-\s+)?run:\s+(\.github/scripts/[\w./-]+)", line)
                if match:
                    invoked.add(match.group(1))
        self.assertTrue(invoked)
        for path in sorted(invoked):
            self.assertEqual(modes.get(path), "100755", path)


def evaluate(expr, ctx):
    for term in (t.strip() for t in expr.split("||")):
        lit = re.fullmatch(r"'([^']*)'", term)
        fmt = re.fullmatch(r"format\('([^']*)', ([\w.]+)\)", term)
        if lit:
            value = lit.group(1)
        elif fmt:
            value = fmt.group(1).replace("{0}", ctx[fmt.group(2)])
        else:
            value = ctx.get(term, "")
        if value:
            return value
    return ""


def render(text, ctx):
    return EXPR.sub(lambda m: evaluate(m.group(1), ctx), text)


class ForgejoRelease(unittest.TestCase):
    def run_until(self, last, vars_=None):
        ctx = {
            "github.server_url": RUNNER_SERVER_URL,
            "github.repository": "simon/fleet",
            "github.ref_name": "v0.5.1",
        }
        ctx.update({f"vars.{k}": v for k, v in (vars_ or {}).items()})
        job = load(FORGEJO)["jobs"]["release"]
        steps = job["steps"]
        names = [s.get("name") for s in steps]
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        work = pathlib.Path(tmp.name)
        (work / "src").symlink_to(WORKFLOW.parents[2])
        (work / "dist").mkdir()
        for target in ("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"):
            (work / "dist" / f"fleetd-{target}.tar.gz").write_bytes(target.encode())
        env_file = work / "github_env"
        env_file.touch()
        env = {"PATH": os.environ["PATH"], "HOME": str(work), "GITHUB_ENV": str(env_file)}
        env.update({k: render(str(v), ctx) for k, v in job["env"].items()})
        skip = {"checkout", "tooling", "build"}
        for step in steps[: names.index(last) + 1]:
            if step["name"] in skip or "run" not in step:
                continue
            for line in env_file.read_text().splitlines():
                key, _, value = line.partition("=")
                env[key] = value
            run = subprocess.run(
                ["bash", "--noprofile", "--norc", "-e", "-c", render(step["run"], ctx)],
                cwd=work,
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
            )
            if run.returncode != 0:
                return step["name"], run.stderr, work
        return None, "", work

    def test_manifest_base_is_public_https_when_server_url_is_internal_http(self):
        failed, stderr, work = self.run_until("write the manifest")
        self.assertIsNone(failed, stderr)
        doc = json.loads((work / "dist" / "manifest.json").read_text())
        for target, entry in doc["targets"].items():
            self.assertEqual(entry["url"], f"{PUBLIC_BASE}/fleetd-{target}.tar.gz")

    def test_releases_host_variable_names_the_manifest_host(self):
        failed, stderr, work = self.run_until(
            "write the manifest", {"RELEASES_HOST": "releases.example.org"}
        )
        self.assertIsNone(failed, stderr)
        doc = json.loads((work / "dist" / "manifest.json").read_text())
        url = doc["targets"]["x86_64-unknown-linux-musl"]["url"]
        self.assertTrue(url.startswith("https://releases.example.org/simon/fleet-releases/"), url)

    def test_bad_releases_host_stops_before_build(self):
        names = [s.get("name") for s in load(FORGEJO)["jobs"]["release"]["steps"]]
        before_build = names[: names.index("build")]
        for host in ("http://git.example.org", "git.example.org:8443", "user@git.example.org"):
            with self.subTest(host=host):
                failed, stderr, _ = self.run_until("build", {"RELEASES_HOST": host})
                self.assertIn(failed, before_build, stderr)
                self.assertIn("releases host is not a lowercase DNS name", stderr)

    def test_publish_api_stays_on_server_url(self):
        steps = load(FORGEJO)["jobs"]["release"]["steps"]
        publish = [s for s in steps if s.get("name") == "publish"]
        self.assertEqual(len(publish), 1)
        self.assertIn('api="${{ github.server_url }}/api/v1/repos/$RELEASES_REPO"', publish[0]["run"])


if __name__ == "__main__":
    unittest.main()
