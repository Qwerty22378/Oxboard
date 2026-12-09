#!/usr/bin/env bash
# Give rust-analyzer on this machine the driver's generated bindings, so completion, hover and
# go-to-definition work for every WDK/WDF/ACX function, type and constant.
#   tools/vm/lsp-sync.sh
# The bindings (wdk-sys's from the WDK headers, sb-driver's from acx.h) are made by build
# scripts that need the WDK, so they can only run on sb-build. This runs `cargo check` there,
# copies those build scripts' outputs (OUT_DIR and cfgs) to crates/sb-driver/target/lsp/, and
# tools/vm/ra-build-scripts.py hands them to rust-analyzer instead of the local build scripts,
# which fail on Linux. Run it again after changing build.rs or the wdk crate versions, then
# :LspRestart in nvim.
set -euo pipefail
source "$(dirname "$0")/config.sh"

DIR=crates/sb-driver
# Crates whose build scripts need the WDK. Everything else builds fine on Linux.
PKGS=(wdk wdk-sys wdk-alloc wdk-panic sb-driver)
LSP_DIR=$REPO_DIR/$DIR/target/lsp
WIN_DIR="$REMOTE_SRC\\${DIR//\//\\}"

wait_ssh build 120
sync_tree

info "cargo check on sb-build"
msgs=$(vm_ps sb-build "
  Set-Location '$WIN_DIR'
  # The build scripts run before the crate compiles, so their outputs are here even when
  # the driver's own code has errors (and then cargo exits 1, which is fine).
  cargo check --message-format=json 2>\$null | Where-Object { \$_ -match '\"reason\":\"build-script-executed\"' }
  exit 0")

# Keep only PKGS; note each one's out dir relative to target\debug\build.
pkgs_re=$(IFS='|'; echo "${PKGS[*]}")
sel=$(python3 -I -c '
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line.startswith("{"):
        continue
    m = json.loads(line)
    # registry+...#wdk-sys@0.5.2, or path+file:///C:/src/soundboard/crates/sb-driver#0.1.0
    src, frag = m["package_id"].split("#")
    name = frag.split("@")[0] if "@" in frag else src.rstrip("/").split("/")[-1]
    if name in sys.argv[1].split("|"):
        print(json.dumps(m))
' "$pkgs_re" <<<"$msgs")
found=$(wc -l <<<"$sel")
(( found == ${#PKGS[@]} )) || die "expected ${#PKGS[@]} build scripts (${PKGS[*]}), got $found; does the driver build on sb-build?"

# out dirs, e.g. wdk-sys-1bd47423b83f7d3d\out
rel=$(python3 -I -c '
import json, sys
for line in sys.stdin:
    d = json.loads(line)["out_dir"].replace("/", "\\")
    print("\\".join(d.split("\\")[-2:]))
' <<<"$sel")

info "Copying ${#PKGS[@]} build-script outputs"
vm_ps sb-build "
  Set-Location '$WIN_DIR\\target\\debug\\build'
  tar -czf C:\\src\\lsp-out.tgz $(tr '\n' ' ' <<<"${rel//\\//}")
  if (\$LASTEXITCODE) { exit \$LASTEXITCODE }" >/dev/null || die "tar on sb-build failed"
rm -rf "$LSP_DIR"; mkdir -p "$LSP_DIR/out"
"${SCP[@]}" -q sb-build:C:/src/lsp-out.tgz "$LSP_DIR/out.tgz"
tar -C "$LSP_DIR/out" -xzf "$LSP_DIR/out.tgz"; rm "$LSP_DIR/out.tgz"

# Generated code can embed absolute sb-build paths: wdk-sys's call_unsafe_wdf_function_binding!
# hands its proc macro the path of types.rs to read. Point them at the local copies.
python3 -I -c '
import pathlib, re, sys
lsp = sys.argv[1]
pat = re.compile(r"C:\\src\\soundboard\\crates\\sb-driver\\target\\debug\\build\\([^\"]*)")
for f in pathlib.Path(lsp, "out").rglob("*.rs"):
    s = f.read_text(errors="surrogateescape")
    t = pat.sub(lambda m: lsp + "/out/" + m.group(1).replace("\\", "/"), s)
    if t != s:
        f.write_text(t, errors="surrogateescape")
        print(f"  rewrote sb-build paths in {f.name}", file=sys.stderr)
' "$LSP_DIR"

# Point the messages at the local copies and the local checkout.
python3 -I -c '
import json, sys
lsp, repo = sys.argv[1], sys.argv[2]
for line in sys.stdin:
    m = json.loads(line)
    d = m["out_dir"].replace("\\", "/").split("/")
    m["out_dir"] = f"{lsp}/out/{d[-2]}/{d[-1]}"
    m["package_id"] = m["package_id"].replace("path+file:///C:/src/soundboard", "path+file://" + repo)
    m["linked_libs"], m["linked_paths"] = [], []
    print(json.dumps(m))
' "$LSP_DIR" "$REPO_DIR" <<<"$sel" > "$LSP_DIR/build-scripts.jsonl"

info "Done: $(du -sh "$LSP_DIR" | cut -f1) in ${LSP_DIR#$REPO_DIR/}. Restart rust-analyzer (:LspRestart)."
