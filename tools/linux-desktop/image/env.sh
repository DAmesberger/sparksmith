# Sourced by `linux-desktop exec`: the session's environment for a command
# run with `docker exec` (sway's socket path changes per start).
umask 022
export XDG_RUNTIME_DIR=/tmp/runtime-tester
export WAYLAND_DISPLAY=wayland-1
export DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus
export SWAYSOCK=$(ls "$XDG_RUNTIME_DIR"/sway-ipc.*.sock 2>/dev/null | head -n 1)
[ -f "$XDG_RUNTIME_DIR/display" ] && export DISPLAY=$(cat "$XDG_RUNTIME_DIR/display")
grep -q "^software" "$XDG_RUNTIME_DIR/renderer" 2>/dev/null && export LIBGL_ALWAYS_SOFTWARE=1
