# 3. Wayland pointer hotspots come from the desktop theme

**Status:** accepted · **Date:** 2026-12-30

KMS capture can read a hardware cursor plane. Most drivers do not expose its
hotspot. Use the hotspot from the desktop's Xcursor theme when the visible
pixels match and every match has the same hotspot. This assumes a program
that reuses a theme image also uses its hotspot.

A cursor that cannot be matched or read stays with capture. A missing plane
may mean the compositor draws the cursor itself, so those pictures also
stay with capture. `guestPointerSet` uses the existing per-picture ownership
bit. Capture leaves out a matched visible cursor only after its shape has
been delivered on the RPC channel.
