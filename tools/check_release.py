#!/usr/bin/env python3
"""Offline, fail-closed release audit for the omp-second-brain package.

Audits exactly two things without trusting either:
  1. the source tree Git would publish (git ls-files when this directory is a
     repository, otherwise a conservative walk that honours directory ignores);
  2. the bytes actually produced by `npm pack`, read from the .tgz in memory.

With --git-history, every reachable commit/tag tree, blob, author/committer/
tagger field and message is audited too, including files deleted from HEAD.

Nothing is extracted. Violations never include matched secret text: only a
relative path, line number and pattern name.
"""
from __future__ import annotations

import argparse
import fnmatch
import hashlib
import io
import json
import os
import re
import stat
import subprocess
import sys
import tarfile
import tempfile
import unicodedata
from pathlib import Path

# Claude Code command, skill and manifest layer shipped with the Rust CLI.
PLUGIN_LAYER = frozenset(
    {
        ".claude-plugin/plugin.json",
        ".claude-plugin/marketplace.json",
        "commands/kb.md",
        "commands/kb-map.md",
        "commands/doc.md",
        "commands/onto-doc.md",
        "commands/ship.md",
        "skills/kb-search/SKILL.md",
        "skills/kb-curate/SKILL.md",
        "skills/kb-curate/ontology.md",
        "skills/dev-flow/SKILL.md",
    }
)

# The exact npm payload. package.json/README are always included by npm, the
# rest must be listed by package.json "files". Every entry is an explicitly
# reviewed production file: no directory wildcards, tests or oracle snapshots.
BASE_DIST = PLUGIN_LAYER | frozenset(
    {
        "package.json",
        "README.md",
        "README.en.md",
        "THIRD_PARTY_NOTICES",
        "LICENSE",
        "launch",
        "rpc.ts",
        "extension.ts",
        "pi-extension.ts",
        "pi-history.ts",
        "kb.ts",
        "binding.ts",
        "setup.ts",
        "journal.ts",
        "journal-cli.ts",
        "contracts.ts",
        "native/Cargo.toml",
        "native/Cargo.lock",
        "native/src/lib.rs",
        "native/src/concepts.rs",
        "native/src/semantic.rs",
        "native/src/main.rs",
        "native/src/gitmark.rs",
        "native/src/engine.rs",
        "native/src/rank.rs",
        "native/src/policy.rs",
        "native/src/model.rs",
        "native/src/metadata.rs",
        "native/src/packet.rs",
        "native/src/journal.rs",
        "native/src/host.rs",
        "native/src/runtime.rs",
        "native/src/cli.rs",
        "native/src/cli/args.rs",
        "native/src/cli/attrs.rs",
        "native/src/cli/doc.rs",
        "native/src/cli/health.rs",
        "native/src/cli/json.rs",
        "native/src/cli/lint.rs",
        "native/src/cli/map.rs",
        "native/src/cli/map_template.rs",
        "native/src/cli/query.rs",
        "native/src/cli/search.rs",
        "native/src/cli/secrets.rs",
        "native/src/cli/serve.rs",
        "native/src/cli/stat.rs",
        "native/src/cli/toc.rs",
        "native/src/cli/util.rs",
    }
)

