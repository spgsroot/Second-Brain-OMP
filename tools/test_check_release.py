#!/usr/bin/env python3
"""Focused self-test for tools/check_release.py.

Smoke-proves the gate: a clean synthetic package passes; injected secrets,
deleted forbidden history, symlinks, binaries, gitlinks and private-denylist
hits fail without echoing the matched value.
"""
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("check_release", HERE / "check_release.py")
CHECK_RELEASE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK_RELEASE)

GIT_ENV = {
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_AUTHOR_NAME": "Release Test",
    "GIT_AUTHOR_EMAIL": "release@example.test",
    "GIT_COMMITTER_NAME": "Release Test",
    "GIT_COMMITTER_EMAIL": "release@example.test",
    "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z",
    "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z",
}


class ReleaseGateTest(unittest.TestCase):
    def setUp(self):
        self.base = Path(tempfile.mkdtemp(prefix="check-release-test-"))

    def tearDown(self):
        shutil.rmtree(self.base, ignore_errors=True)

    def clean_package(self):
        root = self.base / "pkg"
        shutil.copytree(
            HERE.parent,
            root,
            ignore=shutil.ignore_patterns("target", "__pycache__", ".git", "*.tgz"),
        )
        package = json.loads((root / "package.json").read_text(encoding="utf-8"))
        package["files"] = sorted(CHECK_RELEASE.BASE_DIST - {"package.json"})
        (root / "package.json").write_text(json.dumps(package, indent=2) + "\n", encoding="utf-8")
        return root

    def run_gate(self, root, *extra):
        env = os.environ.copy()
        env.update(GIT_ENV)
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        return subprocess.run(
            [sys.executable, str(root / "tools" / "check_release.py"), "--root", str(root), *extra],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def git(self, root, *args, extra_env=None):
        env = os.environ.copy()
        env.update(GIT_ENV)
        if extra_env:
            env.update(extra_env)
        result = subprocess.run(
            ["git", "-C", str(root), "-c", "commit.gpgsign=false", "-c", "tag.gpgSign=false", *args],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        if result.returncode != 0:
            raise AssertionError("git helper command failed")
        return result

    def init_repo(self, root):
        self.git(root, "init", "-q", "--initial-branch=main")
        self.git(root, "add", "-A")
        self.git(root, "commit", "-q", "-m", "initial")

    def test_clean_package_passes(self):
        result = self.run_gate(self.clean_package())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("OK: source tree audited", result.stdout)

    def test_package_manifest_lists_exact_release_files(self):
        package = json.loads((HERE.parent / "package.json").read_text(encoding="utf-8"))
        self.assertEqual(
            set(package["files"]),
            set(CHECK_RELEASE.BASE_DIST) - {"package.json"},
        )

    def test_release_manifest_covers_exact_native_source_tree(self):
        native = {p.relative_to(HERE.parent).as_posix() for p in (HERE.parent / "native/src").rglob("*.rs")}
        packed = {p for p in CHECK_RELEASE.BASE_DIST if p.startswith("native/src/")}
        self.assertTrue(native)
        self.assertEqual(packed, native)

    def test_release_manifest_excludes_tests_upstream_and_build_output(self):
        for prefix in ("native/tests/", "tools/", "pilot/", "native/target/", "target/"):
            self.assertFalse(
                any(path.startswith(prefix) for path in CHECK_RELEASE.BASE_DIST),
                prefix,
            )
        self.assertFalse(
            set(CHECK_RELEASE.RETIRED_BLOBS) & set(CHECK_RELEASE.BASE_DIST)
        )

    def test_release_manifest_covers_plugin_layer(self):
        self.assertTrue(CHECK_RELEASE.PLUGIN_LAYER <= CHECK_RELEASE.BASE_DIST)
        for rel in sorted(CHECK_RELEASE.PLUGIN_LAYER):
            self.assertTrue((HERE.parent / rel).is_file(), rel)

    def test_plugin_manifests_resolve_relative_paths(self):
        plugin = json.loads(
            (HERE.parent / ".claude-plugin/plugin.json").read_text(encoding="utf-8")
        )
        market = json.loads(
            (HERE.parent / ".claude-plugin/marketplace.json").read_text(encoding="utf-8")
        )
        self.assertEqual(plugin["name"], "gitmark")
        self.assertEqual(market["name"], "ontoship-rust")
        entries = {entry["name"]: entry for entry in market["plugins"]}
        self.assertIn("gitmark", entries)
        source = Path(entries["gitmark"]["source"])
        self.assertFalse(source.is_absolute())
        self.assertNotIn("..", source.parts)
        root = (HERE.parent / source).resolve()
        self.assertEqual(root, HERE.parent.resolve())
        self.assertTrue((root / ".claude-plugin/plugin.json").is_file())
        for rel in CHECK_RELEASE.PLUGIN_LAYER:
            self.assertTrue((root / rel).is_file(), rel)

    def test_plugin_layer_calls_rust_gitmark_without_python(self):
        for rel in sorted(CHECK_RELEASE.PLUGIN_LAYER):
            if not rel.endswith(".md"):
                continue
            text = (HERE.parent / rel).read_text(encoding="utf-8")
            self.assertNotIn("gitmark.py", text, rel)
            self.assertNotIn("python3", text, rel)
        search = (HERE.parent / "skills/kb-search/SKILL.md").read_text(encoding="utf-8")
        self.assertIn("cargo install --locked --path native --bin gitmark", search)

    def test_plugin_layer_references_resolve(self):
        for source, target in (
            ("skills/kb-curate/SKILL.md", "ontology.md"),
            ("skills/kb-curate/ontology.md", "../kb-search/SKILL.md"),
            ("skills/kb-curate/ontology.md", "../dev-flow/SKILL.md"),
        ):
            resolved = (HERE.parent / source).parent.joinpath(target).resolve()
            self.assertTrue(resolved.is_file(), f"{source} -> {target}")

    def test_packed_tree_rejects_tests_and_upstream_oracle(self):
        root = self.clean_package()
        package = json.loads((root / "package.json").read_text(encoding="utf-8"))
        package["files"] = sorted(
            set(CHECK_RELEASE.BASE_DIST) - {"package.json"}
            | {"native/tests/rpc.rs", "tools/upstream/ontoship/LICENSE"}
        )
        (root / "package.json").write_text(json.dumps(package, indent=2) + "\n", encoding="utf-8")
        result = self.run_gate(root)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("unexpected member: native/tests/rpc.rs", output)
        self.assertIn("unexpected member: tools/upstream/ontoship/LICENSE", output)

    def test_packed_tree_requires_plugin_layer(self):
        root = self.clean_package()
        package = json.loads((root / "package.json").read_text(encoding="utf-8"))
        package["files"] = [
            path
            for path in package["files"]
            if not path.startswith(("commands/", "skills/", ".claude-plugin/"))
        ]
        (root / "package.json").write_text(json.dumps(package, indent=2) + "\n", encoding="utf-8")
        result = self.run_gate(root)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("missing expected member: commands/kb.md", output)
        self.assertIn("missing expected member: skills/kb-curate/ontology.md", output)
        self.assertIn("missing expected member: .claude-plugin/plugin.json", output)

    def test_unreviewed_rust_module_fails(self):
        root = self.clean_package()
        (root / "native/src/unreviewed.rs").write_text("pub fn extra() {}\n", encoding="utf-8")
        result = self.run_gate(root)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("unexpected source file: native/src/unreviewed.rs", output)

    def test_injected_secret_fails_without_echo(self):
        root = self.clean_package()
        fake_value = "api_key: " + "Q" * 32
        with (root / "kb.ts").open("a", encoding="utf-8") as handle:
            handle.write("\n" + fake_value + "\n")
        result = self.run_gate(root)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("secret-like literal (credential-assignment)", output)
        self.assertNotIn(fake_value, output)

    def test_exempted_fake_then_real_secret_same_line_fails(self):
        root = self.clean_package()
        fixture = (root / "native/tests/fixtures/secret.md").read_text(encoding="utf-8")
        fake_value = next(
            line.split("token: ", 1)[1].strip()
            for line in fixture.splitlines()
            if "token: " in line
        )
        real_value = "Q" * 32
        with (root / "kb.test.ts").open("a", encoding="utf-8") as handle:
            handle.write("\ntoken: " + fake_value + " token: " + real_value + "\n")
        result = self.run_gate(root)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("secret-like literal (credential-assignment)", output)
        self.assertNotIn(fake_value, output)
        self.assertNotIn(real_value, output)

    def test_unexpected_source_file_fails(self):
        root = self.clean_package()
        (root / "notes.txt").write_text("unreviewed\n", encoding="utf-8")
        result = self.run_gate(root)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("unexpected source file: notes.txt", result.stdout)

    def test_private_denylist_hit_fails_without_echo(self):
        root = self.clean_package()
        private_value = "endpoint-" + "private-" + "XYZ"
        deny = self.base / "private.deny"
        deny.write_text(private_value.lower() + "\n", encoding="utf-8")
        with (root / "README.md").open("a", encoding="utf-8") as handle:
            handle.write("\n" + private_value.upper() + "\n")
        result = self.run_gate(root, "--private-denylist", str(deny))
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("private-denylist hit", output)
        self.assertNotIn(private_value.lower(), output.lower())

    def test_git_history_clean_passes(self):
        root = self.clean_package()
        self.init_repo(root)
        result = self.run_gate(root, "--git-history")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Git history audited", result.stdout)

    def test_git_history_catches_deleted_forbidden_file(self):
        root = self.clean_package()
        self.init_repo(root)
        forbidden = root / "private-notes.md"
        forbidden.write_text("unreleased\n", encoding="utf-8")
        self.git(root, "add", "-A")
        self.git(root, "commit", "-q", "-m", "add notes")
        forbidden.unlink()
        self.git(root, "add", "-A")
        self.git(root, "commit", "-q", "-m", "remove notes")
        result = self.run_gate(root, "--git-history")
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("history: unexpected path: private-notes.md", output)

    def test_git_history_metadata_denylist_casefold(self):
        root = self.clean_package()
        self.init_repo(root)
        private_value = "Secret" + "Owner" + "42"
        deny = self.base / "private.deny"
        deny.write_text(private_value.lower() + "\n", encoding="utf-8")
        self.git(
            root,
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "note " + private_value.upper(),
            extra_env={
                "GIT_AUTHOR_NAME": private_value.upper(),
                "GIT_COMMITTER_NAME": private_value.upper(),
            },
        )
        self.git(
            root,
            "tag",
            "-a",
            "release-test",
            "-m",
            "tag " + private_value.upper(),
            extra_env={
                "GIT_COMMITTER_NAME": private_value.upper(),
                "GIT_COMMITTER_EMAIL": "release@example.test",
            },
        )
        result = self.run_gate(root, "--git-history", "--private-denylist", str(deny))
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("private-denylist hit", output)
        self.assertIn("history: tag/", output)
        self.assertNotIn(private_value.lower(), output.lower())

    def test_git_history_catches_deleted_symlink_binary_and_gitlink(self):
        root = self.clean_package()
        self.init_repo(root)

        launch = root / "launch"
        original_launch = launch.read_bytes()
        launch.unlink()
        launch.symlink_to("README.md")
        self.git(root, "add", "-A")
        self.git(root, "commit", "-q", "-m", "symlink launch")
        launch.unlink()
        launch.write_bytes(original_launch)
        os.chmod(launch, 0o755)
        self.git(root, "add", "-A")
        self.git(root, "commit", "-q", "-m", "restore launch")

        readme = root / "README.md"
        original_readme = readme.read_bytes()
        readme.write_bytes(original_readme + b"\x00binary")
        self.git(root, "add", "-A")
        self.git(root, "commit", "-q", "-m", "binary readme")
        readme.write_bytes(original_readme)
        self.git(root, "add", "-A")
        self.git(root, "commit", "-q", "-m", "restore readme")

        head = self.git(root, "rev-parse", "HEAD").stdout.decode("ascii").strip()
        self.git(root, "update-index", "--add", "--cacheinfo", "160000," + head + ",vendor")
        self.git(root, "commit", "-q", "-m", "gitlink")
        self.git(root, "rm", "--cached", "-q", "vendor")
        self.git(root, "commit", "-q", "-m", "remove gitlink")

        result = self.run_gate(root, "--git-history")
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("history: symlink: launch", output)
        self.assertIn("history: README.md: binary content (NUL byte)", output)
        self.assertIn("history: gitlink: vendor", output)


if __name__ == "__main__":
    unittest.main()
