#!/usr/bin/env bash
# Check an endpoint's audio on sb-target: record a capture endpoint, optionally while
# playing a 440 Hz tone into a render endpoint, and print level and dropouts every 500 ms.
#   tools/vm/audio-test.sh --capture 'Microphone (Soundboard Cable)' [--render 'Speakers (Soundboard Cable)']
#                          [--seconds 8] [--tone 2:6]
# Defaults test the cable: tone into its speaker from 2 s to 6 s, recorded from its mic.
# Expect silence before and after the tone, peak ~0.5 and no silent blocks while it plays.
set -euo pipefail
source "$(dirname "$0")/config.sh"

CAPTURE='Microphone (Soundboard Cable)'; RENDER='Speakers (Soundboard Cable)'; SECONDS_=8; TONE=2:6
while (( $# )); do
  case $1 in
    --capture) CAPTURE=$2; shift 2 ;;
    --render) RENDER=$2; shift 2 ;;
    --no-render) RENDER=''; shift ;;
    --seconds) SECONDS_=$2; shift 2 ;;
    --tone) TONE=$2; shift 2 ;;
    *) die "unknown option $1" ;;
  esac
done

wait_ssh target 120
vm_ps sb-target "New-Item -ItemType Directory -Force C:\\deploy | Out-Null"
"${SCP[@]}" -q "$VM_DIR/audio-test.ps1" sb-target:C:/deploy/audio-test.ps1
# -File can't take an empty argument, so leave -Render out when there's nothing to play.
render_arg=""; [[ -n $RENDER ]] && render_arg="-Render '$RENDER'"
# Bypass: the target's execution policy blocks script files.
vm_ps sb-target "powershell -NoProfile -ExecutionPolicy Bypass -File C:\\deploy\\audio-test.ps1 -Capture '$CAPTURE' $render_arg -Seconds $SECONDS_ -ToneFrom ${TONE%%:*} -ToneTo ${TONE##*:}; exit \$LASTEXITCODE" \
  || die "audio test failed"
