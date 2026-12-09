#!/usr/bin/env bash
# Build a probe example on sb-build and run it on sb-target (elevated: the driver's devices
# only let SYSTEM and Administrators in). Arguments go to the probe. Which probe depends on
# the name this script is run by:
#   driver-probe.sh   sb-engine's driver_probe: the stream device (D6), engine rings
#     tools/vm/driver-probe.sh --hostile
#     tools/vm/driver-probe.sh --from 2 --to 1 --seconds 10 [--tamper] [--abandon]
#   control-probe.sh  sb-controller's control_probe: the control device (D7), endpoints
#     tools/vm/control-probe.sh --hostile
#     tools/vm/control-probe.sh create speaker "Discord" [--id 3] | list | destroy 3 | ...
#   ... --no-build ...      (reuse the last build)
# See the examples' top comments for what each mode checks.
set -euo pipefail
source "$(dirname "$0")/config.sh"

BUILD=1
if [[ ${1:-} == --no-build ]]; then BUILD=0; shift; fi
# Its own target dir: the static CRT (sb-target has no VC++ runtime installed) changes the
# flags, which would otherwise rebuild the main workspace's artifacts every time.
case $(basename "$0") in
  control-probe.sh) PROBE=control_probe; PKG=sb-controller; FEATURES="" ;;
  *)                PROBE=driver_probe;  PKG=sb-engine;     FEATURES="--features driver" ;;
esac
EXE=target/probe/x86_64-pc-windows-msvc/release/examples/$PROBE.exe
LOCAL=$REPO_DIR/target/vm/$PROBE.exe

if (( BUILD )); then
  wait_ssh build 120
  sync_tree
  info "Building $PROBE on sb-build"
  # 2>&1 into plain strings: Windows PowerShell turns a native command's stderr (cargo's
  # progress and warnings) into error records otherwise.
  vm_ps sb-build "Set-Location '$REMOTE_SRC'
    \$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
    cargo build --target-dir target\\probe --release -p $PKG $FEATURES --example $PROBE --target x86_64-pc-windows-msvc 2>&1 |
      ForEach-Object { \$_.ToString() } | Select-String -Pattern '^(error|warning: unused)' -Context 0,4 | ForEach-Object { \$_.ToString() }
    exit \$LASTEXITCODE" || die "build failed"
  mkdir -p "$(dirname "$LOCAL")"
  "${SCP[@]}" -q "sb-build:C:/src/soundboard/$EXE" "$LOCAL"
fi
[[ -f $LOCAL ]] || die "no $LOCAL: run without --no-build first"

wait_ssh target 120
vm_ps sb-target "New-Item -ItemType Directory -Force C:\\deploy | Out-Null"
"${SCP[@]}" -q "$LOCAL" "sb-target:C:/deploy/$PROBE.exe"
# Quote each argument for PowerShell (names have spaces).
ps_args=""
for a in "$@"; do ps_args+=" '${a//\'/\'\'}'"; done
# 2>&1: the probe's errors go to stderr.
vm_ps sb-target "& C:\\deploy\\$PROBE.exe$ps_args 2>&1 | ForEach-Object { \$_.ToString() }; exit \$LASTEXITCODE"
