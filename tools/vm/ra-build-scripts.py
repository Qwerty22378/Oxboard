#!/usr/bin/env python3
"""rust-analyzer's build-script command for crates/sb-driver (cargo.buildScripts.overrideCommand).

Runs the usual `cargo check --message-format=json` locally, which builds the proc macros and
every build script that works on Linux, then swaps in the outputs of the WDK build scripts
(wdk-sys, wdk, sb-driver, ...) that tools/vm/lsp-sync.sh copied from sb-build. Those fail here
(no WDK), and without their OUT_DIR and cfgs rust-analyzer sees no bindings at all.

Usage (from the crate root, as rust-analyzer runs it):
    ra-build-scripts.py [cargo check args...]
"""

import json
import os
import subprocess
import sys

saved_path = os.path.join("target", "lsp", "build-scripts.jsonl")
try:
    with open(saved_path) as f:
        saved = [json.loads(line) for line in f if line.strip()]
except FileNotFoundError:
    saved = []
    print(f"{saved_path} missing: run tools/vm/lsp-sync.sh (WDK bindings unavailable)", file=sys.stderr)

ids = {m["package_id"] for m in saved}
cmd = ["cargo", "check", "--quiet", "--workspace", "--all-targets", "--keep-going",
       "--message-format=json", *sys.argv[1:]]
proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
for line in proc.stdout:
    try:
        m = json.loads(line)
    except json.JSONDecodeError:
        continue
    reason = m.get("reason")
    if reason == "build-finished":
        continue  # one is sent below; the local build always "fails" on the WDK build scripts
    if reason == "build-script-executed" and m["package_id"] in ids:
        continue
    if reason == "compiler-message" and m.get("package_id") in ids:
        continue
    sys.stdout.write(line)
proc.wait()

for m in saved:
    print(json.dumps(m))
print(json.dumps({"reason": "build-finished", "success": True}))
