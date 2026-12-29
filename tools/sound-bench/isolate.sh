set -eu
# Check the namespace before starting even the session bus. An abstract
# socket has no file, but has a name in /proc/net/unix too.
test -f /.dockerenv
test ! -e /dev/snd
test "$(wc -l < /proc/net/route)" = 1
awk 'NR > 1 && NF > 7 { print "Unexpected socket", $8; exit 1 }' /proc/net/unix
test -z "${PIPEWIRE_REMOTE-}${PIPEWIRE_RUNTIME_DIR-}${PULSE_SERVER-}${XDG_RUNTIME_DIR-}"
test -z "$(find /run /tmp /dev /root /home -type s -print -quit)"
XDG_RUNTIME_DIR=$(mktemp -d /run/audio.XXXXXX)
export XDG_RUNTIME_DIR
export PIPEWIRE_RUNTIME_DIR=$XDG_RUNTIME_DIR
export PIPEWIRE_REMOTE=pipewire-0
mkdir /run/systemd /run/systemd/seats /run/systemd/sessions /run/systemd/users
exec dbus-run-session -- python3 -u bench.py
