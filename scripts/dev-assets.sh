#!/usr/bin/env bash
# Development only: keep the stylesheet and scripts the running app serves from
# disk current, so a style edit shows without a Rust rebuild. The asset watcher
# runs it on each change, and start-app.sh runs it once before that.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
source="$root/apps/base/ui/assets"
out="${BILIBI_DEV_ASSETS:-$root/.local/dev/assets}"
mkdir -p "$out"
# Copy each script under the name the app reads. The app still concatenates the
# hook bundle and writes the live limits, exactly as for the embedded copies.
for file in hooks.js code_input.js colour_input.js combobox.js secrets.js \
    disclosure.js widgets.js step_up_code.js confirm_phrase.js clipboard.js date_input.js \
    filter_sheet.js switch_input.js chat.js chart_fit.js inline.js upload.js \
    tiling.js drops.js flex_table.js worksheet.js datetime.js calendar.js \
    board.js app_frame.js shell.js ui.js live.js live_replies.js live_patch.js \
    live_intents.js live_navigation.js; do
    cp -- "$source/$file" "$out/$file"
done
cp -- "$source/vendor/topbar.js" "$out/topbar.js"
cp -- "$source/static/ui-feedback-driver.js" "$out/ui-feedback-driver.js"
exec "$root/scripts/build-assets.sh" --output "$out/app.css"
