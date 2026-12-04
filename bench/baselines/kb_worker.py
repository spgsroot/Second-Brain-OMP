#!/usr/bin/env python3
"""One private, immutable GitMark projection for an already-authorized KB binding.

Protocol: one JSON request per stdin line, one JSON reply per stdout line.
  open   {id, cmd:"open", root, files:{relative-path: sha256}, temp}
  search {id, cmd:"search", query, limit}
  read   {id, cmd:"read", path, revision}
  close  {id, cmd:"close"}

Only approved paths whose exact bytes still match the approved sha256 enter the corpus.
Any missing/unreadable/mismatched approved path rejects the whole open; deliberate
opt-outs and secret-containing revisions are excluded before copying. Every indexed
source is rechecked before ranking, every hit is rechecked again, and every read
repeats the hash + eligibility check. Failures return short codes; source text,
paths and secrets are never printed.
"""
from __future__ import annotations

import atexit
import hashlib
import importlib.util
import json
import os
import re
import shutil
import signal
import stat
import sys
import time
from pathlib import Path, PurePosixPath

GITMARK_VERSION = "0.3.1"
PROJECTION_PREFIX = "brain-kb-"
MAX_QUERY = 2048
OPT_OUT_KEYS = (
    "noindex",
    "no_index",
    "no-index",
    "opt_out",
    "opt-out",
    "exclude_from_index",
    "exclude_from_search",
    "do_not_remember",
    "do-not-remember",
)
_HASH = re.compile(r"[a-f0-9]{64}\Z")
_FORGET = re.compile(r"(?i)(?:не\s+запоминать|do\s+not\s+remember|don[’']t\s+remember)")

gitmark = None
root: Path | None = None
projection: Path | None = None
approved: dict[str, str] = {}
corpus: dict[str, dict] = {}
indexed = False
index_failed = False


class Denied(Exception):
    pass


def _load_gitmark(path: str):
    p = Path(path)
    if not p.is_file():
        raise Denied()
    spec = importlib.util.spec_from_file_location("gitmark_installed", p)
    if spec is None or spec.loader is None:
        raise Denied()
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    if getattr(mod, "VERSION", None) != GITMARK_VERSION:
        raise Denied()
    return mod


def _approved_path(value: object) -> str:
    if not isinstance(value, str) or not value.endswith(".md"):
        raise Denied()
    if "\\" in value or "\x00" in value or any(ord(c) < 32 for c in value):
        raise Denied()
    if PurePosixPath(value).is_absolute() or str(PurePosixPath(value)) != value:
        raise Denied()
    if any(part in ("", ".", "..") or part.startswith(".") for part in value.split("/")):
        raise Denied()
    return value


def _verified_fd(rel: str) -> int:
    """Open one approved regular file without following a final symlink."""
    if root is None or rel not in approved:
        raise Denied()
    path = root / rel
    if os.path.realpath(path) != str(path):
        raise Denied()
    fd = os.open(
        path,
        os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0),
    )
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise Denied()
    except BaseException:
        os.close(fd)
        raise
    return fd


def _digest_verified(rel: str) -> str:
    """Stream-hash an approved file; no YAML, secret or UTF-8 work."""
    fd = _verified_fd(rel)
    try:
        digest = hashlib.sha256()
        while True:
            chunk = os.read(fd, 1 << 20)
            if not chunk:
                break
            digest.update(chunk)
    finally:
        os.close(fd)
    actual = digest.hexdigest()
    if actual != approved[rel]:
        raise Denied()
    return actual


def _read_verified(rel: str) -> tuple[bytes, str]:
    """Read one approved file, rechecking symlink, exact bytes and UTF-8 text."""
    fd = _verified_fd(rel)
    try:
        chunks = []
        while True:
            chunk = os.read(fd, 1 << 20)
            if not chunk:
                break
            chunks.append(chunk)
    finally:
        os.close(fd)
    data = b"".join(chunks)
    if hashlib.sha256(data).hexdigest() != approved[rel]:
        raise Denied()
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        raise Denied()
    return data, text


def _truthy(value: object) -> bool:
    return (
        value is True
        or value == 1
        or (isinstance(value, str) and value.strip().lower() in ("true", "yes", "1", "on"))
    )


def _opt_out(fm: dict) -> bool:
    if any(_truthy(fm.get(key)) for key in OPT_OUT_KEYS):
        return True
    for key in ("index", "searchable", "search", "remember", "memory"):
        value = fm.get(key)
        if value is False or value == 0 or (
            isinstance(value, str) and value.strip().lower() in ("false", "no", "off", "0")
        ):
            return True
    return False


