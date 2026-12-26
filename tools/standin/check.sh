#!/usr/bin/env bash
# Runs a whole session of the service in its KVM mode, with the stand-in as the
# KVM, and says whether it passed:
#
#   check.sh SERVICE STANDIN
#
# Run it in the desktop of a virtual machine, as the desktop's user: it takes
# the mouse, the keyboard and the clipboard. The desktop is sway or an X
# server. SERVICE needs its --install-linux-access, and this script needs sudo
# without a password, the kernel module vhci-hcd, ffmpeg, and foot and wev under
# sway, or xterm, xdotool and xrandr under X.
set -euo pipefail

service=$1 standin=$2
work=$(mktemp -d)

fail() {
  echo "FAILED: $1. The logs are in $work." >&2
  exit 1
}

# Tells the stand-in a command. What it said before is no answer to it.
ask() {
  while read -r -t 0.05 -u "${kvm[0]}"; do :; done
  echo "$*" >&"${kvm[1]}"
}

# Waits for a line of the stand-in, whose groups are then in BASH_REMATCH.
hear() {
  local line deadline=$((SECONDS + 20))
  while ((SECONDS < deadline)); do
    if read -r -t 1 -u "${kvm[0]}" line && echo "$line" >> "$work/standin.log" &&
      [[ $line =~ $1 ]]; then
      return
    fi
  done
  fail "the stand-in did not say \"$1\""
}

# Waits until a command succeeds.
await() {
  for _ in {1..100}; do
    if "$@"; then return; fi
    sleep 0.1
  done
  fail "this did not become true: $*"
}

# A program that waits for a click, then takes a line that is typed.
cat > "$work/reader" <<READER
printf '\e[?1000h'
read -rsn 6
printf '\e[?1000l'
while read -rsn 1 -t 0.3; do :; done
touch "$work/clicked"
read -r line
echo "\$line" > "$work/typed"
READER

if [[ -n ${WAYLAND_DISPLAY:-} ]]; then
  terminal=(foot)
  # Fills each display with a window that logs where the pointer is in it.
  watch_pointer() {
    swaymsg -q 'for_window [app_id=wev] fullscreen enable'
    for display in $displays; do
      swaymsg -q focus output "${display#*-}"
      stdbuf -oL wev > "$work/$display.wev" 2>&1 &
      await grep -qs 'wl_keyboard\] enter' "$work/$display.wev"
    done
  }
  pointer() {
    grep -aE 'wl_pointer\] (enter|motion|leave)' "$work/$1.wev" | tail -n 1 |
      sed -nE 's/.*x, y: ([0-9]+)\.[0-9]+, ([0-9]+)\..*/\1 \2/p'
  }
else
  # Large enough to lie under the middle of any picture.
  terminal=(xterm -geometry 999x199+0+0 -e)
  watch_pointer() { :; }
  pointer() {
    local X Y left=0 top=0 wide
    eval "$(xdotool getmouselocation --shell)"
    read -r wide left top < <(xrandr | sed -nE \
      "s/^${1#*-} connected (primary )?([0-9]+)x[0-9]+\+([0-9]+)\+([0-9]+).*/\2 \3 \4/p")
    # A scanout of X can hold all displays, and so does the picture then.
    if ((width > wide)); then left=0 top=0; fi
    echo "$((X - left)) $((Y - top))"
  }
fi

# Whether the pointer is at this point of the picture, or a pixel beside it.
points_at() {
  local display=$1 x y
  ask move "$2" "$3"
  sleep 0.1
  read -r x y < <(pointer "$display") || return
  awk -v x="$x" -v y="$y" -v at_x="$2" -v at_y="$3" -v w="$width" -v h="$height" \
    'BEGIN { dx = x - at_x * (w - 1); dy = y - at_y * (h - 1)
             exit !(dx * dx <= 2.25 && dy * dy <= 2.25) }'
}

trap 'kill $(jobs -p) 2> /dev/null || true' EXIT
sudo modprobe vhci-hcd
coproc kvm { exec sudo "$standin" "$work/video.h264" 2>&1; }

hear '^fingerprint (.*)'
fingerprint=${BASH_REMATCH[1]}
"$service" --run > "$work/service.log" 2>&1 &
hear '^session closed, reason 3$'
"$service" --approve-kvm "$fingerprint" > /dev/null
hear '^info .*"displays":\[([^]]*)\]'
displays=$(tr -d '"' <<< "${BASH_REMATCH[1]}" | tr , ' ')
echo "ok: the session opens once its KVM is approved"

ask copy "text for the clipboard"
hear '^clipboard set, status 0$'
ask paste
hear '^clipboard status 0 text "text for the clipboard"$'
# shellcheck disable=SC2016 # The shell of the service does the sum.
ask run 'echo $((6 * 7))'
hear '^shell says .*[^0-9]42[^0-9]'
head -c 3000000 /dev/urandom > "$work/standin.bin"
ask send "$work/standin.bin"
hear '^file status 0 at (.*)'
cmp "$work/standin.bin" "${BASH_REMATCH[1]}" || fail "the file is not the one that was sent"
rm "${BASH_REMATCH[1]}"
echo "ok: clipboard, shell and file"

for display in $displays; do
  ask show "$display"
  hear '^stream begins, flags 3$'
done
ask pause
hear '^video on=0 .* error 0$'
ask resume
hear '^stream begins, flags 3$'
ask replug
hear '^stream begins, flags 3$'
echo "ok: the video begins again after a pause, and in a new session"

ask move 0.5 0.5
"${terminal[@]}" bash "$work/reader" 2> /dev/null &
clicked() { ask click; sleep 0.2; [[ -e $work/clicked ]]; }
await clicked
ask type "typed on the stand in"
typed() { [[ -s $work/typed ]]; }
await typed
[[ $(< "$work/typed") == "typed on the stand in" ]] || fail "other text was typed"
echo "ok: a click and typed text"

watch_pointer
for display in $displays; do
  ask pause
  hear '^video on=0 .* error 0$'
  ask show "$display"
  ask resume
  hear '^video on=1 size ([0-9]+)x([0-9]+)'
  width=${BASH_REMATCH[1]} height=${BASH_REMATCH[2]}
  hear '^stream begins, flags 3$'
  for point in "0.25 0.5" "0.5 0.5" "0 0" "1 1"; do
    # The first pictures of a stream may not name the place of the display.
    # shellcheck disable=SC2086 # A point is two arguments.
    await points_at "$display" $point
  done
  echo "ok: the pointer is where the viewer points on $display"
done

"$service" --forget-kvm "$fingerprint" > /dev/null
hear '^session closed, reason 0$'
echo "ok: the session ends once its KVM is no longer approved"

errors=$(ffmpeg -v error -i "$work/video.h264" -f null - 2>&1)
[[ -z $errors ]] || fail "the video has errors: $errors"
rm -rf "$work"
echo "PASSED"