# Everything Git is allowed to publish from this package. Tests, fixtures,
# pinned upstream reference data and the checker itself stay in the repository
# but never in the npm payload.
REQUIRED_SOURCE = BASE_DIST | frozenset(
    {
        ".gitignore",
        ".github/workflows/test.yml",
        "bench/README.md",
        "bench/baselines/kb_adapter.ts",
        "bench/baselines/kb_worker.py",
        "bench/matrix/pinned.ts",
        "bench/scale/generator.ts",
        "bench/gitmark/worker.py",
        "bench/perf/compare.ts",
        "bench/perf/compare.test.ts",
        "bench/perf/lib.ts",
        "bench/perf/lib.test.ts",
        "bench/perf/new-protocol.test.ts",
        "bench/perf/profile_gitmark.py",
        "bench/perf/EVIDENCE.md",
        "bench/perf/acceptance-warm-1000.json",
        "bench/perf/final-1000.json",
        "bench/perf/final-acceptance-1000.json",
        "bench/perf/final-clean-acceptance-1000.json",
        "bench/perf/final-verified-1000.json",
        "bench/perf/scale-eval.ts",
        "bench/perf/turn-overhead.ts",
        "bench/perf/render-infographics.ts",
        "bench/perf/scale-windows-report.json",
        "docs/pi-memory-plan.md",
        "docs/pi-memory-autocapture.md",
        "docs/benchmarks/latency-scaling.svg",
        "docs/benchmarks/eval-quality.svg",
        "docs/benchmarks/indexing-footprint.svg",
        "binding.test.ts",
        "setup.test.ts",
        "journal.test.ts",
        "journal.race-worker.ts",
        "kb.test.ts",
        "rpc.test.ts",
        "extension.test.ts",
        "tools/pi-smoke.mjs",
        "tools/pi-memory-e2e.mjs",
        "experiments/pi-semantic.ts",
        "experiments/semantic.mjs",
        "experiments/semantic-worker.mjs",
        "experiments/semantic.test.mjs",
        "experiments/compare.mjs",
        "native/.gitignore",
        "native/tests/cli_diagnostics.rs",
        "native/tests/cli_lint.rs",
        "native/tests/cli_misc.rs",
        "native/tests/cli_query.rs",
        "native/tests/cli_resource.rs",
        "native/tests/cli_search.rs",
        "native/tests/cli_serve.rs",
        "native/tests/cli_support/mod.rs",
        "native/tests/engine.rs",
        "native/tests/journal_contract.rs",
        "native/tests/rpc.rs",
        "native/tests/runtime_contract.rs",
        "native/tests/fixtures/active.md",
        "native/tests/fixtures/duplicate-keys.md",
        "native/tests/fixtures/forget.md",
        "native/tests/fixtures/opted-out.md",
        "native/tests/fixtures/placeholders.md",
        "native/tests/fixtures/secret.md",
        "tools/check_release.py",
        "tools/handoff-eval.ts",
        "tools/memory-eval.ts",
        "tools/test_check_release.py",
        "tools/upstream/ontoship/LICENSE",
        "tools/upstream/ontoship/PROVENANCE.md",
        "tools/upstream/ontoship/README.md",
        "tools/upstream/ontoship/SKILL.md",
        "tools/upstream/ontoship/bench/README.md",
        "tools/upstream/ontoship/bench/kbbench.py",
        "tools/upstream/ontoship/docs/reference/commands.md",
        "tools/upstream/ontoship/gitmark.py",
        "tools/upstream/ontoship/tests/test_gitmark.py",
        "tools/upstream/second-brain-journal/PROVENANCE.md",
        "tools/upstream/second-brain-journal/binding.ts",
        "tools/upstream/second-brain-journal/contracts.ts",
        "tools/upstream/second-brain-journal/journal-cli.ts",
        "tools/upstream/second-brain-journal/journal.race-worker.ts",
        "tools/upstream/second-brain-journal/journal.test.ts",
        "tools/upstream/second-brain-journal/journal.ts",
        "tools/upstream/second-brain-journal/kb.ts",
    }
)
ALLOWED_SOURCE = REQUIRED_SOURCE
# Retired source paths: only these exact historical blobs are tolerated in
# reachable Git history; none of the paths may reappear in the current tree.
RETIRED_BLOBS = {
    "review.ts": frozenset({b"757ba0be13ad453f0582adcfdd1e03bb6ec08834"}),
    "review.test.ts": frozenset({b"2ed4d94a19d24b91c6b34fd418131a380b77127f"}),
    "privacy.ts": frozenset(
        {
            b"dc4c52e0171c3400018ba6c9f98f38abfc243266",
            b"bd05c14eb1fd83039addc4a49b006df01515307e",
        }
    ),
    "privacy.test.ts": frozenset(
        {
            b"49e69856f0275e02643d2e637d774ad8282a5435",
            b"6c491c499411a9f6e3b4248b8e448e127f06679a",
        }
    ),
    "observations.ts": frozenset(
        {
            b"e3e6cd3b020330a303266a0756811dd95240c5df",
            b"66f15dd9f471b03363dd1bf376751cba607d8d09",
        }
    ),
    "observations.test.ts": frozenset(
        {
            b"b70608b3fea0c47ae3b634157ddd7a8f70feba70",
            b"c7401d5decee74f754cd7342034655e3afeb7cb8",
        }
    ),
}

