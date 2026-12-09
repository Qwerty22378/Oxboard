#!/usr/bin/env bash
# Restart the driver's device(s) on sb-target, so the driver unloads and loads again
# (EvtDriverUnload, then DriverEntry and EvtDriverDeviceAdd: watch them in tools/vm/vm.sh kd).
#   tools/vm/restart-driver.sh [--name 'Soundboard Virtual Audio Device']
# Finds the device by its friendly name, since devgen gives it a new instance ID on every
# deploy. Wildcards (*) work in --name. The driver only unloads once all of its devices are
# stopped, so every match is restarted.
set -euo pipefail
source "$(dirname "$0")/config.sh"

NAME='Soundboard Virtual Audio Device'
while (( $# )); do
  case $1 in
    --name) NAME=$2; shift 2 ;;
    *) die "unknown option $1" ;;
  esac
done

wait_ssh target 120

vm_ps sb-target "
  \$devs = @(Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object FriendlyName -like '$NAME')
  if (-not \$devs) {
    \"No present device named '$NAME'. Devices that look related:\"
    Get-PnpDevice -PresentOnly | Where-Object { \$_.FriendlyName -like '*Soundboard*' -or \$_.InstanceId -like 'ROOT\\DEVGEN\\*' } |
      ForEach-Object { \"  [\$(\$_.Status)] \$(\$_.FriendlyName)  \$(\$_.InstanceId)\" }
    exit 1
  }
  \$failed = 0
  foreach (\$d in \$devs) {
    \"Restarting \$(\$d.FriendlyName)  \$(\$d.InstanceId)\"
    pnputil /restart-device \"\$(\$d.InstanceId)\" | Out-Null
    # 3010: restarted, but Windows wants a reboot to finish (the driver didn't unload).
    if (\$LASTEXITCODE -eq 3010) { '  pnputil: a reboot is needed to finish (the driver did not unload)' }
    elseif (\$LASTEXITCODE) { \"  pnputil failed (\$LASTEXITCODE)\"; \$failed = 1 }
  }
  Start-Sleep -Seconds 1
  \$devs | ForEach-Object { Get-PnpDevice -InstanceId \$_.InstanceId } |
    ForEach-Object { \"  now [\$(\$_.Status)] \$(\$_.Problem)\" }
  exit \$failed" || die "restart failed"
