#!/usr/bin/env bash
# Runs a command that uses the screen (launching the app, screenshots, windowed benches,
# anything with sound) only when nobody else is. One holder at a time, first come, first
# served. Same options as heavy.sh (--try, --status).
#
#   scripts/screen.sh powershell -File my-ui-check.ps1
#   scripts/screen.sh --status
#
# Hold it for the whole visual check (launch, interact, screenshot, close), not per step:
# put the steps in one script and run that script through screen.sh.
# The screen lock has no cooldown: it guards the display, not the machine's temperature.
FRAMECUT_HEAVY_QUEUE=screen FRAMECUT_HEAVY_SLOTS=1 FRAMECUT_HEAVY_COOLDOWN=0 exec "$(dirname "$0")/heavy.sh" "$@"
