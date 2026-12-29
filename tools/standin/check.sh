#!/usr/bin/env bash
# Runs a whole session of the service in its KVM mode, with the stand-in as the
# KVM, and says whether it passed:
#
#   check.sh SERVICE STANDIN FOLDER
#
# The new FOLDER then has the logs, and the last picture of each display. CI
# runs it after each build, on Linux in the virtual machine that machine.sh
# makes.
#
# Run it only in a virtual machine, as the user of its desktop: it takes the
# mouse, the keyboard and the clipboard. The displays are not turned, and do not
# overlap. It needs ffmpeg and usbip.
#
# - On Linux, the desktop is sway with Xwayland. It has exactly two displays,
#   which are not scaled. SERVICE needs its --install-linux-access, and this
#   script needs sudo without a password, xterm, xdotool, xrandr, wl-clipboard
#   and grim.
# - On Windows, this runs in the Bash of Git, as an administrator, with the
#   usbip of usbip-win2. The program of desktop.cs starts it on a desktop of its
#   own, where no window of the user's covers the test's.
set -euo pipefail

service=$1 standin=$2
source=$(realpath "$(dirname "$0")")
mkdir "$3"

fail() {
  echo "FAILED: $1. The logs are in $work." >&2
  exit 1
}

# Waits until a command succeeds, or returns false after a minute.
await() {
  local deadline=$((SECONDS + 60))
  until "$@"; do
    ((SECONDS < deadline)) || return 1
    sleep 0.1
  done
}

# Each step begins with this. Only what the stand-in says from here on is an
# answer.
said_before=0
step() {
  said_before=$(wc -l < "$work/standin.log")
}

# Tells the stand-in a command.
ask() {
  step
  echo "$*" >&"${kvm[1]}"
}

# Whether the stand-in answered with a line, whose groups are then in
# BASH_REMATCH. An error counts at any time, such as an end of the session or of
# the video that nobody asked for.
answered() {
  local line
  if line=$(grep -m 1 '^error: ' "$work/standin.log"); then fail "${line#error: }"; fi
  while read -r line; do
    if [[ $line =~ $1 ]]; then return; fi
  done < <(tail -n "+$((said_before + 1))" "$work/standin.log")
  return 1
}

hear() {
  await answered "$1" || fail "the stand-in did not say \"$1\""
}

# Takes the user's approval of the KVM back, which ends the session.
forget() {
  ask forget
  "$service" --forget-kvm "$fingerprint" > /dev/null
  hear '^session closed, reason 0$'
  hear '^session closed, reason 3$'
}

clipboard_is() {
  [[ $(read_clipboard) == "$1" ]]
}

# Whether the window of the test would get a "click", or what someone would
# "type". The window logs each change of that.
ready() {
  [[ $(tail -n 1 "$file.window") == "ready for "*"$1"* ]]
}

# Clicks or types, as "input click" or "input type TEXT".
input() {
  await ready "$1" ||
    fail "the window on $name is not ready for \"$1\". It says: $(tail -n 1 "$file.window")"
  ask "$@"
}

# Whether the mouse, sent to this point of the picture in percent, is there on
# the display, or a pixel beside it. The first pictures of a stream may not name
# the place of the display, so a later move can lead elsewhere.
lands_at() {
  ask move "$1" "$2"
  pointer
  ((X >= left && X < left + width && Y >= top && Y < top + height &&
    (X - left - $1 * (width - 1) / 100) ** 2 <= 1 &&
    (Y - top - $2 * (height - 1) / 100) ** 2 <= 1))
}

# Says for each picture of the video the average color in all, and at its left,
# right, top and bottom edge. A channel between dark and bright is "--".
pictures() {
  ffmpeg -v error -f h264 -i "$work/video.h264" -filter_complex \
    "format=rgb24,split=5[a][b][c][d][e]; [a]scale=1:1[all];
     [b]crop=4:ih:0:0,scale=1:1[left]; [c]crop=4:ih:iw-4:0,scale=1:1[right];
     [d]crop=iw:4:0:0,scale=1:1[top]; [e]crop=iw:4:0:ih-4,scale=1:1[bottom];
     [all][left][right][top][bottom]hstack=5" -f rawvideo - |
    od -v -An -tu1 -w15 |
    awk '{
      for (n = 1; n <= 15; n++)
        printf "%s%s", ($n > 200 ? "ff" : $n < 50 ? "00" : "--"), (n % 3 ? "" : " ")
      print ""
    }'
}

# Whether the newest picture of the video has this color, up to its edges. The
# stand-in still writes the video, so its end may not decode yet.
shows() {
  newest=$(pictures 2> /dev/null | tail -n 1)
  [[ $newest == "$1 $1 $1 $1 $1 " ]]
}