# Public/generic detector shapes only. No private dictionary is embedded here.
SECRET_PATTERNS = (
    ("pem-private-key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("openai-key", re.compile(r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}\b")),
    ("github-token", re.compile(r"\bgh[pousr]_[A-Za-z0-9]{30,}\b")),
    ("gitlab-token", re.compile(r"\bglpat-[A-Za-z0-9_-]{20,}\b")),
    ("slack-token", re.compile(r"\bxox[abprs]-[A-Za-z0-9-]{10,}\b")),
    ("aws-access-key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
    ("google-api-key", re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b")),
    ("stripe-key", re.compile(r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}\b")),
    ("bearer-token", re.compile(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{24,}\b")),
    (
        "credential-assignment",
        re.compile(r"""(?i)\b(?:password|passwd|secret|token|api[_-]?key)\s*[:=]\s*['"]?([^\s'"<>`]{8,})"""),
    ),
    ("url-credentials", re.compile(r"\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s:@]{4,}@")),
    ("jwt", re.compile(r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b")),
)
PLACEHOLDER_RE = re.compile(
    r"(?i)^(?:\$\{?[A-Z_]+\}?|<[^>]*>|x{4,}|\*{4,}|\.{3,}|your[_-].*|changeme|example.*|placeholder.*|redacted)$"
)

PRIVATE_PATTERNS = (
    ("home-path", re.compile(r"""(?:^|[\s"'`=:(])/(?:Users|home|root)/[A-Za-z0-9._-]+""")),
    ("windows-home-path", re.compile(r"\b[A-Za-z]:\\Users\\[^\\\s]+")),
    (
        "local-endpoint",
        re.compile(
            r"(?i)\b(?:https?|ftp|ssh|git)://(?:[^/\s@]+@)?"
            r"(?:localhost|127\.\d{1,3}\.\d{1,3}\.\d{1,3}|0\.0\.0\.0|\[::1\]"
            r"|10\.\d{1,3}\.\d{1,3}\.\d{1,3}|192\.168\.\d{1,3}\.\d{1,3}"
            r"|172\.(?:1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3})(?::\d+)?(?:[/?#]|\b)"
        ),
    ),
    (
        "private-host",
        re.compile(
            r"(?i)\b(?:https?|ftp|ssh|git)://(?:[^/\s@]+@)?[A-Za-z0-9.-]+"
            r"\.(?:internal|intranet|corp|lan|home|local|private)(?::\d+)?(?:[/?#]|\b)"
        ),
    ),
)
SCP_RE = re.compile(r"(?<![\w.-])git@([A-Za-z0-9.-]+):[^\s]+")
PUBLIC_FORGES = frozenset({"github.com", "gitlab.com", "bitbucket.org"})

# Reviewed synthetic vectors in native/src/policy.rs self-tests, the secret
# fixture, and the escaped kb.test fixture. Each hash is the exact matched
# token; adding or changing a vector requires a new reviewed hash.
SECRET_EXEMPTIONS = frozenset(
    {
        ("native/src/policy.rs", "pem-private-key", "8bcac7908eb950419537b91e19adc83ce2c9cbfdacf4f81157fdadfec11f7017"),
        ("native/src/policy.rs", "openai-key", "3193831645bd691450f50c575c8f3019bcd83b9be8448321f223ef36671e03c5"),
        ("native/src/policy.rs", "github-token", "03aafb028d538b06c4341bf8cf2a692a3c6d1f36e34e0e0b376f407c6117a246"),
        ("native/src/policy.rs", "gitlab-token", "ce00a62706d618e00959e2593c0cdec0f80fe974fa496ca04566ec7af57afad8"),
        ("native/src/policy.rs", "slack-token", "9787577eb430f3966c1b64cb1f15b26fa3227d92ab4c71ceca9a5e49c9624979"),
        ("native/src/policy.rs", "aws-access-key", "457643f44d19aed85fd756aa50cc0cd6b57376d4e8f5a72f9f85972a522002a3"),
        ("native/src/policy.rs", "bearer-token", "7ffcda0b50704495ffd27010ace21334a0a1199657d5a6df526a49fc269d4f29"),
        ("native/src/policy.rs", "credential-assignment", "76880d60191af3b3f803a656b7716f0179928357fc32421ced973ed265e15718"),
        ("native/src/policy.rs", "url-credentials", "a84d1eab9d2bb73f2e6e3e8458d3425dc42df866cff12923e761501fee71f30a"),
        ("native/tests/fixtures/secret.md", "credential-assignment", "25f94a2a5c7fbaf499c665bc73d67c1c87e496da8985131633ee0a95819db2e8"),
        ("kb.test.ts", "credential-assignment", "25f94a2a5c7fbaf499c665bc73d67c1c87e496da8985131633ee0a95819db2e8"),
        # Reviewed synthetic fixtures and detector self-tests. Exact token
        # hashes only: any other value on the same line still fails.
        ("native/src/host.rs", "credential-assignment", "55f1a32182dc7ec1f8cf7d22b7acc0f18543a9aabcb81b1c1c81e664c81e3bfb"),
        ("native/src/host.rs", "url-credentials", "7dd4b5bc3a90e8be7a435b62f6d1ca22353dd585f785b1aec0e0bd623fb6daa0"),
        ("native/tests/cli_misc.rs", "credential-assignment", "4724296434e0663fe242f046765d7c2ad2be550a76aaade945e67227744aae3e"),
        ("native/tests/cli_misc.rs", "openai-key", "3193831645bd691450f50c575c8f3019bcd83b9be8448321f223ef36671e03c5"),
        ("native/tests/cli_misc.rs", "aws-access-key", "457643f44d19aed85fd756aa50cc0cd6b57376d4e8f5a72f9f85972a522002a3"),
        ("native/tests/cli_misc.rs", "url-credentials", "f3294458bdd37d8f0e4a35391a96612bc515e850cfdc34f5fbb87158af862f5a"),
        ("native/tests/cli_misc.rs", "github-token", "ba94fef946060f5e556722d1f1f4e5e6de65a57de8a3f830c8f130b58031e523"),
        ("native/tests/runtime_contract.rs", "credential-assignment", "88a756b2066316c18364cc0b7333bd404aaf7538a11a8156b7080b7a8c205a53"),
        ("kb.test.ts", "credential-assignment", "55f1a32182dc7ec1f8cf7d22b7acc0f18543a9aabcb81b1c1c81e664c81e3bfb"),
    }
)

# Reviewed loopback/test paths and upstream fixture text. Exact matched-token
# hashes only; a new local path or endpoint still fails.
PRIVATE_EXEMPTIONS = frozenset(
    {
        ("native/src/cli/serve.rs", "local-endpoint", "9deeb77a1ebfc7b923b68a5d20b9f86483188dc9630bdf57c2c828f0ebcecf65"),
        ("native/src/engine.rs", "home-path", "e837c64501261ea2ef191c4c2fae392283b0b5f7816c39f003816a7c20e123d3"),
        ("tools/upstream/ontoship/gitmark.py", "local-endpoint", "9deeb77a1ebfc7b923b68a5d20b9f86483188dc9630bdf57c2c828f0ebcecf65"),
    }
)

VCS_DIRS = frozenset({".git", ".hg", ".svn"})
MAX_FILE_BYTES = 2_000_000
MAX_TOTAL_BYTES = 4_000_000
MAX_MEMBERS = 200
MAX_HISTORY_BLOBS = 2000


class AuditError(Exception):
    """Preflight failure; the message is safe to print."""


def _safe_name(name):
    """Render a path for diagnostics without control characters or newlines."""
    rendered = "".join(
        ch
        if ch >= " " and ch != "\x7f" and unicodedata.category(ch) not in ("Cc", "Cs")
        else "\\x{:02x}".format(ord(ch))
        for ch in name
    )
    return rendered[:240]


def _unsafe_rel(rel):
    if not rel:
        return "empty name"
    if rel.startswith("/") or rel.startswith("\\"):
        return "absolute name"
    if "\\" in rel:
        return "backslash in name"
    if "\x00" in rel:
        return "NUL in name"
    parts = rel.split("/")
    if any(part in ("", ".", "..") for part in parts):
        return "empty or dot segment"
    if any(part.endswith((".", " ")) for part in parts):
        return "trailing dot/space in name"
    if any(unicodedata.category(ch) in ("Cc", "Cs") for ch in rel):
        return "control character in name"
    return None


def _digest(data):
    return hashlib.sha256(data).hexdigest()


def _is_placeholder(value):
    return bool(PLACEHOLDER_RE.match(value.strip().strip("'\"")))


def _denylist_hit(value, literals):
    folded = value.casefold()
    return any(literal in folded for literal in literals)


def _display(value, literals):
    return "<redacted>" if _denylist_hit(value, literals) else _safe_name(value)


def _load_denylist(raw_path, root):
    if not raw_path:
        return ()
    try:
        path = Path(raw_path).expanduser().resolve(strict=True)
    except OSError as exc:
        raise AuditError("private denylist must be an existing regular file") from exc
    root = root.resolve()
    if path == root or root in path.parents:
        raise AuditError("private denylist must live outside the release tree")
    if path.is_symlink() or not path.is_file():
        raise AuditError("private denylist must be a regular non-symlink file")
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise AuditError("private denylist is not readable") from exc
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AuditError("private denylist must be UTF-8") from exc
    literals = []
    for line in text.splitlines():
        item = line.strip()
        if not item or item.startswith("#"):
            continue
        literals.append(item.casefold())
    if not literals:
        raise AuditError("private denylist is empty")
    return tuple(literals)


def _scan_denylist_text(label, text, literals, violations, prefix):
    hits = 0
    for number, line in enumerate(text.splitlines(), 1):
        folded = line.casefold()
        if any(literal in folded for literal in literals):
            violations.append(
                "{}: {}: line {}: private-denylist hit".format(
                    prefix, _display(label, literals), number
                )
            )
            hits += 1
            if hits >= 3:
                violations.append(
                    "{}: {}: further private-denylist hits suppressed".format(
                        prefix, _display(label, literals)
                    )
                )
                break


def _scan_text(rel, data, literals, violations, prefix):
    label = _display(rel, literals)
    if len(data) > MAX_FILE_BYTES:
        violations.append(
            "{}: {}: file is {} bytes, over the {} byte limit".format(
                prefix, label, len(data), MAX_FILE_BYTES
            )
        )
        return
    if b"\x00" in data:
        violations.append("{}: {}: binary content (NUL byte)".format(prefix, label))
        return
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        violations.append("{}: {}: content is not valid UTF-8".format(prefix, label))
        return
    for number, line in enumerate(text.splitlines(), 1):
        for name, pattern in SECRET_PATTERNS:
            for match in pattern.finditer(line):
                value = match.group(1) if pattern.groups else match.group(0)
                if name == "credential-assignment" and _is_placeholder(value):
                    continue
                raw_value = value.encode("utf-8")
                if (rel, name, _digest(raw_value)) in SECRET_EXEMPTIONS:
                    continue
                violations.append(
                    "{}: {}: line {}: secret-like literal ({})".format(
                        prefix, label, number, name
                    )
                )
        for name, pattern in PRIVATE_PATTERNS:
            matches = [
                match
                for match in pattern.finditer(line)
                if (rel, name, _digest(match.group(0).encode("utf-8")))
                not in PRIVATE_EXEMPTIONS
            ]
            if matches:
                violations.append(
                    "{}: {}: line {}: local/private value ({})".format(
                        prefix, label, number, name
                    )
                )
                break
        else:
            for match in SCP_RE.finditer(line):
                if match.group(1).lower() not in PUBLIC_FORGES:
                    violations.append(
                        "{}: {}: line {}: local/private value (scp-style-repo)".format(
                            prefix, label, number
                        )
                    )
                    break
    _scan_denylist_text(rel, text, literals, violations, prefix)


def _git_visible(root):
    """Return paths visible to Git under root, or None when Git is unavailable."""
    try:
        top = subprocess.run(
            ["git", "-C", str(root), "rev-parse", "--show-toplevel"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        if top.returncode != 0:
            return None
        repo = Path(top.stdout.decode("utf-8", "replace").strip()).resolve()
        prefix = root.resolve().relative_to(repo).as_posix()
        listing = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-co", "--exclude-standard", "-z", "--full-name", "--", "."],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        if listing.returncode != 0:
            return None
        paths = []
        for raw in listing.stdout.split(b"\x00"):
            if not raw:
                continue
            name = raw.decode("utf-8", "surrogateescape")
            if prefix and prefix != ".":
                if not name.startswith(prefix + "/"):
                    continue
                name = name[len(prefix) + 1 :]
            paths.append(name)
        return paths
    except (OSError, ValueError):
        return None


def _dir_ignore_patterns(directory):
    path = directory / ".gitignore"
    if not path.is_file() or path.is_symlink():
        return ()
    patterns = []
    try:
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            item = line.strip()
            if not item or item.startswith(("#", "!")):
                continue
            if item.endswith("/") and not any(ch in item for ch in "*?["):
                patterns.append(item.rstrip("/").lstrip("/"))
    except OSError:
        return ()
    return tuple(patterns)


def _walk_visible(root):
    """Fallback before git init: walk the tree, pruning directory ignores."""
    files = []
    symlinks = []
    for dirpath, dirnames, filenames in os.walk(root):
        here = Path(dirpath)
        patterns = _dir_ignore_patterns(here)
        kept = []
        for name in sorted(dirnames):
            child = here / name
            rel = child.relative_to(root).as_posix()
            if child.is_symlink():
                symlinks.append(rel)
                continue
            if name in VCS_DIRS:
                continue
            if any(fnmatch.fnmatchcase(name, pattern) for pattern in patterns):
                continue
            kept.append(name)
        dirnames[:] = kept
        for name in sorted(filenames):
            child = here / name
            rel = child.relative_to(root).as_posix()
            if child.is_symlink():
                symlinks.append(rel)
            else:
                files.append(rel)
    return files, symlinks


def _read_regular(root, rel):
    path = root / rel
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(str(path), flags)
    except OSError:
        return None
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            return None
        with os.fdopen(fd, "rb", closefd=False) as handle:
            return handle.read()
    finally:
        os.close(fd)


def _audit_source(root, literals):
    violations = []
    git_paths = _git_visible(root)
    if git_paths is None:
        paths, symlinks = _walk_visible(root)
    else:
        paths, symlinks = git_paths, []
    present = set(paths)
    for rel in sorted(present):
        problem = _unsafe_rel(rel)
        if problem:
            violations.append("source: unsafe path ({}): {}".format(problem, _display(rel, literals)))
            continue
        if rel not in ALLOWED_SOURCE:
            violations.append("source: unexpected source file: {}".format(_display(rel, literals)))
    for rel in sorted(symlinks):
        violations.append("source: symlink is not publishable: {}".format(_display(rel, literals)))
    for rel in sorted(REQUIRED_SOURCE - present):
        violations.append("source: missing required file: {}".format(_display(rel, literals)))
    return paths, violations


def _expected_dist():
    return set(BASE_DIST)


def _run_npm_pack(root):
    with tempfile.TemporaryDirectory(prefix="check-release-") as tmp:
        env = os.environ.copy()
        env.update(
            {
                "npm_config_audit": "false",
                "npm_config_fund": "false",
                "npm_config_offline": "true",
                "npm_config_update_notifier": "false",
                "npm_config_loglevel": "error",
                "PYTHONDONTWRITEBYTECODE": "1",
            }
        )
        try:
            result = subprocess.run(
                ["npm", "pack", "--json", "--ignore-scripts", "--pack-destination", tmp],
                cwd=str(root),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=False,
            )
        except OSError as exc:
            raise AuditError("npm is not available") from exc
        if result.returncode != 0:
            raise AuditError("npm pack failed (exit {}); run npm pack manually for details".format(result.returncode))
        try:
            payload = json.loads(result.stdout.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise AuditError("npm pack did not print valid JSON") from exc
        if not isinstance(payload, list) or len(payload) != 1:
            raise AuditError("npm pack produced an unexpected report")
        filename = payload[0].get("filename") if isinstance(payload[0], dict) else None
        if not isinstance(filename, str) or not filename.endswith(".tgz") or "/" in filename or "\\" in filename:
            raise AuditError("npm pack produced an unexpected filename")
        archive = Path(tmp) / filename
        if not archive.is_file() or archive.is_symlink():
            raise AuditError("npm pack did not create a regular .tgz")
        data = archive.read_bytes()
        return filename, data


def _audit_archive(root, blob, literals):
    violations = []
    expected = _expected_dist()
    actual = set()
    collected = {}
    normalized = {}
    total = 0
    count = 0
    try:
        with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as archive:
            for member in archive:
                count += 1
                if count > MAX_MEMBERS:
                    violations.append("archive: more than {} members".format(MAX_MEMBERS))
                    break
                raw = member.name
                problem = _unsafe_rel(raw)
                if problem:
                    violations.append("archive: unsafe member name ({}): {}".format(problem, _display(raw, literals)))
                    continue
                if not raw.startswith("package/"):
                    violations.append("archive: member outside package/: {}".format(_display(raw, literals)))
                    continue
                rel = raw[len("package/") :]
                problem = _unsafe_rel(rel)
                if problem:
                    violations.append("archive: unsafe member name ({}): {}".format(problem, _display(rel, literals)))
                    continue
                if _denylist_hit(rel, literals):
                    violations.append("archive: filename: private-denylist hit")
                key = unicodedata.normalize("NFC", rel).casefold()
                if key in normalized:
                    violations.append(
                        "archive: duplicate member name: {} (also {})".format(
                            _display(rel, literals), _display(normalized[key], literals)
                        )
                    )
                    continue
                normalized[key] = rel
                if not member.isreg() or member.issym() or member.islnk():
                    violations.append("archive: non-regular member: {}".format(_display(rel, literals)))
                    continue
                if member.size > MAX_FILE_BYTES:
                    violations.append(
                        "archive: {} is {} bytes, over the {} byte limit".format(
                            _display(rel, literals), member.size, MAX_FILE_BYTES
                        )
                    )
                    continue
                total += member.size
                if total > MAX_TOTAL_BYTES:
                    violations.append("archive: unpacked payload exceeds {} bytes".format(MAX_TOTAL_BYTES))
                    break
                handle = archive.extractfile(member)
                if handle is None:
                    violations.append("archive: unreadable member: {}".format(_display(rel, literals)))
                    continue
                data = handle.read()
                if len(data) != member.size:
                    violations.append("archive: truncated member: {}".format(_display(rel, literals)))
                    continue
                actual.add(rel)
                collected[rel] = data
    except (tarfile.TarError, OSError, EOFError) as exc:
        raise AuditError("npm tarball is not a readable gzip tar archive") from exc

    for rel in sorted(expected - actual):
        violations.append("archive: missing expected member: {}".format(_display(rel, literals)))
    for rel in sorted(actual - expected):
        violations.append("archive: unexpected member: {}".format(_display(rel, literals)))
    for rel in sorted(actual & expected):
        source = _read_regular(root, rel)
        if source is None:
            violations.append("archive: expected member has no regular reviewed source: {}".format(_display(rel, literals)))
            continue
        member_data = collected[rel]
        if member_data != source:
            violations.append("archive: content differs from reviewed source: {}".format(_display(rel, literals)))
            continue
        _scan_text(rel, member_data, literals, violations, "archive")
    for rel in sorted(actual - expected):
        if rel in collected:
            _scan_text(rel, collected[rel], literals, violations, "archive")
    return violations


def _run_git(root, args, input_data=None):
    env = os.environ.copy()
    env.update(
        {
            "GIT_ASKPASS": "/bin/false",
            "GIT_NO_LAZY_FETCH": "1",
            "GIT_TERMINAL_PROMPT": "0",
        }
    )
    try:
        return subprocess.run(
            ["git", "-C", str(root), *args],
            input=input_data,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
    except OSError as exc:
        raise AuditError("git is not available") from exc


def _git_output(root, args, input_data=None):
    result = _run_git(root, args, input_data)
    if result.returncode != 0:
        raise AuditError("git history could not be read")
    return result.stdout


def _batch_objects(root, oids):
    if not oids:
        return {}
    request = b"".join(oid.encode("ascii") + b"\n" for oid in oids)
    raw = _git_output(root, ["cat-file", "--batch"], request)
    objects = {}
    position = 0
    for expected in oids:
        end = raw.find(b"\n", position)
        if end < 0:
            raise AuditError("git object stream is malformed")
        header = raw[position:end].split()
        if len(header) != 3:
            raise AuditError("git history contains a missing object")
        try:
            size = int(header[2])
        except ValueError as exc:
            raise AuditError("git object stream is malformed") from exc
        start = end + 1
        finish = start + size
        if finish > len(raw):
            raise AuditError("git object stream is malformed")
        objects[expected] = (header[1], raw[start:finish])
        if finish < len(raw) and raw[finish : finish + 1] != b"\n":
            raise AuditError("git object stream is malformed")
        position = finish + 1
    return objects


def _parse_git_object(data):
    header_block, separator, message = data.partition(b"\n\n")
    headers = {}
    for line in header_block.split(b"\n"):
        if line.startswith(b" "):
            continue
        key, _, value = line.partition(b" ")
        if key and key not in headers:
            headers[key] = value
    if not separator:
        message = b""
    return headers, message


def _scan_history_metadata(label, data, literals, violations):
    _scan_text(label, data, literals, violations, "history")


def _audit_git_history(root, literals):
    violations = []
    root = root.resolve()
    top = _run_git(root, ["rev-parse", "--show-toplevel"])
    if top.returncode != 0:
        raise AuditError("--git-history requires a Git repository")
    try:
        repository = Path(top.stdout.decode("utf-8").strip()).resolve()
    except (UnicodeDecodeError, OSError) as exc:
        raise AuditError("git repository root could not be read") from exc
    if repository != root:
        raise AuditError("--git-history requires the package root to be the repository root")
    head = _run_git(root, ["rev-parse", "--verify", "HEAD"])
    if head.returncode != 0:
        raise AuditError("--git-history requires at least one commit")
    try:
        head_sha = head.stdout.decode("ascii").strip()
    except UnicodeDecodeError as exc:
        raise AuditError("git HEAD could not be read") from exc
    listing = _git_output(root, ["rev-list", "--all"])
    try:
        commits = {item for item in listing.decode("ascii").split() if item}
    except UnicodeDecodeError as exc:
        raise AuditError("git commit list could not be read") from exc
    commits.add(head_sha)

    tree_oids = set()
    commit_objects = _batch_objects(root, sorted(commits))
    for sha in sorted(commits):
        object_type, data = commit_objects[sha]
        if object_type != b"commit":
            raise AuditError("git commit object is missing")
        headers, message = _parse_git_object(data)
        tree = headers.get(b"tree")
        if not tree:
            raise AuditError("git commit has no tree")
        tree_oids.add(tree.decode("ascii", "replace"))
        label = sha[:12]
        _scan_history_metadata(
            "commit/{}/author".format(label), headers.get(b"author", b""), literals, violations
        )
        _scan_history_metadata(
            "commit/{}/committer".format(label),
            headers.get(b"committer", b""),
            literals,
            violations,
        )
        _scan_history_metadata(
            "commit/{}/message".format(label), message, literals, violations
        )

    refs = _git_output(
        root,
        [
            "for-each-ref",
            "--format=%(objecttype)%00%(objectname)%00%(refname)",
            "refs/heads",
            "refs/tags",
            "refs/remotes",
        ],
    )
    tag_oids = set()
    for line in refs.splitlines():
        fields = line.split(b"\x00")
        if len(fields) != 3:
            raise AuditError("git ref listing is malformed")
        object_type, object_oid, name = fields
        try:
            ref_name = name.decode("utf-8")
        except UnicodeDecodeError:
            violations.append("history: ref name is not valid UTF-8")
            continue
        if _denylist_hit(ref_name, literals):
            violations.append("history: ref name: private-denylist hit")
        if object_type == b"tag":
            tag_oids.add(object_oid.decode("ascii", "replace"))
        elif object_type == b"tree":
            tree_oids.add(object_oid.decode("ascii", "replace"))
        elif object_type == b"blob":
            violations.append("history: ref points to a blob")

    tag_objects = _batch_objects(root, sorted(tag_oids))
    for oid in sorted(tag_oids):
        object_type, data = tag_objects[oid]
        if object_type != b"tag":
            raise AuditError("git tag object is missing")
        headers, message = _parse_git_object(data)
        label = "tag/{}".format(oid[:12])
        _scan_history_metadata(
            label + "/tagger", headers.get(b"tagger", b""), literals, violations
        )
        _scan_history_metadata(label + "/name", headers.get(b"tag", b""), literals, violations)
        _scan_history_metadata(label + "/message", message, literals, violations)
        target_type = headers.get(b"type")
        target_oid = headers.get(b"object")
        if not target_oid:
            raise AuditError("git tag has no target")
        if target_type == b"tree":
            tree_oids.add(target_oid.decode("ascii", "replace"))
        elif target_type == b"blob":
            violations.append("history: tag points to a blob")
        elif target_type != b"commit":
            violations.append("history: tag points to an unsupported object")

    blob_pairs = set()
    for tree_oid in sorted(tree_oids):
        tree_listing = _git_output(root, ["ls-tree", "-r", "-z", tree_oid])
        for record in tree_listing.split(b"\x00"):
            if not record:
                continue
            meta, separator, raw_path = record.partition(b"\t")
            fields = meta.split(b" ")
            if not separator or len(fields) != 3:
                raise AuditError("git tree listing is malformed")
            mode, object_type, object_oid = fields
            try:
                path = raw_path.decode("utf-8")
            except UnicodeDecodeError:
                violations.append("history: path is not valid UTF-8")
                continue
            problem = _unsafe_rel(path)
            if problem:
                violations.append(
                    "history: unsafe path ({}): {}".format(problem, _display(path, literals))
                )
                continue
            if _denylist_hit(path, literals):
                violations.append("history: filename: private-denylist hit")
            if path not in ALLOWED_SOURCE and object_oid not in RETIRED_BLOBS.get(path, ()):
                violations.append(
                    "history: unexpected path: {}".format(_display(path, literals))
                )
            if mode == b"120000":
                violations.append("history: symlink: {}".format(_display(path, literals)))
                continue
            if mode == b"160000" or object_type == b"commit":
                violations.append("history: gitlink: {}".format(_display(path, literals)))
                continue
            if object_type != b"blob":
                violations.append(
                    "history: unsupported object type: {}".format(_display(path, literals))
                )
                continue
            if mode not in (b"100644", b"100755"):
                violations.append(
                    "history: unexpected mode: {}".format(_display(path, literals))
                )
            blob_pairs.add((path, object_oid.decode("ascii", "replace")))

    unique_blobs = {oid for _, oid in blob_pairs}
    if len(unique_blobs) > MAX_HISTORY_BLOBS:
        raise AuditError("git history exceeds the blob audit limit")
    blob_objects = _batch_objects(root, sorted(unique_blobs))
    for path, oid in sorted(blob_pairs):
        object_type, data = blob_objects[oid]
        if object_type != b"blob":
            violations.append("history: missing blob: {}".format(_display(path, literals)))
            continue
        _scan_text(path, data, literals, violations, "history")
    return violations


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Offline fail-closed audit of the exact npm release payload."
    )
    parser.add_argument(
        "--root",
        default=str(Path(__file__).resolve().parent.parent),
        help="package root (default: parent of tools/)",
    )
    parser.add_argument(
        "--private-denylist",
        default="",
        help="optional local literal denylist; must be outside the release tree",
    )
    parser.add_argument(
        "--git-history",
        action="store_true",
        help="audit every reachable Git commit/tag/branch/root tree and metadata",
    )
    args = parser.parse_args(argv)

    try:
        root = Path(args.root).resolve(strict=True)
        if not root.is_dir():
            raise AuditError("package root is not a directory")
        literals = _load_denylist(args.private_denylist, root)
        source_paths, source_violations = _audit_source(root, literals)
        source_set = set(source_paths)

        violations = list(source_violations)
        for rel in sorted(source_set):
            if _unsafe_rel(rel):
                continue
            if _denylist_hit(rel, literals):
                violations.append("source: filename: private-denylist hit")
            data = _read_regular(root, rel)
            if data is None:
                violations.append("source: not a regular file: {}".format(_display(rel, literals)))
                continue
            _scan_text(rel, data, literals, violations, "source")

        try:
            filename, blob = _run_npm_pack(root)
        except AuditError as exc:
            violations.append("archive: {}".format(exc))
            filename, blob = None, None
        if blob is not None:
            violations.extend(_audit_archive(root, blob, literals))
        if args.git_history:
            try:
                violations.extend(_audit_git_history(root, literals))
            except AuditError as exc:
                violations.append("history: {}".format(exc))

        if violations:
            print("FAIL: {} violation(s)".format(len(violations)))
            for item in sorted(set(violations)):
                print("- " + item)
            return 1
        print(
            "OK: source tree audited{}; npm pack {} ({} bytes, sha256 {}) matches reviewed source".format(
                " and Git history audited" if args.git_history else "",
                filename,
                len(blob),
                _digest(blob),
            )
        )
        return 0
    except AuditError as exc:
        print("ERROR: {}".format(exc))
        return 2
    except OSError as exc:
        print("ERROR: local filesystem operation failed")
        return 2


if __name__ == "__main__":
    sys.exit(main())
