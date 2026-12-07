#!/bin/sh
set -eu

# Public Windows preview from Git Bash, with an empty profile for each run.
cd -- "$(dirname -- "$0")"
profile_parent=$(cd -- "${TMPDIR:-/tmp}" && pwd -P)
voice_profile=$(mktemp -d "$profile_parent/darkboard-voice-preview.XXXXXXXX")

cleanup_profile() {
    profile_path=$(cd -- "$voice_profile" 2>/dev/null && pwd -P) || return
    [ "$profile_path" = "$voice_profile" ] || return
    case "$profile_path" in
        "$profile_parent"/darkboard-voice-preview.*) rm -rf -- "$profile_path" ;;
    esac
}
trap cleanup_profile EXIT
LOCALAPPDATA=$(cygpath -aw "$voice_profile")
export LOCALAPPDATA

cargo run --locked --offline --no-default-features \
    --features renderer-software,home-platform,ai-voice --bin darkboard-poc
