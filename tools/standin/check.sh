#!/usr/bin/env bash
# Runs a whole session of the service in its KVM mode, with the stand-in as the
# KVM, and says whether it passed:
#
#   check.sh SERVICE STANDIN
#
# Run it in the desktop of a virtual machine, as the desktop's user: it takes
# the mouse, the keyboard and the clipboard. The desktop is sway with Xwayland,
# or an X server with a window manager. It has exactly two displays, which are
# neither scaled nor turned, do not overlap, and have the same names in xrandr
# as in the kernel. SERVICE needs its --install-linux-access, and this script
# needs sudo without a password, the kernel module vhci-hcd, ffmpeg, xterm,
# xdotool and xrandr.
set -euo pipefail

service=$1 standin=$2
work=$(mktemp -d)
# The KVMs that the user approved stay as they are.
export XDG_CONFIG_HOME=$work/config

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

# Waits until a command succeeds, or returns false after ten seconds.
await() {
  for _ in {1..100}; do
    if "$@"; then return; fi
    sleep 0.1
  done
  return 1
}

# Whether the mouse, sent to this point of the picture in percent, is there on
# the display, or a pixel beside it.
lands_at() {
  # A report that repeats the last one moves nothing, so another comes between.
  ask move 60 60
  ask move "$1" "$2"
  sleep 0.1
  eval "$(xdotool getmouselocation --shell)"
  ((X >= left && X < left + width && Y >= top && Y < top + height &&
    (X - left - $1 * (width - 1) / 100) ** 2 <= 1 &&
    (Y - top - $2 * (height - 1) / 100) ** 2 <= 1))
}

# Whether window $id fills the display, after it was moved there. A window
# manager can open a full-screen window on any display.
fills_display() {
  xdotool windowmove "$id" "$left" "$top"
  sleep 0.1
  eval "$(xdotool getwindowgeometry --shell "$id")"
  # shellcheck disable=SC2153 # xdotool names the size of the window so.
  ((X == left && Y == top && WIDTH == width && HEIGHT == height))
}

# What runs in the window on each display: it takes a left click, then a line.
cat > "$work/window" <<'WINDOW'
printf '\e[?9h'
echo "$WINDOWID" > "$1.window"
read -rsn 6 click
if [[ $click == $'\e[M '* ]]; then touch "$1.clicked"; fi
read -r line
echo "$line" > "$1.typed"
sleep infinity
WINDOW

# The desktop says which displays there are, and where. The service is tested.
mapfile -t displays < <(xrandr | sed -nE \
  's/^(\S+) connected (primary )?([0-9]+)x([0-9]+)\+([0-9]+)\+([0-9]+) .*/\1 \3 \4 \5 \6/p')
((${#displays[@]} == 2)) || fail "this needs exactly two displays, and there are ${#displays[@]}"
apart() {
  (($4 + $2 <= $9 || $9 + $7 <= $4 || $5 + $3 <= ${10} || ${10} + $8 <= $5))
}
# shellcheck disable=SC2086 # Each display is five arguments.
apart ${displays[0]} ${displays[1]} || fail "the two displays overlap"
if pgrep -x ipkvm-os-servic > /dev/null; then
  fail "another instance of the service runs"
fi

sudo modprobe vhci-hcd
coproc kvm { exec sudo "$standin" "$work/video.h264" 2>&1; }
# Ends what runs here, and waits for it. The stand-in ends with its input.
end() {
  # shellcheck disable=SC1083 # This closes the file whose number kvm[1] holds.
  exec {kvm[1]}>&- || true
  jobs -p | xargs -r kill 2> /dev/null || true
  wait
}
trap end EXIT
hear '^fingerprint (.*)'
fingerprint=${BASH_REMATCH[1]}
"$service" --run > "$work/service.log" 2>&1 &
hear '^session closed, reason 3$'
"$service" --approve-kvm "$fingerprint" > /dev/null
hear '^info .*'
offered=${BASH_REMATCH[0]}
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

colors=(red blue)
for i in "${!displays[@]}"; do
  read -r name width height left top <<< "${displays[i]}"
  if [[ -n ${SWAYSOCK:-} ]]; then swaymsg -q focus output "$name"; fi
  xterm -fullscreen -b 0 -bw 0 -bg "${colors[i]}" \
    -e bash "$work/window" "$work/$name" 2> /dev/null &
  await test -s "$work/$name.window" || fail "no window opened for $name"
  id=$(< "$work/$name.window")
  await fills_display || fail "the window does not fill $name"
done

for i in "${!displays[@]}"; do
  read -r name width height left top <<< "${displays[i]}"
  # The kernel's name, which the service uses.
  connector=(/sys/class/drm/card*-"$name")
  display=${connector[0]##*/}
  [[ $offered == *"\"$display\""* ]] || fail "the service does not name $display"
  ask show "$display"
  hear '^video on=1 size ([0-9]+x[0-9]+)'
  size=${BASH_REMATCH[1]}
  hear '^stream begins, flags 3$'
  [[ $size == "${width}x$height" ]] ||
    fail "the picture of $name has ${size}, and the display ${width}x$height"
  for point in "100 100" "0 0" "50 50" "25 50"; do
    # The first pictures of a stream may not name the place of the display.
    # shellcheck disable=SC2086 # A point is two arguments.
    await lands_at $point ||
      fail "the mouse for $point percent of $name is at $X $Y, and the display begins at $left $top"
  done

  ask click
  await test -e "$work/$name.clicked" || fail "the left click did not arrive on $name"
  ask type "typed line $i"
  await grep -qsx "typed line $i" "$work/$name.typed" || fail "the typed line did not arrive"

  ask pause
  hear '^video on=0 '
  # The average color of the last picture and of each of its four edges.
  averages=$(ffmpeg -v error -xerror -f h264 -i "$work/video.h264" -filter_complex \
    "format=rgb24,split=5[a][b][c][d][e]; [a]scale=1:1[all];
     [b]crop=4:ih:0:0,scale=1:1[left]; [c]crop=4:ih:iw-4:0,scale=1:1[right];
     [d]crop=iw:4:0:0,scale=1:1[top]; [e]crop=iw:4:0:ih-4,scale=1:1[bottom];
     [all][left][right][top][bottom]hstack=5" \
    -f rawvideo - 2> "$work/ffmpeg.log" | tail -c 15 | od -v -An -tu1 -w3) &&
    [[ ! -s $work/ffmpeg.log ]] ||
    fail "the video of $name does not decode: $(< "$work/ffmpeg.log")"
  while read -r r g b; do
    case ${colors[i]} in
      red) ((r > 200 && g < 50 && b < 50)) ;;
      blue) ((r < 50 && g < 50 && b > 200)) ;;
    esac || fail "the picture of $name is not ${colors[i]} in all, left, right, top and bottom:"$'\n'"$averages"
  done <<< "$averages"
  echo "ok: picture, mouse and keyboard on $name"
done

"$service" --forget-kvm "$fingerprint" > /dev/null
hear '^session closed, reason 0$'
echo "ok: the session ends once its KVM is no longer approved"

rm -rf "$work"
echo "PASSED"
