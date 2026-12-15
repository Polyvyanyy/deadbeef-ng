#!/usr/bin/env bash
# Exercise native PipeWire against a private, software-only graph.
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
cd -- "$root"
for program in dbus-run-session pipewire wireplumber pw-cli; do
    if ! command -v "$program" >/dev/null; then
        printf 'Missing program: %s\n' "$program" >&2
        exit 1
    fi
done

dbus-run-session -- bash -eu <<'SESSION'
set -o pipefail
runtime=$(mktemp -d /tmp/ddb-pipewire.XXXXXX)
pw=
wp=
cleanup() {
    status=$?
    trap - EXIT
    if (( status != 0 )); then
        for log in "$runtime/pipewire.log" "$runtime/wireplumber.log"; do
            [[ ! -f $log ]] || cat -- "$log" >&2
        done
    fi
    if [[ -n $wp ]]; then kill "$wp" 2>/dev/null || true; fi
    if [[ -n $pw ]]; then kill "$pw" 2>/dev/null || true; fi
    wait || true
    rm -rf -- "$runtime"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

unset PIPEWIRE_CONFIG_DIR PIPEWIRE_CONFIG_NAME PIPEWIRE_CONFIG_PREFIX PIPEWIRE_PROPS
unset WIREPLUMBER_CONFIG_DIR WIREPLUMBER_CONFIG_FILE WIREPLUMBER_DATA_DIR
export PIPEWIRE_RUNTIME_DIR="$runtime"
export PIPEWIRE_REMOTE=pipewire-0
export XDG_RUNTIME_DIR="$runtime"
export XDG_CONFIG_HOME="$runtime/config"
export XDG_STATE_HOME="$runtime/state"
export XDG_CACHE_HOME="$runtime/cache"
mkdir -p "$XDG_CONFIG_HOME/wireplumber/wireplumber.conf.d"
cat > "$XDG_CONFIG_HOME/wireplumber/wireplumber.conf.d/no-hardware.conf" <<'CONF'
wireplumber.profiles = {
  main = {
    monitor.alsa = disabled
    monitor.alsa-midi = disabled
    monitor.bluez = disabled
    monitor.bluez-midi = disabled
    monitor.v4l2 = disabled
    monitor.libcamera = disabled
  }
}
CONF

pipewire >"$runtime/pipewire.log" 2>&1 &
pw=$!
for _ in {1..60}; do
    if [[ -S $runtime/pipewire-0 ]]; then break; fi
    kill -0 "$pw"
    sleep 0.05
done
[[ -S $runtime/pipewire-0 ]]

wireplumber >"$runtime/wireplumber.log" 2>&1 &
wp=$!
pw-cli create-node adapter '{ factory.name=support.null-audio-sink node.name=ddb-test-null media.class=Audio/Sink object.linger=true audio.position=[ FL FR ] }'
ready=false
for _ in {1..60}; do
    kill -0 "$wp"
    if pw-cli list-objects Node | grep -F 'node.name = "ddb-test-null"' >/dev/null; then
        ready=true
        break
    fi
    sleep 0.05
done
if ! "$ready"; then
    printf '%s\n' 'The private software sink did not start.' >&2
    exit 1
fi

DDB_TEST_PIPEWIRE_SINK=ddb-test-null cargo test --offline --locked -p ddb-output-pipewire \
    live_pipewire -- --ignored --nocapture
SESSION
