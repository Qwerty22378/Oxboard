#!/usr/bin/env bash
# Build sb-engine's driver_probe example on sb-build and run it on sb-target (elevated: the
# stream device only lets SYSTEM and Administrators in). Arguments go to the probe:
#   tools/vm/driver-probe.sh --hostile
#   tools/vm/driver-probe.sh --from 2 --to 1 --seconds 10 [--tamper] [--abandon]
#   tools/vm/driver-probe.sh --no-build ...      (reuse the last build)
# See crates/sb-engine/examples/driver_probe.rs for what each mode checks.
set -euo pipefail
source "$(dirname "$0")/config.sh"

BUILD=1
if [[ ${1:-} == --no-build ]]; then BUILD=0; shift; fi
# Its own target dir: the static CRT (sb-target has no VC++ runtime installed) changes the
# flags, which would otherwise rebuild the main workspace's artifacts every time.
EXE=target/probe/x86_64-pc-windows-msvc/release/examples/driver_probe.exe
LOCAL=$REPO_DIR/target/vm/driver_probe.exe

if (( BUILD )); then
  wait_ssh build 120
  sync_tree
  info "Building driver_probe on sb-build"
  # 2>&1 into plain strings: Windows PowerShell turns a native command's stderr (cargo's
  # progress and warnings) into error records otherwise.
  vm_ps sb-build "Set-Location '$REMOTE_SRC'
    \$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
    cargo build --target-dir target\\probe --release -p sb-engine --features driver --example driver_probe --target x86_64-pc-windows-msvc 2>&1 |
      ForEach-Object { \$_.ToString() } | Select-String -Pattern '^(error|warning: unused)' -Context 0,4 | ForEach-Object { \$_.ToString() }
    exit \$LASTEXITCODE" || die "build failed"
  mkdir -p "$(dirname "$LOCAL")"
  "${SCP[@]}" -q "sb-build:C:/src/soundboard/$EXE" "$LOCAL"
fi
[[ -f $LOCAL ]] || die "no $LOCAL: run without --no-build first"

wait_ssh target 120
vm_ps sb-target "New-Item -ItemType Directory -Force C:\\deploy | Out-Null"
"${SCP[@]}" -q "$LOCAL" sb-target:C:/deploy/driver_probe.exe
# 2>&1: the probe's errors go to stderr.
vm_ps sb-target "& C:\\deploy\\driver_probe.exe $* 2>&1 | ForEach-Object { \$_.ToString() }; exit \$LASTEXITCODE"