def _contains_secret(text: str) -> bool:
    for line in text.splitlines():
        for _name, pattern in gitmark.SECRET_PATTERNS:
            for match in pattern.finditer(line):
                value = match.group(match.lastindex or 0)
                if gitmark.PLACEHOLDER_RE.match(value.strip()):
                    continue
                return True
    return False


def _eligible(text: str) -> dict | None:
    """Return metadata only for an active, non-opted-out, secret-free revision."""
    try:
        fm = gitmark.parse_frontmatter(text) or {}
        if not isinstance(fm, dict):
            return None
        if str(fm.get("status", "")).strip().lower() != "active":
            return None
        if _opt_out(fm) or _FORGET.search(text):
            return None
        if _contains_secret(text):
            return None
        parse_when = getattr(gitmark, "_parse_when", None)
        when = parse_when(fm.get("stale_after")) if parse_when else None
        return {
            "trust": gitmark.trust_tier(fm),
            "stale_at": when.timestamp() if when is not None else None,
        }
    except Exception:
        return None


def _copy(rel: str, data: bytes) -> None:
    if projection is None:
        raise Denied()
    dest = projection / rel
    dest.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd = os.open(
        dest,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
        0o600,
    )
    with os.fdopen(fd, "wb") as out:
        out.write(data)


def _open_corpus(root_arg: object, files: object, temp_arg: object) -> dict[str, dict]:
    global root, projection, approved, corpus
    if not isinstance(root_arg, str) or not isinstance(files, dict):
        raise Denied()
    given = Path(root_arg)
    if not given.is_absolute() or given.is_symlink():
        raise Denied()
    try:
        real = given.resolve(strict=True)
    except OSError:
        raise Denied()
    if not real.is_dir():
        raise Denied()
    if not isinstance(temp_arg, str):
        raise Denied()
    target = Path(temp_arg)
    if not target.is_absolute() or target.is_symlink() or not target.is_dir():
        raise Denied()
    if not target.name.startswith(PROJECTION_PREFIX):
        raise Denied()
    if target.resolve().is_relative_to(real):
        raise Denied()
    info = target.stat()
    if info.st_uid != os.getuid() or (info.st_mode & 0o077):
        raise Denied()
    if any(target.iterdir()):
        raise Denied()
    checked: dict[str, str] = {}
    for rel, digest in files.items():
        rel = _approved_path(rel)
        if not isinstance(digest, str) or not _HASH.fullmatch(digest):
            raise Denied()
        checked[rel] = digest
    # A symlinked approved path (or parent) is an authorization error, not content drift.
    for rel in checked:
        path = real / rel
        if path.is_symlink() or os.path.realpath(path) != str(path) or not path.is_file():
            raise Denied()
    root = real
    approved = checked
    projection = target
    os.chmod(projection, 0o700)
    available: dict[str, dict] = {}
    for rel, digest in checked.items():
        # Missing, unreadable or changed approved bytes make the whole binding stale.
        try:
            data, text = _read_verified(rel)
        except (Denied, OSError):
            raise Denied()
        meta = _eligible(text)
        if meta is None:
            # Deliberate exclusion (inactive, opt-out, remembered-off, secret) before copy.
            continue
        _copy(rel, data)
        # Eligibility is a property of these exact approved bytes; cache it in the manifest.
        available[rel] = {
            "revision": digest,
            "trust": meta["trust"],
            "stale_at": meta["stale_at"],
        }
    corpus = available
    return available


def _ensure_index() -> None:
    global indexed, index_failed
    if indexed:
        return
    if index_failed or projection is None:
        raise Denied()
    try:
        gitmark.cmd_index(projection)
    except (Exception, SystemExit):
        index_failed = True
        raise Denied()
    indexed = True


def _recheck_corpus() -> None:
    """Every indexed source must still match its approved revision before ranking."""
    for rel in corpus:
        try:
            _digest_verified(rel)
        except (Denied, OSError):
            raise Denied()


def _stale_now(stale_at: object) -> bool:
    return isinstance(stale_at, (int, float)) and time.time() >= stale_at