# What differs between the systems:
#
# - displays: says the name, the size and the place of each display
# - attach: plugs the stand-in in
# - pointer: sets X and Y to where the pointer is
# - write_clipboard TEXT, read_clipboard: use the clipboard as a program does
# - record_desktop: saves $work/desktop.png, and says which windows are open
# - open_window COLOR NEXT: fills the display with a window of this color. It
#   takes a left click, for which $file.clicked appears, and then a line, for
#   $file.typed, and changes its color to the next one. $file.window is its log.
if [[ ${OS:-} == Windows_NT ]]; then
  expected=1
  # Paths that the programs of Windows read too, and that Bash leaves as they are.
  work=$(cygpath -m "$3") source=$(cygpath -w "$source")
  settings=$(cygpath -m "$APPDATA")/ipkvm-os-services/config.toml
  export MSYS_NO_PATHCONV=1
  # The manifest makes it count the same pixels as the service.
  /c/Windows/Microsoft.NET/Framework/v4.0.30319/csc.exe -nologo "-out:$work/window.exe" \
    "-win32manifest:$source\\..\\..\\packaging\\windows\\app.manifest" \
    -r:System.Drawing.dll -r:System.Windows.Forms.dll "$source\\window.cs"
  displays() { "$work/window.exe" displays; }
  attach() { usbip attach -r 127.0.0.1 -b 1-1; }
  pointer() { read -r X Y < <("$work/window.exe" pointer); }
  write_clipboard() { powershell -NoProfile -Command "Set-Clipboard '$1'"; }
  read_clipboard() { powershell -NoProfile -Command Get-Clipboard | tr -d '\r'; }
  record_desktop() { timeout 20 "$work/window.exe" desktop "$work/desktop.png"; }
  open_window() {
    "$work/window.exe" "#$1" "#$2" "$left" "$top" "$width" "$height" "$file" &
    await test -e "$file.window" && await ready click
  }
else
  expected=2
  work=$(realpath "$3")
  # The KVMs that the user approved stay as they are.
  export XDG_CONFIG_HOME=$work/config
  settings=$XDG_CONFIG_HOME/ipkvm-os-services/config.toml
  if pgrep -x ipkvm-os-servic > /dev/null; then
    fail "another instance of the service runs"
  fi
  # The service uses the kernel's names, such as card0-DP-1.
  displays() {
    xrandr | sed -nE 's/^(\S+) connected (primary )?([0-9]+)x([0-9]+)\+([0-9]+)\+([0-9]+) .*/\1 \3 \4 \5 \6/p' |
      while read -r output place; do
        connector=(/sys/class/drm/card*-"$output")
        echo "${connector[0]##*/} $place"
      done
  }
  attach() {
    sudo modprobe vhci-hcd
    sudo usbip attach -r 127.0.0.1 -b 1-1
  }
  pointer() { eval "$(xdotool getmouselocation --shell)"; }
  write_clipboard() { wl-copy --foreground "$1" 2> /dev/null & }
  read_clipboard() { wl-paste --no-newline 2> /dev/null; }
  record_desktop() {
    timeout 20 grim "$work/desktop.png"
    timeout 20 swaymsg -t get_tree
  }
  cat > "$work/window" <<'WINDOW'
printf '\e[?9h'
echo "ready for click type $WINDOWID" > "$2.window"
read -rsn 6 click
if [[ $click == $'\e[M '* ]]; then touch "$2.clicked"; fi
read -r line
echo "$line" > "$2.typed"
printf '\e]11;%s\a\e[2J' "$1"
sleep infinity
WINDOW
  fills_display() {
    eval "$(xdotool getwindowgeometry --shell "$id")"
    # shellcheck disable=SC2153 # xdotool names the size of the window so.
    ((X == left && Y == top && WIDTH == width && HEIGHT == height))
  }
  open_window() {
    swaymsg -q focus output "${name#*-}"
    xterm -fullscreen -b 0 -bw 0 -bg "#$1" -e bash "$work/window" "#$2" "$file" 2> /dev/null &
    await test -s "$file.window" || return
    read -r _ _ _ _ id < "$file.window"
    # Sway can open a full-screen window on any display.
    xdotool windowmove "$id" "$left" "$top"
    await fills_display
  }
fi

