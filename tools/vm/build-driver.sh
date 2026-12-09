#!/usr/bin/env bash
# Build a driver on sb-build from the current working tree and copy the package back.
#   tools/vm/build-driver.sh [--dir crates/sb-driver] [--out <package dir, repo-relative>] [-- build command...]
# Defaults: builds in ./crates/sb-driver with `cargo make`, then fetches the newest package dir:
# `<crate>_package` (what wdk-build 0.6's `cargo make` writes; newer releases write `package`)
# holding an .inf and a .sys, under target/ or <dir>/target/. "Newest" is by its .sys, since overwriting files inside a
# folder doesn't change the folder's own timestamp.
# Package lands in target/vm/<name>/ locally (a bare `package` becomes `<dir>_package`);
# pass that to deploy-driver.sh.
set -euo pipefail
source "$(dirname "$0")/config.sh"

DIR=crates/sb-driver; OUT=""; CMD="cargo make"
while (( $# )); do
  case $1 in
    --dir) DIR=$2; shift 2 ;;
    --out) OUT=$2; shift 2 ;;
    --) shift; CMD="$*"; break ;;
    *) die "unknown option $1" ;;
  esac
done

wait_ssh build 120

sync_tree

# wdk-build signs with CN=WDRLocalTestCert from CurrentUser\WDRTestCertStore and only makes a new
# one when none exists. Over SSH with key auth, Windows can't decrypt a user's private keys (no
# password to unlock DPAPI), so a cert made in an earlier session stays in the store with an
# unusable key and signtool finds "no certificates that met all the given criteria". Drop such a
# cert so cargo make generates a fresh one in this session. deploy-driver.sh trusts whatever
# certificate ships in the package, so a new one per session costs nothing.
vm_ps sb-build "
  Get-ChildItem Cert:\\CurrentUser\\WDRTestCertStore -ErrorAction SilentlyContinue |
    Where-Object Subject -eq 'CN=WDRLocalTestCert' | ForEach-Object {
      \$usable = \$false
      try { \$usable = [System.Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPrivateKey(\$_) -ne \$null } catch {}
      if (-not \$usable) { Remove-Item \$_.PSPath -DeleteKey -ErrorAction SilentlyContinue; Remove-Item \$_.PSPath -ErrorAction SilentlyContinue; 'Dropped WDRLocalTestCert (private key unusable in this session); cargo make makes a new one' }
    }"

info "Building in $DIR: $CMD"
start=$SECONDS
vm_ps sb-build "Set-Location '$REMOTE_SRC\\${DIR//\//\\}'; $CMD; exit \$LASTEXITCODE" || die "build failed"
info "Build took $((SECONDS - start))s"

if [[ -z $OUT ]]; then
  OUT=$(vm_ps sb-build "
    '$REMOTE_SRC\\target', '$REMOTE_SRC\\${DIR//\//\\}\\target' | Where-Object { Test-Path \$_ } |
      ForEach-Object { Get-ChildItem \$_ -Recurse -Directory -ErrorAction SilentlyContinue } |
      Where-Object { \$_.Name -eq 'package' -or \$_.Name -like '*_package' } |
      ForEach-Object {
        \$sys = Get-ChildItem \$_.FullName -Filter *.sys -File | Sort-Object LastWriteTime | Select-Object -Last 1
        if (\$sys -and (Get-ChildItem \$_.FullName -Filter *.inf -File)) { [pscustomobject]@{ Dir = \$_.FullName; Time = \$sys.LastWriteTime } }
      } |
      Sort-Object Time | Select-Object -Last 1 |
      ForEach-Object { \$_.Dir.Substring('$REMOTE_SRC'.Length + 1) }")
  [[ -n $OUT ]] || die "no package directory (.inf + .sys) found under target/ or $DIR/target/; pass --out"
fi
OUT=${OUT//\\//}
NAME=$(basename "$OUT")
[[ $NAME == package ]] && NAME="$(basename "$DIR")_package"
LOCAL=$REPO_DIR/target/vm/$NAME
rm -rf "$LOCAL"; mkdir -p "$(dirname "$LOCAL")"
"${SCP[@]}" -q -r "sb-build:C:/src/soundboard/$OUT" "$LOCAL"
info "Package: ${LOCAL#$REPO_DIR/}"
ls -1 "$LOCAL"