def _search(query: object, limit: object) -> list[dict]:
    if not isinstance(query, str) or not query.strip() or len(query) > MAX_QUERY:
        raise Denied()
    if isinstance(limit, bool) or not isinstance(limit, int):
        raise Denied()
    limit = max(1, min(limit, 5))
    _ensure_index()
    _recheck_corpus()
    try:
        # Native k, exactly as the CLI: no surplus candidate pool changes ranking.
        rows = gitmark.cmd_search(projection, query, limit)
    except (Exception, SystemExit):
        raise Denied()
    if not isinstance(rows, list):
        raise Denied()
    out: list[dict] = []
    seen: set[str] = set()
    for row in rows:
        # Every hit is rechecked again to close the race with ranking.
        if not isinstance(row, dict):
            raise Denied()
        rel = row.get("path")
        if not isinstance(rel, str) or rel not in corpus or rel in seen:
            raise Denied()
        try:
            _data, text = _read_verified(rel)
        except (Denied, OSError):
            raise Denied()
        entry = corpus[rel]
        line = row.get("line")
        heading = row.get("heading")
        snippet = row.get("snippet")
        if isinstance(line, bool) or not isinstance(line, int) or line < 1:
            line = 1
        if not isinstance(heading, str):
            heading = ""
        if not isinstance(snippet, str):
            raise Denied()
        seen.add(rel)
        out.append(
            {
                "id": rel,
                "revision": entry["revision"],
                "heading": heading,
                "line": line,
                "snippet": snippet,
                "trust": entry["trust"],
                "status": "active",
                "stale": _stale_now(entry["stale_at"]),
                "text": text,
            }
        )
    return out


def _read(rel: object, revision: object) -> dict:
    if not isinstance(rel, str) or rel not in corpus:
        raise Denied()
    if not isinstance(revision, str) or revision != corpus[rel]["revision"]:
        raise Denied()
    _data, text = _read_verified(rel)
    return {"id": rel, "revision": revision, "text": text}


def _generation(available: dict[str, dict]) -> str:
    digest = hashlib.sha256()
    for rel in sorted(available):
        digest.update(rel.encode("utf-8"))
        digest.update(b"\0")
        digest.update(available[rel]["revision"].encode("ascii"))
        digest.update(b"\n")
    return digest.hexdigest()


def _cleanup() -> None:
    global projection
    current = projection
    projection = None
    if current is not None:
        shutil.rmtree(current, ignore_errors=True)


def _stop(_signum, _frame) -> None:
    _cleanup()
    os._exit(0)


def _reply(payload: dict) -> None:
    sys.stdout.write(json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def main() -> int:
    global gitmark
    sys.dont_write_bytecode = True
    if len(sys.argv) != 2:
        return 1
    try:
        gitmark = _load_gitmark(sys.argv[1])
    except BaseException:
        # No source, path or traceback on the wire.
        return 1
    sys.stdin.reconfigure(encoding="utf-8", errors="strict")
    sys.stdout.reconfigure(encoding="utf-8")
    try:
        for raw in sys.stdin:
            if not raw.strip():
                continue
            request_id = None
            try:
                request = json.loads(raw)
                if not isinstance(request, dict):
                    raise Denied()
                request_id = request.get("id")
                if isinstance(request_id, bool) or not isinstance(request_id, int):
                    raise Denied()
                command = request.get("cmd")
                if command == "open":
                    if root is not None or projection is not None:
                        raise Denied()
                    available = _open_corpus(
                        request.get("root"), request.get("files"), request.get("temp")
                    )
                    _reply(
                        {
                            "id": request_id,
                            "ok": True,
                            "ready": True,
                            "temp": str(projection),
                            "generation": _generation(available),
                        }
                    )
                elif command == "search":
                    _reply(
                        {
                            "id": request_id,
                            "ok": True,
                            "rows": _search(request.get("query"), request.get("limit", 5)),
                        }
                    )
                elif command == "read":
                    _reply(
                        {
                            "id": request_id,
                            "ok": True,
                            "source": _read(request.get("path"), request.get("revision")),
                        }
                    )
                elif command == "close":
                    _reply({"id": request_id, "ok": True})
                    break
                else:
                    raise Denied()
            except Denied:
                _reply({"id": request_id, "ok": False, "error": "denied"})
            except (Exception, SystemExit):
                _reply({"id": request_id, "ok": False, "error": "unavailable"})
    finally:
        _cleanup()
    return 0


atexit.register(_cleanup)
signal.signal(signal.SIGTERM, _stop)
signal.signal(signal.SIGINT, _stop)

if __name__ == "__main__":
    raise SystemExit(main())
