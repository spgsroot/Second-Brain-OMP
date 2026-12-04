"""Persistent GitMark search worker: one interpreter, many cmd_search calls.

Protocol (newline-delimited JSON):
  in : {"id": <n>, "query": "...", "limit": <k>}
  out: {"ready": true} once after import
       {"id": <n>, "ok": true, "results": [...]} | {"id": <n>, "ok": false, "error": "..."}
"""
import importlib.util
import json
import pathlib
import sys
import traceback

script, root = sys.argv[1], pathlib.Path(sys.argv[2])

spec = importlib.util.spec_from_file_location("gitmark_backend", script)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

print(json.dumps({"ready": True}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    try:
        results = mod.cmd_search(root, req["query"], int(req.get("limit", 8)))
        print(json.dumps({"id": rid, "ok": True, "results": results}, ensure_ascii=False), flush=True)
    except (Exception, SystemExit) as e:
        traceback.print_exc(file=sys.stderr)
        print(json.dumps({"id": rid, "ok": False, "error": str(e)}, ensure_ascii=False), flush=True)