# The desktop says which displays there are, and where. The service is tested.
[[ ! -e $settings ]] || fail "$settings is there already"
mapfile -t displays < <(displays)
((${#displays[@]} == expected)) ||
  fail "this needs $expected displays, and there are ${#displays[@]}"

coproc kvm { exec "$standin" "$work/video.h264" > "$work/standin.log" 2>&1; }
# Ends what runs here. False if something had to be killed.
end() {
  trap - EXIT
  if [[ ${OS:-} == Windows_NT ]]; then
    "$service" --stop || true
    cp -R "$LOCALAPPDATA/IP-KVM OS Services/logs" "$work" || true
  fi
  rm -f "$settings"
  # shellcheck disable=SC2046 # Each process is an argument.
  kill $(jobs -p) 2> /dev/null || true
  await ended && return
  # shellcheck disable=SC2046
  kill -KILL $(jobs -p)
  return 1
}
ended() {
  [[ -z $(jobs -pr) ]]
}
# Only a failure leaves the script while this is set. Something on the desktop
# can be the reason, such as a window over the one of this test.
trap 'record_desktop > "$work/desktop.txt" 2>&1 || true; end' EXIT
await test -e "$work/standin.log"
hear '^fingerprint (.*)'
fingerprint=${BASH_REMATCH[1]}
attach
"$service" --run > "$work/service.log" 2>&1 &
hear '^session closed, reason 3$'
step
"$service" --approve-kvm "$fingerprint" > /dev/null
hear '^shell offered, flags 0$'
ask run true
hear '^shell opened, status 1$'
forget
echo "ok: the KVM gets no shell that the user does not allow"

step
mkdir -p "${settings%/*}"
echo 'allow-terminal = true' > "$settings"
"$service" --approve-kvm "$fingerprint" > /dev/null
hear '^info .*'
offered=${BASH_REMATCH[0]}
hear '^shell offered, flags 1$'
# The KVM turns the video on only after the computer turned it off.
hear '^video on=false '
echo "ok: the session opens once its KVM is approved"

# The service offers to read and to write it once the desktop has one.
hear '^clipboard offered, flags 3$'
ask copy "text from the KVM"
hear '^clipboard set, status 0$'
await clipboard_is "text from the KVM" || fail "the clipboard has \"$(read_clipboard)\""
write_clipboard "text from the desktop"
await clipboard_is "text from the desktop" || fail "the clipboard of the desktop does not work"
ask paste
hear '^clipboard status 0 text "text from the desktop"$'
# shellcheck disable=SC2016 # The shell of the service does the sum.
ask run 'echo $((1234 * 5678))'
hear '^shell said .*7006652'
head -c 3000000 /dev/urandom > "$work/standin.bin"
ask send "$work/standin.bin"
hear '^file status 0 at (.*)'
cmp "$work/standin.bin" "${BASH_REMATCH[1]}" || fail "the file is not the one that was sent"
rm "$work/standin.bin" "${BASH_REMATCH[1]}"
echo "ok: clipboard, shell and file"

colors=(ff0000 0000ff) next=(00ff00 ffff00)
for i in "${!displays[@]}"; do
  read -r name width height left top <<< "${displays[i]}"
  file=$work/display-$i
  open_window "${colors[i]}" "${next[i]}" ||
    fail "the window of this test does not fill $name. It says: $(tail -n 1 "$file.window")"
done

for i in "${!displays[@]}"; do
  read -r name width height left top <<< "${displays[i]}"
  file=$work/display-$i
  # The name is in JSON there, where a backslash is two.
  [[ $offered == *"\"${name//\\/\\\\}\""* ]] || fail "the service does not name $name"
  ask show "$name"
  hear '^video on=true size ([0-9x]+)'
  [[ ${BASH_REMATCH[1]} == "${width}x$height" ]] ||
    fail "the service says ${BASH_REMATCH[1]} of $name, which has ${width}x$height"
  hear '^stream begins, flags 3$'
  # Not 0 0, which Windows takes for a mouse that did not move.
  for point in "100 100" "0 100" "100 0" "50 50" "25 50"; do
    # shellcheck disable=SC2086 # A point is two arguments.
    await lands_at $point ||
      fail "the mouse for $point percent of $name is at $X $Y, and the display begins at $left $top"
  done
  input click
  await test -e "$file.clicked" || fail "the click did not arrive on $name"

  # What is typed changes the color, and the video has to follow.
  await shows "${colors[i]}" || fail "the video of $name shows \"$newest\" and not ${colors[i]}"
  input type "typed line $i"
  await grep -qsx "typed line $i" "$file.typed" || fail "\"typed line $i\" did not arrive on $name"
  await shows "${next[i]}" || fail "the video of $name still shows \"$newest\" and not ${next[i]}"

  ask pause
  hear '^video on=false '
  mapfile -t sizes < <(ffprobe -v error -show_entries frame=width,height -of csv=p=0:s=x "$work/video.h264")
  # ffprobe adds an x where a picture comes with more data.
  different=$(printf '%s\n' "${sizes[@]%x}" | sort -u)
  [[ $different == "${width}x$height" ]] ||
    fail "the pictures of $name have ${different//$'\n'/ and }, and the display ${width}x$height"
  ffmpeg -v error -xerror -f h264 -i "$work/video.h264" \
    -vf "select=eq(n\\,$((${#sizes[@]} - 1)))" -update 1 "$file.png" \
    2> "$work/ffmpeg.log" && [[ ! -s $work/ffmpeg.log ]] ||
    fail "the video of $name does not decode: $(< "$work/ffmpeg.log")"
  echo "ok: picture, mouse and keyboard on $name"
done

# Where the processor encodes, the log says of each encoder in hardware that it
# cannot do the size of the display.
if [[ ${OS:-} == Windows_NT ]]; then
  log=$(cat "$LOCALAPPDATA/IP-KVM OS Services/logs/"*)
  if [[ $log == *"encoder=openh264"* ]]; then
    for encoder in h264_qsv h264_nvenc h264_amf; do
      [[ $log == *"$encoder cannot encode ${width}x$height: "* ]] ||
        fail "the log does not say why $encoder does not encode ${width}x$height"
    done
    echo "ok: the log says why the processor encodes"
  fi
fi

forget
echo "ok: the session ends once its KVM is no longer approved, and does not open again"

end || fail "not everything ended when it was asked to"
echo "PASSED"
