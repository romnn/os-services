# IP-KVM OS Services protocol

Version 5.0. This protocol lets a program on the target computer give a KVM video, clipboard, terminal, file transfer, updates and a description of what the screen shows, over the KVM's USB cable.

A session works in four steps:

1. The sender resets the KVM's USB interface. The reset ends any earlier session and gives the new session a random token.
2. The sender and the KVM do a handshake. The KVM signs it, so the sender knows which KVM it talks to.
3. The sender registers each service that it can offer. The KVM answers with its settings.
4. Messages flow in both directions until one side stops.

## Conventions

| Term | Meaning |
|---|---|
| Target | The computer that the KVM is connected to. |
| Sender | The program on the target that implements this protocol, as the USB host. The IP-KVM OS Services program is a sender. Other documents call it "the service". |
| KVM | The IP-KVM device, as the USB device. |
| Browser | The web interface of the KVM, where the user sees and controls the target. |
| Session | One protocol session between the sender and the KVM, from RESET to its end. A terminal session is always called a terminal session. |
| Service | A part of the protocol with its own service ID, for example the video service. |
| Hardware capture | The capture of the target's video output by the KVM. |
| Service video | The `video.frame` stream from the sender, which the KVM shows. |
| KVM display | The display that the KVM presents to the target through its EDID (Extended Display Identification Data). |

"Must" and "should" have their [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119) meanings. Other present-tense statements are also requirements. Names in prose, such as Ready or Failed, refer to the values in the tables.

Integers are little-endian. Text is UTF-8 without a terminator. Payload fields come in the listed order, without padding. `rest` is the remainder of the payload.

The video service uses terms from the H.264 and H.265 specifications: access unit, NAL (network abstraction layer) unit, VCL (video coding layer) NAL unit, IDR (instantaneous decoder refresh), CRA (clean random access), and the parameter sets VPS, SPS and PPS (video, sequence and picture parameter set). Annex B is the byte-stream format with start codes.

**Versions.** A version has a major and a minor number. The sender offers its version in `session.hello`. The KVM accepts only the same major number, and returns the lower of the two minor numbers in `session.ready`. A minor version adds only compatible features. Within a version, capabilities messages announce the optional features.

## Transport

### USB interface

The KVM exposes one vendor interface: class `0xff`, subclass `0x4a`, protocol `0x01`. It has one bulk OUT endpoint (sender to KVM) and one bulk IN endpoint (KVM to sender). The interface can have more endpoints of other transfer types, for example an interrupt endpoint that a KVM adds to select the address of its bulk IN endpoint. The protocol does not use them, and the sender ignores them. The KVM should report the Microsoft OS compatible ID `WINUSB` for the interface, so that Windows binds WinUSB without a driver package. The KVM selects its own product string, interface string and `DeviceInterfaceGUID`.

The sender tries every matching interface.

### Session reset

A session starts with a reset. The reset ends the KVM's current session and gives the new session a random token. It uses two vendor control requests on the interface:

| Field | Value |
|---|---|
| `bmRequestType` | `0xc1` (device to host, vendor, interface) |
| `bRequest` | `0x40` RESET or `0x41` STATUS |
| `wValue` | Protocol major version (`5`) |
| `wIndex` | Interface number |
| `wLength` | `24` |

The KVM stalls all other requests on the interface, and RESET and STATUS for a major version that it does not implement. It answers RESET and STATUS with 24 bytes:

| Offset | Size | Field | Value |
|---:|---:|---|---|
| 0 | 4 | `magic` | ASCII `JKV5` |
| 4 | 1 | `phase` | See below. |
| 5 | 3 | `reserved` | Zero. |
| 8 | 16 | `session_token` | Random token of the current session. All zeros is invalid. |

| Value | Phase | Meaning |
|---:|---|---|
| 0 | Resetting | The KVM is ending the previous session. |
| 1 | Ready | The KVM admitted the session for this token and waits for `session.hello`. |
| 2 | Active | The session for this token completed its handshake. |
| 3 | Faulted | The KVM's USB function failed. No session starts until the KVM recovers. |

1. The sender cancels every bulk transfer of its previous session.
2. The sender sends RESET. The KVM ends its current session immediately, generates a new token, and answers with phase 0 and that token.
3. The sender polls STATUS until the phase is 1. The KVM reports phase 1 only after every bulk request of the previous session has completed.
4. The sender opens the bulk endpoints and sends `session.hello`.

Every STATUS answer must carry the token from the RESET answer. A different token means that another RESET replaced this one, and the sender stops. The sender also stops at phase 2 or 3.

The sender polls for at most 15 seconds, with a timeout of 2 seconds for each control transfer.

A USB reconfiguration of the KVM, such as an unbind, a disable or an enable of the USB function, ends the session. The KVM admits a new session only after a new RESET.

### Byte stream

Each bulk endpoint carries a continuous stream of messages. Message boundaries do not follow USB transfer boundaries. The sender limits each bulk OUT transfer to 64 KiB.

The KVM allows 2 seconds for each of its writes, and ends the session when one does not complete. For this reason, the sender always keeps a read pending on the IN endpoint. The KVM can stop reading for several seconds during a change of video source (see [Handover](#handover)), so the sender allows 30 seconds for each of its writes.

After a reset, bytes from an earlier session can remain in the endpoints. Each side finds the start of the new session by its token and discards the bytes before it:

- The KVM searches at most 8 MiB of input for a complete `session.hello` carrying the token.
- The sender searches at most 128 KiB of input for a complete `session.ready` carrying the token.

### Envelope

Every message starts with an 8-byte envelope:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 2 | `service` | Service ID. |
| 2 | 2 | `kind` | Message kind within the service. Kind 0 is reserved in every service. |
| 4 | 4 | `payload_size` | Payload length, excluding the envelope. |
| 8 | `payload_size` | `payload` | Payload. |

| ID | Service |
|---:|---|
| 0 | Session |
| 1 | Video |
| 2 | Clipboard |
| 3 | Terminal |
| 4 | File |
| 5 | Update |
| 6 | Accessibility |

A `video.frame` payload is at most 8 MiB (8,388,608 bytes). All other payloads are at most 64 KiB (65,536 bytes).

In `video.capabilities`, `video.config` and an enabled `video.status`, widths and heights are 1 to 16,384. `max_fps` and `native_fps` are 1 to 240. `maximum_fps` is 0 to 240. In a disabled `video.status`, the size, rate and bitrate fields are zero.

### Errors and session end

An error in one service stops only that service on the KVM. An error in the framing or in the session service ends the session.

- A `payload_size` above its limit ends the session.
- A receiver skips a message with an unknown service or kind.
- An invalid message of the session service ends the session.
- An invalid message of another service faults only that service on the KVM. The stream stays aligned, because the KVM read the full payload. The KVM fails every open request of the faulted service, and ignores its messages until a new capabilities message registers it again.
- The sender ends the session on each invalid message from the KVM.

When a session ends, the KVM fails every open clipboard request, file transfer and update, ends every terminal session, and returns to hardware capture.

The KVM has no message to close a session. It ends a session by no longer reading. The sender then gets a write timeout or a USB error, and starts a new session with RESET.

## Session service

The session service opens the session, proves the KVM's identity, and carries the KVM's policy.

| Kind | Message | Direction | Payload |
|---:|---|---|---|
| 1 | `session.hello` | Sender to KVM | Version and token |
| 2 | `session.ready` | KVM to sender | Version, token and signature |
| 3 | `session.ping` | Sender to KVM | Empty |
| 4 | `session.close` | Sender to KVM | `reason` u8 |
| 5 | `session.config` | KVM to sender | JSON object |
| 6 | `session.info` | Sender to KVM | JSON object |

### Handshake

The sender sends `session.hello`. The KVM answers with `session.ready`, and directly after it `session.config`. The session is open when the sender has both.

Each side allows 15 seconds for the handshake. The KVM starts the clock when it admits the session, the sender when it sends `session.hello`. A second `session.hello` ends the session.

`session.hello`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 2 | `protocol_major` | `5` |
| 2 | 2 | `protocol_minor` | `0` |
| 4 | 16 | `session_token` | Token from the reset exchange. |
| 20 | 32 | `nonce` | Random bytes, new for each hello. |

`session.ready`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 2 | `protocol_major` | `5` |
| 2 | 2 | `protocol_minor` | Selected minor version. |
| 4 | 16 | `session_token` | Token from the reset exchange. |
| 20 | 32 | `public_key` | The KVM's Ed25519 public key. |
| 52 | 64 | `signature` | Ed25519 signature over the ASCII text `IP-KVM OS Services session.ready v5`, the `session.hello` payload, and bytes 0 to 51 of this payload, in that order. |

### KVM approval

The sender opens a session only with a KVM that its user approved. The KVM's key identifies it:

- The KVM generates its key pair when it first needs it, and keeps it until a factory reset.
- The fingerprint is the first 8 bytes of the SHA-256 digest of the public key, shown as eight pairs of uppercase hexadecimal digits with a colon between the pairs.
- The sender verifies the signature in `session.ready`. An invalid signature ends the session. The nonce and the token bind each signature to one session.
- For a key that its user did not approve, the sender sends `session.close` with reason 3 and registers no service. Then it asks its user to approve the fingerprint. Until a session opens, the KVM shows its fingerprint as waiting for approval.

### `session.config`

The KVM owns the session policy. Only for shells, the user of the target decides too: a sender whose user does not allow them sends `terminal.capabilities` with no bit set, also while `terminal_enabled` is true. The KVM sends the policy after `session.ready` and after each change.

| Member | Type | Description |
|---|---|---|
| `terminal_enabled` | boolean | The terminal service is allowed. |
| `files_enabled` | boolean | File reception is allowed. |
| `capture_display` | string | The display to capture, by a name from `session.info`. If it is empty, the sender selects the display. |
| `display_mode_by_sender` | boolean | Optional. False if it is not present. It does not change during a session. If it is true, the KVM accepts bit 2 of `codec_flags` in `video.capabilities` (see [Display mode](#display-mode)). |
| `clipboard_primary` | boolean | Optional. False if it is not present. It does not change during a session. If it is true, the KVM accepts bit 2 of `flags` in `clipboard.capabilities` (see [Clipboard service](#clipboard-service)). |
| `accessibility_enabled` | boolean | Optional. False if it is not present. The accessibility service is allowed (see [Accessibility service](#accessibility-service)). |
| `video_snapshot` | boolean | Optional. False if it is not present. It does not change during a session. If it is true, the KVM accepts bit 3 of `codec_flags` in `video.capabilities` (see [`video.snapshot` and `video.image`](#videosnapshot-and-videoimage)). |
| `video_schedule` | boolean | Optional. False if it is not present. It does not change during a session. If it is true, the KVM accepts bit 4 of `codec_flags` in `video.capabilities` (see [`video.schedule`](#videoschedule)). |

`terminal_enabled`, `files_enabled` and `capture_display` are required. The sender ignores unknown members, and applies each change immediately:

- When a flag becomes false, the sender ends the activity of the service (shells or transfers) and withdraws the service.
- When a flag becomes true, the sender registers the service again, but not a terminal service whose shells the user does not allow.
- When `capture_display` changes, the sender captures the new display and starts a new stream.

### `session.info`

The sender reports its version and the target's displays, so that the user can pick a display in the browser.

| Member | Type | Limit |
|---|---|---|
| `version` | string | 64 bytes |
| `displays` | array of strings | 64 names of at most 256 bytes |

`displays` lists the connected display outputs of the target. The sender sends `session.info` after it registers its services, then every 5 seconds. A value above a limit ends the session.

### Liveness

The KVM ends the session when it receives no complete message for more than 15 seconds. To prevent this on a quiet session, the sender sends `session.ping` when it has written nothing for 2 seconds.

### `session.close`

| Reason | Meaning |
|---:|---|
| 0 | Shutdown |
| 1 | Reserved |
| 2 | Protocol error |
| 3 | The user has not approved the KVM |

Other values are invalid. After `session.close`, the sender sends no more messages. A new session starts with RESET.

## Service registration

Every service except the session service is off until the sender registers it with its capabilities message:

- The sender can register a service at any time after the handshake, in any order.
- A repeated capabilities message registers the service again with the new values.
- A capabilities message with all flags zero withdraws the service. For video, all 16 bytes are zero. Before it withdraws a service, the sender ends the activity of that service.
- A service that does not register is not available during the session.

The KVM answers `video.capabilities` with `video.config`, and `clipboard.capabilities` with `clipboard.config`. The terminal, file, update and accessibility services get no answer. If `video.config` does not arrive in 15 seconds, the sender ends the session.

## Video service

The video service streams the target's display as H.264 or H.265. The KVM sends the state that it wants in `video.config`. The sender answers with the state that it applied in `video.status`, then sends frames.

| Kind | Message | Direction | Purpose |
|---:|---|---|---|
| 1 | `video.capabilities` | Sender to KVM | Register or withdraw video. |
| 2 | Reserved | | |
| 3 | `video.config` | KVM to sender | The complete desired state. |
| 4 | `video.status` | Sender to KVM | The complete applied state. |
| 5 | `video.frame` | Sender to KVM | One encoded access unit. |
| 6 | `video.request_keyframe` | KVM to sender | Ask for a keyframe. Empty payload. |
| 7 | `video.snapshot` | KVM to sender | Ask for a still image of the stream. |
| 8 | `video.image` | Sender to KVM | The image, in one or more messages. |
| 9 | `video.schedule` | KVM to sender | The times at which the sender captures. |

### `video.capabilities`

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `codec_flags` | Bit 0: H.264. Always set when video registers. Bit 1: H.265. Bit 2: the sender sets the mode of the KVM display. Set bit 2 only if `display_mode_by_sender` is true in `session.config`. Bit 3: the sender answers `video.snapshot`. Set bit 3 only if `video_snapshot` is true in `session.config`. Bit 4: the sender follows `video.schedule`. Set bit 4 only if `video_schedule` is true in `session.config`. Other bits are zero. |
| 4 | 4 | `max_width` | Largest width. |
| 8 | 4 | `max_height` | Largest height. |
| 12 | 4 | `max_fps` | Largest frame-rate limit. |

16 zero bytes withdraw video. Before it withdraws video, the sender sends a disabled `video.status`. If the sender withdraws video while the KVM shows service video, the KVM faults the video service.

### `video.config`

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 1 | `enabled` | 0 or 1. |
| 1 | 1 | `layout` | 0 Mirror, 1 Extend. |
| 2 | 1 | `codec` | 0 H.264, 1 H.265. |
| 3 | 1 | `reserved` | Zero. |
| 4 | 4 | `width` | Requested display width. |
| 8 | 4 | `height` | Requested display height. |
| 12 | 4 | `target_kbps` | Target bitrate. 0 selects the default of the encoder. |
| 16 | 4 | `maximum_fps` | Frame-rate limit, 0 to 240. 0 means no limit: the sender uses the native rate. |

- Each message is the complete desired state. The sender applies the messages in the order in which they arrive.
- `width` and `height` are valid in every message, also when `enabled` is 0.
- `layout` 1 puts the KVM display next to the target's other displays. `layout` 0 makes it a mirror of them.
- The sender captures the display at its current mode. It may scale the picture to fit the dimensions advertised in `video.capabilities`.
- The KVM requests H.265 only if the sender set bit 1 of `codec_flags`, and limits `maximum_fps` to `max_fps`. Settings that need a size above `max_width` or `max_height` fault the video service.

| Change | Sender action |
|---|---|
| `enabled` becomes 0 | Stop capture and the encoder, then send a disabled `video.status`. |
| `enabled` becomes 1 | If the sender set bit 2 of `codec_flags`, set the display mode. Capture the display. Send an enabled `video.status` with `stream_reset` 1. |
| `width`, `height` or `layout` | If the sender set bit 2 of `codec_flags`, set the display mode. Then put the display in position and capture it again. Start a new stream. |
| `codec` | Create a new encoder. Start a new stream. |
| `target_kbps` or `maximum_fps` | Apply the new bitrate and frame-rate limit. If the encoder restarts, start a new stream. |

The KVM can change `target_kbps` and `maximum_fps` during playback, for example when the network changes. If the running encoder accepts the new bitrate, the sender keeps the stream. Otherwise, it creates a new encoder and starts a new stream.

### Display mode

Bit 2 of `codec_flags` decides who sets the size of the KVM display: the sender, or the target's operating system.

The KVM asks for a size by setting `width` by `height` as the preferred mode in its EDID, then disconnecting and connecting its display (a hotplug). An operating system usually applies the preferred mode only to a display that it has not seen before. It gives a known display its previous mode.

- **Bit 2 set: the sender sets the mode.** The KVM presents the same display each time: for each KVM and size, the EDID serial number does not change. The sender sets the KVM display to `width` by `height` each time that the KVM applies its settings:
  - at the first `video.config` of a session
  - when `enabled` becomes 1
  - when `width`, `height` or `layout` changes

  The target can take some time to detect the new display, so the sender keeps trying for 10 seconds. It sets the mode only on the display whose preferred mode has this size, and only if that display has a different size. It sets no mode in these cases:
  - `layout` is 0 and the target has a second display. The KVM display then gets the size of the display that it mirrors.
  - More than one KVM display prefers this size.

  A mode that the user selects after that stays until the KVM applies its settings again.
- **Bit 2 clear: the operating system sets the mode.** The KVM presents a new display each time: the EDID serial number changes with each hotplug. The target uses the preferred mode, and the sender sets no mode. A mode that the user selects stays until the next hotplug.

A KVM that does not set `display_mode_by_sender` treats bit 2 as an error, as it does for all unknown bits.

### `video.status`

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 1 | `enabled` | 0 or 1. |
| 1 | 1 | `layout` | Applied layout, 0 or 1. |
| 2 | 1 | `codec` | Applied codec, 0 or 1. |
| 3 | 1 | `stream_reset` | 1: a new coded sequence starts with the next frame. |
| 4 | 4 | `actual_width` | Captured width. |
| 8 | 4 | `actual_height` | Captured height. |
| 12 | 4 | `native_fps` | Access-unit rate without a limit. |
| 16 | 4 | `default_kbps` | The default bitrate of the encoder. |
| 20 | 4 | `target_kbps` | Applied target bitrate. |
| 24 | 4 | `maximum_fps` | Applied frame-rate limit, 0 to 240. 0 means no limit. |
| 28 | 4 | `error_code` | 0: no error. 1: the selected display is connected but not active, for example asleep. Use 1 only with `enabled` 0. Other values are reserved. |
| 32 | rest | `error_message` | UTF-8 text. |

The output rate is `native_fps`, or `maximum_fps` when that is not zero and is lower. In a disabled status, the size, rate and bitrate fields are zero.

The sender sends `video.status`:

- after each `video.config` that changes the applied state
- after each `video.config` with `enabled` 0, when capture has stopped
- after a display change on the target, and when it creates a new encoder or a new capture
- when capture or encoding fails

The KVM ignores a status while video is not registered. It faults the video service on an enabled status that:

- has a width, height or `native_fps` that is zero or out of range
- reports H.265, but the sender did not set bit 1 of `codec_flags`
- is larger than `max_width`, `max_height` or `max_fps`
- arrives when the KVM has not started a switch to service video

### `video.frame`

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 8 | `capture_timestamp_us` | Capture time in microseconds on the sender's monotonic clock. |
| 8 | 4 | `flags` | Bit 0: keyframe. Bit 1: parameter sets present. Other bits zero. |
| 12 | rest | `access_unit` | One complete access unit in Annex B format. It must not be empty. |

- The access unit uses the codec of the last enabled `video.status`.
- Only the difference between two consecutive timestamps has a meaning. The KVM uses it as the frame duration.
- The keyframe flag must agree with the first VCL NAL unit: H.264 type 5 (IDR), or H.265 types 19 to 21 (IDR_W_RADL, IDR_N_LP, CRA).
- Each keyframe should contain the parameter sets, so that the KVM can start the video for a new browser at any keyframe.
- While video is enabled, the sender sends at least two frames each second, also while the picture does not change. With a `maximum_fps` of 1, it sends one frame each second. A browser reads a stream without frames as a stalled stream, and asks for a keyframe after 3 seconds without a frame.
- The KVM discards frames that arrive before the first enabled status, and frames that arrive while video is disabled or not registered.

A frame that breaks these rules faults the video service.

#### What a viewer learns with each picture

Each picture carries information for the viewer. A KVM passes it on as part of the video.

- **The reach of the mouse.** Linux spreads the KVM's absolute mouse over its whole desktop. When the video shows one of several displays, the sender names the positions of the mouse that reach this display. A viewer spreads its pointer over these positions only.
- **Who draws the pointer.** A viewer draws its own pointer only while the picture on screen says the capture left it out. A hidden pointer or one on another display stays hidden. Without a message, the viewer leaves the pointer to the sender.
- **The moment of the change.** It is when the screen showed the change that the picture shows, on a clock of the computer that only ever goes forward. While the screen stands still, each picture has the moment of the one before. A new change has another one. So a viewer can tell the repeats of a still screen from its changes. What the sender knows depends on the system:
  - macOS and Windows tell when the screen showed a picture. Where Windows is captured through GDI, it is when the sender read the screen. A pointer that the sender draws counts as a change when it moves.
  - Under X11, it is when the X server told of the first change that the picture shows. A change on another display of the same desktop counts too when the graphics card encodes.
  - In a capture of the scanout, it is when the sender noticed that the display flipped or that the pointer in the picture moved. A desktop that draws into the buffer that it already shows counts as standing still. With NVIDIA's driver the sender notices no changes there, and each picture counts as one at the time of its capture.
  - The first picture of a capture can show a screen that has stood still for long. It counts from the start of the capture.
- **The encode time.** For the first picture that shows a change, it is the time from the moment of the change to the moment that the sender starts to write the access unit, with waiting, converting and encoding. For a picture of a screen that stands still, it starts when the sender found that the screen still shows it.
- **The display choice.** On a direct connection a viewer can ask for a display with `guestDisplaySet`. The number of the choice identifies the pictures from the resulting capture, including its first picture.

The fields form an SEI message of the type `user_data_unregistered` (5), directly before the first VCL NAL unit of the access unit. It is a NAL unit of type 6 in H.264, and of type 39 in H.265:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 16 | `uuid` | `6b1e0f5d-52a7-4c39-9d84-2fc671e83a95` |
| 16 | 2 | `first_x` | Bits 0 to 14 give the leftmost position on the display, 0 to 32767. Bit 15 (mask `0x80` at byte 16) is set when the capture includes the pointer and clear when it leaves the pointer to the viewer. |
| 18 | 2 | `last_x` | The rightmost position. It is less than `first_x` when no position reaches the display. |
| 20 | 2 | `first_y` | The topmost position. |
| 22 | 2 | `last_y` | The bottommost position. |
| 24 | 2 | `encode_time` | In tenths of a millisecond. Times saturate at 32766, and `0xffff` means unknown. |
| 26 | 2 | `choice_high` | Upper 15 bits of the choice number. All 30 bits are set when there is no choice, as always through a KVM. |
| 28 | 2 | `choice_low` | Lower 15 bits of the choice number. |
| 30 | 2 | `changed_high` | Bits 30 to 44 of the moment of the change, in microseconds. The message ends before this field when the moment is not known. |
| 32 | 2 | `changed_middle` | Bits 15 to 29 of the moment. |
| 34 | 2 | `changed_low` | Bits 0 to 14 of the moment. |

- Each field after `uuid` is big-endian. Bit 15 is always set except in `first_x`. Even a zero `first_x` needs no emulation prevention because it follows `0x95` and the next byte is at least `0x80`. Older viewers mask off bit 15 of every field. Older senders and streams through a KVM always set it.
- On a direct connection, `guestPointerSet` with `{"drawn":true}` asks to draw the pointer in the viewer. With `{"drawn":false}` it asks for the pointer in the picture, for example while a TV shares the video. Pictures already in flight keep their own bit. macOS, Windows, X11 and Wayland accept the call. The sign-in screen returns `METHOD_NOT_FOUND`. Under Wayland, a picture leaves out a separate cursor only when its plane matches a desktop theme image with an unambiguous hotspot. The shape comes beside the pictures, and the viewer keeps the last one until then.
- The message applies to the picture of its access unit only. It adds 44 bytes to a picture in H.264 and 45 in H.265, and 6 fewer without the moment of the change.
- A viewer reads as many fields as the payload size of the message says, since later versions can add some at the end. Senders up to version 1.0.0 have none for `encode_time`, and add the message only when not all positions reach the display. Those up to version 1.1.0 have none for the moment of the change, and none for the choice when there is none. Without the choice, their times saturate at 32767 and an unknown time ends the message before `encode_time`.
- The positions are 0 to 32767 on both axes when all of them reach the display, or when the sender does not know which ones do. On Linux, it names others under X11 and Wayland. Through a KVM, the ranges cannot describe a rotation or reflection of the Wayland scanout.
- Windows and macOS spread the KVM's mouse over the main display only. So all positions reach the main display and its mirrors, and none reach another display. For another display, a viewer sends no pointer reports, and tells its user why. Viewers up to version 1.0.0 take the positions for all of them then.
- When a viewer is connected directly to the computer, the positions tell the computer which picture a report of the mouse was made on. The pictures of one display name a quarter of all positions. When another display takes over, or a move, resize or turn changes where the pointer lands, the pictures from then on name the next quarter. A report with a position that the current pictures do not name moves and presses nothing. A button that it no longer holds is released. The viewer keeps its positions while it holds a button.

#### When each packet of video is sent

On a direct connection, the service can say in each RTP packet of its video when it sent it. With the moment of the change, a viewer learns how long a picture waited to be sent, which the encode time does not include.

This is an RTP header extension with the URI `https://github.com/romnn/os-services#sent-at`. Its value has 6 bytes: the lower 48 bits of the time in microseconds, big-endian, on the clock of the moment of the change. The service reads the clock when it writes the packet, which is when the packet's turn in the send queue comes. A packet that is sent again has the time of that.

The viewer asks for the extension in the video line of its offer, with an ID of its choice, and the service then has it in its answer and sends it. Other viewers never see it. Services up to version 1.1.0 leave it out of their answer. Nothing says so through a KVM, which writes the RTP packets itself.

#### Media keys on a direct connection

When `videoInputState` or `getVideoState` reports `guestInput.keyboard: true` and `guestSystem` is `linux`, `macos` or `windows`, the viewer can send `[0x81, usage_hi, usage_lo]` on `hidrpc` to press and release a USB consumer key. The big-endian usage is brightness up or down (`0x006f`, `0x0070`, Linux and macOS), next or previous track (`0x00b5`, `0x00b6`), stop (`0x00b7`, Linux and Windows), or play/pause (`0x00cd`). Unsupported usages are ignored.

The viewer should check the reported system before capturing a key so unsupported keys stay with the local desktop.

#### Relative mouse on a direct connection

While `guestPointerSet` is active, `guestPointer` adds `"caught": true` beside `"hidden": true` when a program hides and holds the pointer (Linux under X11 and Windows; macOS and Wayland never set it). Older viewers ignore the field.

When `videoInputState` or `getVideoState` reports `guestInput.mouse: true`, the viewer can send `[0x82, dx_hi, dx_lo, dy_hi, dy_lo, buttons]` on `hidrpc` to move the pointer relatively by two big-endian signed 16-bit counts and update the held buttons wherever the pointer is. While a program has caught the pointer, absolute pointer reports (`0x03`) move and press nothing, and only release held buttons.

#### Display choice on a direct connection

A viewer sends `guestDisplaySet` with `{"id":null,"choice":0}` to list the displays or `{"id":"…","choice":1}` to select one. The ID is opaque. Each new choice in the connection has a higher number, up to 2³⁰ − 2. Retrying a call with the same number has no further effect. A service that supports the call returns `true` on acceptance. Otherwise it returns `METHOD_NOT_FOUND`.

From then on, `videoInputState.guestDisplays` lists each display's `id`, `name`, pixel `width` and `height`. The display in the pictures has `shown` set. The requested display has `wanted` set while connected, even if its ID changed with its connector. A display that could not be captured has `failed` set until the next choice. This also applies when the Wayland compositor confirms that the mouse cannot be mapped to the chosen display.

A new choice gives a fresh picture even on a still display. Pictures already in flight keep their original number. If the requested display is missing or failed, the pictures of the fallback display carry the new number too. Only presenting a picture with that number confirms the choice to the viewer.

#### Video limits on a direct connection

A viewer sends `guestVideoSet` on the control channel when it opens and whenever the user changes a limit, carrying only the fields that are set: `width` and `height` (both in `2..=16384`, or both omitted), `fps` (`1..=1000`), and `kbps` (`1..=1000000`). An empty object `{}` resets the viewer's wish to the defaults (`3840x2160`, `60` fps, `50000` kbit/s).

OS Services accepts `guestVideoSet` on both the desktop and the sign-in screen, returning `null` (or `INVALID_PARAMS` for out-of-range or half-specified sizes). Older services return `METHOD_NOT_FOUND`, which the viewer ignores. OS Services caps each dimension, frame rate and bitrate at the lower of the viewer's wish, its own `[video.direct]` setting (uncapped when omitted), and what its display, encoder and network support. Frame rate and bitrate apply in place where the encoder allows; a new encoded size reopens capture and scales proportionally without enlarging, keeping pointer coordinates mapped to the full display. Nothing is reported back.

### `video.snapshot` and `video.image`

A snapshot is a still image of the stream. The KVM asks for one when it needs a picture of the target while the sender sends the video: the KVM has the encoded stream and no picture then.

`video.snapshot`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `request_id` | ID of the request. |
| 4 | 2 | `x` | Left edge of the area. |
| 6 | 2 | `y` | Top edge of the area. |
| 8 | 2 | `width` | Width of the area. |
| 10 | 2 | `height` | Height of the area. |
| 12 | 2 | `max_width` | Largest width of the image. Zero: no limit. |
| 14 | 2 | `max_height` | Largest height of the image. Zero: no limit. |
| 16 | 2 | `settle_ms` | How long the sender waits for a still picture, in milliseconds. Zero: no wait. |
| 18 | 2 | `reserved` | Zero. |

`video.image`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `request_id` | ID of the `video.snapshot`. |
| 4 | 1 | `status` | See below. |
| 5 | 1 | `flags` | Bit 0: more. Another `video.image` for this request follows. Bit 1: still. The picture did not change during the last 100 ms of the wait. Other bits zero. |
| 6 | 2 | `reserved` | Zero. |
| 8 | 2 | `frame_width` | Width of the video frame. |
| 10 | 2 | `frame_height` | Height of the video frame. |
| 12 | 2 | `x` | Left edge of the area that the image shows. |
| 14 | 2 | `y` | Top edge of that area. |
| 16 | 2 | `width` | Width of that area. |
| 18 | 2 | `height` | Height of that area. |
| 20 | 2 | `image_width` | Width of the image. |
| 22 | 2 | `image_height` | Height of the image. |
| 24 | rest | `data` | The next bytes of the image, at most 65,512. |

| Value | Status | Meaning |
|---:|---|---|
| 0 | OK | The request succeeded. |
| 1 | Unavailable | The sender sends no video now, so it has no frame. |
| 2 | Busy | The sender has not completed an earlier `video.snapshot`. |
| 3 | Failed | The area is not in the frame, or the sender could not make the image. |

- The sender sets bit 3 of `codec_flags` only if `video_snapshot` is true in `session.config`. A KVM that does not set `video_snapshot` treats bit 3 as an error, as it does for all unknown bits. The KVM sends `video.snapshot` only to a sender that set bit 3. A sender that did not set bit 3 ignores `video.snapshot`.
- The area is in pixels of the video frame, which has the size of the last enabled `video.status`. An area of four zeros is the full frame. Another area has a width and a height that are not zero.
- The image is a baseline JPEG of the area, of 4 MiB at most. It shows what the stream shows at that moment, with the pointer if the stream has it. The sender answers Failed if the image is larger than 4 MiB.
- The image has the size of the area, or it is smaller with the same proportions, so that it fits `max_width` and `max_height`. Take *W* as the smaller of `width` and `max_width`, and *H* as the smaller of `height` and `max_height`, where a limit of zero does not count. If *W* × `height` ≤ *H* × `width`, the image is *W* wide and `height` × *W* / `width` high. If not, the image is *H* high and `width` × *H* / `height` wide. The division rounds down, and a result of zero becomes 1. The KVM can thus calculate the size of the image before it asks.
- With a `settle_ms` that is not zero, the sender waits until the picture did not change for 100 ms, and for `settle_ms` at most. Then it takes the image. The still bit says which of the two ended the wait. The sender waits 5 seconds at most.
- The sender answers each request with one or more `video.image` messages that have the same `request_id`. Each message except the last one has the more bit. All messages of one answer are equal in every other field before `data`. The `data` fields, in order, are the image. The area in the answer is the area of the request, or the full frame for an area of four zeros. An answer with a status other than OK is one message without `data`, and its fields after `reserved` are zero.
- The sender answers Unavailable while the last `video.status` is disabled, and for a request that waits when the stream stops.
- The sender does one snapshot at a time. The KVM stops waiting 5 seconds after the end of `settle_ms`, and ignores a late answer.

### `video.schedule`

The KVM asks for one frame in each refresh of the viewer's screen. The viewer measures when the frames arrive, and moves the capture times until each frame arrives a short time after a refresh.

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `period_us` | Time between two captures, in microseconds: 8,000 to 100,000. Zero ends the schedule. |
| 4 | 4 | `shift_us` | Signed. Moves the next capture and all captures after it by this time, once. Positive is later. Its size is at most `period_us`. |

- The sender sets bit 4 of `codec_flags` only if `video_schedule` is true in `session.config`. The KVM sends `video.schedule` only to a sender that set bit 4. Another sender ignores the message.
- Without a schedule, the sender captures at its own times. The schedule ends when `enabled` becomes 0 and when the sender withdraws video.
- The first message with a period starts the schedule. Each later message replaces the period and applies its shift to the capture times that are in use. A shift of one full period leaves out one frame. The next capture is never more than two periods away, also when many shifts arrive together.
- At each capture time, the sender takes the newest picture. If the picture did not change, the sender can wait a part of the period for a new one. A frame after that part belongs to the next capture time.
- The sender leaves out the capture times that come sooner than its encoder allows.
- The KVM keeps the period within `maximum_fps`. It sends the period again, with a shift of zero, after an enabled `video.status` that starts a new stream.
- The schedule does not change the rule for the frames of a still picture.

### Stream boundaries and keyframes

A status starts a stream, and the frames after it belong to that stream. Both travel on the same OUT endpoint, in order. After a status with `stream_reset` 1:

1. The KVM discards queued frames of the previous sequence.
2. The next frame has both flag bits set.
3. That frame contains SPS and PPS (H.264), or VPS, SPS and PPS (H.265).

If the first frame breaks these rules, the KVM faults the video service.

The KVM sends `video.request_keyframe` when a browser connects and when frames are lost. Until a keyframe arrives, it sends no delta frames to the browser. It sends the request at most every 600 milliseconds. While the IN endpoint is busy, it can skip a request, and sends it again after 600 milliseconds. The sender answers with a keyframe. There is no other acknowledgment.

### Handover

The KVM shows the target's display from one source at a time: hardware capture or service video. The browser stays connected when the source changes.

| State | Meaning |
|---|---|
| Hardware capture | The KVM shows hardware capture. |
| Switching to service video | The KVM stopped hardware capture, presented its display to the target, and waits for an enabled `video.status`. |
| Service video | The KVM keeps the display connected and receives `video.frame` data while capture is enabled. |
| Switching to hardware capture | The KVM removed its display from the target and restarts hardware capture. |

#### Switch to service video

The KVM starts a switch when video registers and when the user turns on video, if all these conditions are true:

- Video is on in the KVM settings.
- The settings agree with the capabilities in `video.capabilities`.
- The sender set the `codec_flags` bit of the codec that the browser needs.
- The switch limit allows the switch.

The KVM stops hardware capture and presents the KVM display. To start capture, it sends `video.config` with `enabled` 1. The sender starts the stream with a valid enabled `video.status`. If none arrives in 45 seconds, the KVM returns to hardware capture.

The switch limit protects the target from a loop of display hotplugs. It is three switches in two minutes. The KVM refuses a fourth switch in that time and blocks automatic switches. While switches are blocked, the KVM answers a registration with `enabled` 0. The block stays, also in later sessions, until the user turns video off and on in the KVM settings.

These events remove the current switch from the count, but do not remove the block:

- a disabled status with `error_code` 1
- a session that ends because the KVM restarted its USB device, for example to mount virtual media or to apply a USB setting

These events still count: a bus reset or a reconfiguration by the host, and a USB restart after the Faulted phase.

#### Pause between viewers

When no viewer or snapshot needs video, the KVM can send `video.config` with `enabled` 0, including in its first response to registration. The sender stops capture and encoding and sends a disabled `video.status`. The KVM can keep the display connected while the other services continue. It waits for the disabled status before it enables capture again. The sender starts a new stream even if the display did not change.

#### Switch to hardware capture

The KVM returns to hardware capture when:

- it requested a switch to hardware capture and the sender has confirmed that video is disabled
- 15 seconds pass without a disabled `video.status` after the KVM requests a stop
- the sender sends a disabled `video.status` without a request
- the KVM faults the video service
- the session ends
- a switch to service video gets no enabled status in 45 seconds

For a stop requested by the KVM, the sender confirms that capture stopped before it sends the disabled status. The KVM can then remove its display. If a stop takes longer than 15 seconds, the KVM can switch to HDMI while the sender waits for completion. An unsuccessful stop gets no acknowledgment, even after a USB reconnect. When the sender opens a new capture, the next stop applies to that capture.

If the USB session ends during a requested stop, the sender still waits for the completion before it confirms a stop or opens a stream in a new session. During the wait it keeps only the newest video configuration. A new stream starts with a keyframe.

A capture or encoder fault is a separate case. The sender reports video disabled and withdraws video. This reports loss of the stream. On macOS, the bounded wait for native cleanup can expire before that cleanup finishes. It registers video again when capture is possible again. When the selected display is connected but not active, the sender uses `error_code` 1, and registers video again only when that display is active. In both cases, the other services continue.

When the KVM faults the video service, it removes the video registration, sends `video.config` with `enabled` 0, and returns to hardware capture. The session, the other services and the KVM settings do not change. A new `video.capabilities` removes the fault.

## Clipboard service

The clipboard service copies plain text between the browser and the target. The KVM asks, and the sender answers: the sender never sends clipboard text without a request. The KVM keeps no copy.

| Kind | Message | Direction | Payload |
|---:|---|---|---|
| 1 | `clipboard.capabilities` | Sender to KVM | See below. |
| 2 | `clipboard.get` | KVM to sender | `request_id` u32 |
| 3 | `clipboard.content` | Sender to KVM | See below. |
| 4 | `clipboard.set` | KVM to sender | `request_id` u32, `text` rest |
| 5 | `clipboard.status` | Sender to KVM | `request_id` u32, `status` u8 |
| 6 | Reserved | | |
| 7 | `clipboard.config` | KVM to sender | `enabled` u8, 0 or 1 |

`clipboard.capabilities`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `flags` | Bit 0: read (`clipboard.get`). Bit 1: write (`clipboard.set`). Bit 2: `clipboard.set` also writes the primary selection. Set bit 2 only with bit 1, and only if `clipboard_primary` is true in `session.config`. Other bits zero. |
| 4 | 1 | `os` | Target OS: 0 Unknown, 1 Windows, 2 macOS, 3 Linux. |
| 5 | 3 | `reserved` | Zero. |

`clipboard.content`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `request_id` | ID of the `clipboard.get`. |
| 4 | 1 | `status` | See below. |
| 5 | 1 | `truncated` | 1 when the sender cut the text, else 0. |
| 6 | 2 | `reserved` | Zero. |
| 8 | rest | `text` | Empty unless `status` is OK. |

| Value | Status | Meaning |
|---:|---|---|
| 0 | OK | The request succeeded. |
| 1 | Unsupported | The sender cannot read the clipboard (for `clipboard.get`) or write it (for `clipboard.set`), or clipboard sharing is off. |
| 2 | Empty | The clipboard of the target contains no text. |
| 3 | Denied | The clipboard content is marked as secret. |
| 4 | Failed | The clipboard call failed or did not complete in time. |

- The sender answers `clipboard.get` with `clipboard.content`, and `clipboard.set` with `clipboard.status`.
- The sender sets the read and write bits only if it can open the target's clipboard. With neither bit set, the message withdraws the service, and the KVM fails every open request.
- The KVM uses `os` to select the paste shortcut that it types after `clipboard.set`: Cmd+V for macOS, and Ctrl+V for the other values.
- On Linux, a terminal does not paste on Ctrl+V. A Linux sender that can write the primary selection sets bit 2. Then each `clipboard.set` writes the text to the clipboard and to the primary selection, and the KVM types Shift+Insert: a terminal pastes the primary selection, and other applications paste the clipboard. If the sender cannot write one of the two, it answers Failed.
- A KVM that does not set `clipboard_primary` treats bit 2 as an error, as it does for all unknown bits.
- Sharing is off until the sender receives `clipboard.config`. The KVM sends it after each `clipboard.capabilities` and after each change of the sharing setting. While sharing is off, the KVM sends no requests, and the sender answers each request with Unsupported.
- A `request_id` identifies one open request. The sender answers each request exactly one time, in any order. After 2 seconds, the KVM stops waiting and ignores a late answer.
- Text is at most 65,528 bytes. The sender cuts longer text at a character boundary and sets `truncated`.
- The sender answers Denied for content that a password manager marks as secret: `org.nspasteboard.ConcealedType` or `com.agilebits.onepassword` on macOS, `x-kde-passwordManagerHint` on Linux (X11 and Wayland), and on Windows `ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore`, or `CanIncludeInClipboardHistory` or `CanUploadToCloudClipboard` with any value but 1.

### One clipboard for both computers

The viewer uses the same requests through a KVM and on a direct connection.
`guestClipboardGet` asks for the text. Its result has `status`, `text` and `truncated`. A direct connection also sets `nothing` when the clipboard is empty, so the viewer can tell an empty clipboard from a picture or files.
`guestClipboardSet` takes `text` and returns `status`. It types no keys. The status names are the ones above, in lower case.
In `videoInputState`, `guestClipboard` reports `read` and `write`. It can include `os` (`linux`, `windows` or `macos`) and `primary` (false if absent). On a direct connection, `longText` says that long and formatted texts [go over whole](#long-and-formatted-texts-over-a-direct-connection). A direct connection leaves `guestClipboard` null until the clipboard has opened or failed to open.

On GNOME without Xwayland, the service has no focused window to receive Wayland clipboard offers. GNOME does not remember portal consent for a clipboard-only session, and the portal has no way to request the contents of the exact offer whose secret marks were checked. [GNOME portal backend](https://gitlab.gnome.org/GNOME/xdg-desktop-portal-gnome/-/blob/main/src/remotedesktop.c#L487), [Clipboard portal API](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Clipboard.html).

- The last copy counts. The viewer silently sends new text when it gains focus and as soon as it sees a copy while focused. When it loses focus it takes changed text from the target unless a newer local copy supersedes it. Without that channel, it ignores truncated replies. Neither side automatically sends marked secrets.
- Regaining focus with the same clipboard leaves the target alone. On a new connection, `nothing: true` lets the viewer replace text lost in a restart.
- The viewer captures the copy when the mapped shortcut is Cmd+V for a Mac target or Ctrl+V or Shift+Insert for other targets, without extra modifiers. It waits for clipboard permissions and, for new text, an OK for that copy before sending the key. On Linux and unknown targets, a shared Shift+Insert requires `primary: true`. If either clipboard is unavailable, the viewer forwards the keys without sharing. Sending a marked password requires password sharing and a paste shortcut for a known `os`.
- If the viewer cannot establish which copy the shortcut belongs to, on failure or after two seconds, it drops the paste and subsequent key presses queued behind it. Key releases still go through. Other keys need no clipboard round trip.
- OK means the requested plain text is on the clipboard and, when advertised, the primary selection. The sender leaves a selection alone when it can confirm that the text is already there. On Windows the read must release the clipboard before the write. Elsewhere a slow owner gives way to the new text. Putting an earlier text back counts as a new copy, even immediately after a paste.

### Pictures over a direct connection

A direct `guestClipboardGet` can include the desktop's `count` and a `picture` flag. The flag means that the copy at that count holds an unmarked picture and has no plain text or file selection. A reply without `count` supports text exchange alone.

Each picture transfer uses an ordered `guest-clipboard-png` channel. The viewer sends `{"read": count}` with clipboard read permission, or `{"write": count, "size": png_bytes}` with clipboard write permission. On a read, the service replies with `{"size": png_bytes}` after checking the count and secret marks. The size is 1 byte to 12 MiB, and the picture must have at most 16,777,216 pixels.

The receiver grants up to 512 KiB at a time with `{"bytes": credit}`. The sender sends binary chunks with transfer ID 1 as a little-endian `u32`, followed by 1 to 32 KiB of PNG data within that credit. The service ends a read with `{"done": true}`. On a write it checks that the destination count still matches and replies with `{"count": new_count}` after the clipboard accepts the PNG. The primary selection remains available for text.

The service can reply with `{"error": reason}`. Closing the channel or idling for 30 seconds stops the transfer. A newer transfer of a picture or a text takes the place of the viewer's earlier one, whose channel gets nothing more. While the viewer copies files, the service closes the channel of a picture or a text without an answer. An incomplete or invalid picture does not replace the clipboard. Clipboard permissions govern the transfer independently of file copy permission.

### Long and formatted texts over a direct connection

The two calls carry plain text that fits one message. With `longText`, a `guestClipboardGet` with a `count` also says `formatted: true` if the text has formatting too. A text that is `truncated` or `formatted` then goes over whole in an ordered `guest-clipboard-text` channel. The channel is that of a picture, with the same counts and credit. Its bytes are the length of the plain text as a little-endian `u32`, the plain text, and the formatting as HTML, both in UTF-8. Without formatting the HTML is empty, as when the program that copied the text does not hand it over. Each of the two has at most 4 MiB.

A write sets the plain text on the primary selection first if `primary` says so. A newer copy on the target makes it fail, as with a picture, and stays.

## Terminal service

The terminal service runs shells on the target for the terminal in the browser. The KVM opens and closes each terminal session and sends the keystrokes. The sender sends the shell's output. A shell runs as the user of the desktop session in which the sender runs.

| Kind | Message | Direction | Payload |
|---:|---|---|---|
| 1 | `terminal.capabilities` | Sender to KVM | `flags` u32. Bit 0: shell. Other bits zero. |
| 2 | `terminal.open` | KVM to sender | `session_id` u32, `rows` u16, `cols` u16 |
| 3 | `terminal.opened` | Sender to KVM | `session_id` u32, `status` u8 |
| 4 | `terminal.input` | KVM to sender | `session_id` u32, `data` rest |
| 5 | `terminal.output` | Sender to KVM | `session_id` u32, `data` rest |
| 6 | `terminal.resize` | KVM to sender | `session_id` u32, `rows` u16, `cols` u16 |
| 7 | `terminal.close` | KVM to sender | `session_id` u32 |
| 8 | `terminal.exited` | Sender to KVM | `session_id` u32, `reason` u8 |
| 9 | `terminal.credit` | KVM to sender | `session_id` u32, `bytes` u32 |

| Value | `terminal.opened` status | Meaning |
|---:|---|---|
| 0 | OK | The shell runs. |
| 1 | Unsupported | The sender has no shell. |
| 2 | Busy | The sender runs its maximum number of terminal sessions. |
| 3 | Failed | The shell did not start, or the `session_id` is in use. |

| Value | `terminal.exited` reason | Meaning |
|---:|---|---|
| 0 | Exited | The shell ended. |
| 1 | Closed | The sender ended the shell after `terminal.close` or a withdrawal. |
| 2 | Failed | The sender lost the shell or could not deliver input to it. |

- The KVM gives each terminal session a non-zero `session_id`, and never uses it again in the same protocol session.
- `data` is 1 to 65,532 raw bytes for an `xterm-256color` terminal.
- In `terminal.open`, zero rows or zero columns select 24 by 80. In `terminal.resize`, both values are not zero. The KVM opens a terminal session at 0 by 0, then sends `terminal.resize`.
- The sender runs at most four terminal sessions at the same time.
- Credit keeps terminal output from delaying video frames on the OUT endpoint. The `terminal.output` of a terminal session can be up to 131,072 bytes (its window) ahead of the credit that the KVM returned for it. `terminal.credit` returns the bytes that the browser used, in steps of at least 16,384 bytes. While the browser is slow, the KVM returns no credit.
- Only an OK answer creates a terminal session. If `terminal.opened` does not arrive in 5 seconds, the KVM sends `terminal.close`.
- On `terminal.close`, the sender ends the shell and sends `terminal.exited` with reason Closed. Before it withdraws the shell capability, it ends every terminal session in this way.
- `terminal.exited` is the last message of a terminal session.
- Both sides ignore messages for an unknown `session_id`, because a terminal session can end while a message is on its way.

## File service

The file service sends files from the browser to the target. The sender writes them to the user's Downloads folder, and creates it if there is none. The KVM forwards the bytes and keeps no copy.

| Kind | Message | Direction | Payload |
|---:|---|---|---|
| 1 | `file.capabilities` | Sender to KVM | `flags` u32. Bit 0: receive. Other bits zero. |
| 2 | `file.drop` | KVM to sender | See below. |
| 3 | `file.ready` | Sender to KVM | `transfer_id` u32, `credit` u32 |
| 4 | `file.chunk` | KVM to sender | `transfer_id` u32, `offset` u64, `data` rest |
| 5 | `file.credit` | Sender to KVM | `transfer_id` u32, `bytes` u32 |
| 6 | `file.done` | Sender to KVM | See below. |
| 7 | `file.cancel` | KVM to sender | `transfer_id` u32 |

`file.drop` is `file_count` (u32, at least 1) followed by exactly that many entries:

| Size | Field | Description |
|---:|---|---|
| 4 | `transfer_id` | Non-zero. |
| 8 | `size` | File size in bytes. |
| 2 | `name_length` | Length of `name`. |
| `name_length` | `name` | One path component: not empty, not `.` or `..`, no `/`, `\` or control character. |

`file.done`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `transfer_id` | Transfer ID. |
| 4 | 1 | `status` | See below. |
| 5 | 3 | `reserved` | Zero. |
| 8 | rest | `path` | The final path if `status` is OK, else empty. The sender cuts a longer path to 65,528 bytes at a character boundary. |

| Value | Status | Meaning |
|---:|---|---|
| 0 | OK | The sender wrote every byte. |
| 1 | Failed | The sender could not create or write the file, or file reception is off. |
| 2 | Cancelled | The KVM cancelled the transfer, or file reception was turned off. |

- Capabilities without the receive bit withdraw the service, and the KVM fails every open transfer.
- The KVM gives each transfer an ID that is non-zero and unique in the session.
- The sender writes the files of a drop one at a time, in order. If a file with the name already exists, it selects a name that is not in use.
- The sender ends a transfer with Failed, and writes nothing, if the target would not store the name as a file with exactly that name in the folder. Examples are a name that is too long for the folder, a name with a bidirectional embedding, override or isolate character, and on Windows a name with one of `< > : " | ? *`, a name that ends with `.` or a space, and a device name such as `NUL`.
- The sender sends `file.ready` one time for each transfer, after it creates the file. For a file of size 0, `file.done` follows immediately.
- Credit is cumulative. It starts at the value in `file.ready`, and each `file.credit` adds to it. The sender offers 512 KiB, and returns credit as it writes.
- A chunk has at most 65,524 data bytes and a non-zero `transfer_id`. A chunk that breaks either rule is invalid, and the sender ends the session.
- The `offset` of a chunk equals the number of bytes already sent in the transfer. The end of the chunk is not past the credit or the file size. A chunk that breaks these rules fails the transfer.
- The sender ignores chunks for a transfer that has ended.
- Every transfer of a `file.drop` ends with exactly one `file.done`. The sender deletes a partial file.
- The KVM cancels a transfer that the browser stops. If neither side makes progress for 30 seconds, the KVM cancels every open transfer of the drop.
- If a `file.drop` arrives while file reception is off, the sender ends each of its transfers with Failed.

## Update service

The update service lets the KVM replace the sender with a new release, so the target needs no network access. The KVM selects the release, gets its package and verifies the package signature. Then it sends the bytes with the size and the SHA-256 hash of the package. The sender checks the size and the hash, ends the session, installs the package and starts again.

| Kind | Message | Direction | Payload |
|---:|---|---|---|
| 1 | `update.capabilities` | Sender to KVM | `flags` u32, `package` rest |
| 2 | `update.begin` | KVM to sender | See below. |
| 3 | `update.ready` | Sender to KVM | `update_id` u32, `credit` u32 |
| 4 | `update.chunk` | KVM to sender | `update_id` u32, `offset` u64, `data` rest |
| 5 | `update.credit` | Sender to KVM | `update_id` u32, `bytes` u32 |
| 6 | `update.status` | Sender to KVM | See below. |
| 7 | `update.cancel` | KVM to sender | `update_id` u32 |

In `update.capabilities`, bit 0 of `flags` is install, and the other bits are zero. `package` names the package that the sender can install:

| `package` | Package |
|---|---|
| `windows-x86_64` | The Windows installer |
| `macos-aarch64` | The macOS app bundle as a gzip-compressed tar archive |
| `linux-x86_64-appimage` | The Linux AppImage |

`update.begin`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `update_id` | Non-zero. |
| 4 | 8 | `size` | Package size in bytes. Non-zero. |
| 12 | 32 | `sha256` | SHA-256 of the package. |
| 44 | rest | `version` | Release version, at most 64 bytes. |

`update.status`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `update_id` | Update ID. |
| 4 | 1 | `status` | See below. |
| 5 | 3 | `reserved` | Zero. |
| 8 | rest | `message` | Why the update failed, else empty. The sender cuts a longer message to 65,528 bytes at a character boundary. |

| Value | Status | Meaning |
|---:|---|---|
| 0 | Installing | The package is complete and its hash is correct. The sender ends the session and installs the package. |
| 1 | Failed | The sender could not write the package to its temporary file, the size or the hash is wrong, or the sender refused the package. The message gives the reason. |
| 2 | Cancelled | The KVM cancelled the update, or a new `update.begin` replaced it. |

- A sender that cannot replace itself, such as a development build, does not register the service.
- The KVM gives each update an ID that is non-zero and unique in the session.
- Only one update is open at a time. A new `update.begin` cancels the open update.
- The sender writes the package to a temporary file, and sends `update.ready` after it creates this file.
- Credit and chunks follow the rules of the file service. An invalid chunk ends the session. A chunk that breaks the offset, credit or size rules fails the update.
- Every update ends with exactly one `update.status`. If an update does not end with Installing, the sender deletes the temporary file.
- After Installing, the sender closes the session with reason 0 and sends no more messages. The new sender opens a new session, and its `session.info` reports the new version.

## Accessibility service

The accessibility service tells the KVM what the display shows: the windows, and the controls of the window that has the keyboard focus. The sender reads them from the accessibility interface of the target's OS. A program that operates the target through the KVM reads them together with a picture of the display, so it knows what each control is and where to click. The service only reads. Clicks and keys go through the keyboard and the mouse of the KVM.

| Kind | Message | Direction | Payload |
|---:|---|---|---|
| 1 | `accessibility.capabilities` | Sender to KVM | `flags` u32 |
| 2 | `accessibility.get` | KVM to sender | See below. |
| 3 | `accessibility.tree` | Sender to KVM | See below. |

In `accessibility.capabilities`, bit 0 of `flags` is tree (`accessibility.get`), and the other bits are zero.

`accessibility.get`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `request_id` | ID of the request. |
| 4 | 1 | `flags` | Bit 0: the KVM display. The KVM shows its hardware capture, and the answer describes the KVM display. Without bit 0, the KVM shows service video, and the answer describes the display that the sender captures. Other bits zero. |
| 5 | 1 | `reserved` | Zero. |
| 6 | 2 | `max_elements` | Largest number of element records, 1 to 4,096. |
| 8 | 2 | `time_limit_ms` | Longest time for the read, in milliseconds. Zero: the limit of the sender. |
| 10 | 2 | `picture_width` | Width of the KVM's picture of the display. Not zero. |
| 12 | 2 | `picture_height` | Height of that picture. Not zero. |
| 14 | 2 | `x` | Left edge of the area. |
| 16 | 2 | `y` | Top edge of the area. |
| 18 | 2 | `width` | Width of the area. |
| 20 | 2 | `height` | Height of the area. |

`accessibility.tree`:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 4 | `request_id` | ID of the `accessibility.get`. |
| 4 | 1 | `status` | See below. |
| 5 | 1 | `flags` | Bit 0: more. Another `accessibility.tree` for this request follows. Bit 1: truncated. The sender left out elements, because it reached `max_elements` or the time limit, or because the application did not answer. Other bits zero. |
| 6 | 2 | `reserved` | Zero. |
| 8 | rest | `records` | Window records and element records. Empty unless `status` is OK. |

| Value | Status | Meaning |
|---:|---|---|
| 0 | OK | The request succeeded. |
| 1 | Unsupported | The sender cannot read the controls, or `accessibility_enabled` is false. |
| 2 | Busy | The sender has not completed an earlier `accessibility.get`. |
| 3 | Denied | The OS does not let the sender read other applications. On macOS, the user did not give the Accessibility permission. |
| 4 | Failed | The read failed. For example, the display is not connected. |

Each record starts with 12 fixed bytes:

| Offset | Size | Field | Description |
|---:|---:|---|---|
| 0 | 1 | `kind` | 1: window. 2: element. |
| 1 | 1 | `depth` | For an element, 1 if the element is directly in the window, and 1 more for each level below. For a window, zero. |
| 2 | 2 | `flags` | For a window, bit 0: the window has the keyboard focus. For an element, bit 0: focused. Bit 1: disabled. Bit 2: selected. Bit 3: checked. Bit 4: password. Other bits zero. |
| 4 | 2 | `x` | Left edge. |
| 6 | 2 | `y` | Top edge. |
| 8 | 2 | `width` | Width. Not zero. |
| 10 | 2 | `height` | Height. Not zero. |

Texts follow the fixed bytes. Each text has its length in bytes before it:

| Record | Text | Length field | Maximum | Description |
|---|---|---:|---:|---|
| Window | `application` | u8 | 64 | Name of the application that owns the window. |
| Window | `title` | u16 | 256 | Title of the window. |
| Element | `role` | u8 | 64 | What the element is, in the words of the OS: for example `Button`, `CheckBox`, `TextField` (macOS), `Edit` (Windows) or `push button` (Linux). |
| Element | `name` | u16 | 256 | Label of the element. |
| Element | `value` | u16 | 256 | Content of the element, for example the text in a text field. |

- The sender registers the service only while `accessibility_enabled` is true in `session.config`. A KVM that does not send `accessibility_enabled` gets no `accessibility.capabilities`, and sends no `accessibility.get`. The sender answers an `accessibility.get` that it gets while the service is not registered with Unsupported. The KVM sends no answer to `accessibility.capabilities`.
- A sender that cannot read the controls does not register the service. For example, a Linux sender registers it only on an X11 session.
- The KVM names the picture that it works with: an image of the full display, of `picture_width` by `picture_height` pixels. Every rectangle of the request and of the answer is in pixels of this picture, from its top left corner. The sender converts from the units of the OS, so the KVM does no conversion.
- The area is the part of the picture that the KVM asks about. An area of four zeros is the full picture. Another area has a width and a height that are not zero, and is inside the picture. The answer has only the windows and the elements that have a part in the area, and each rectangle is the part that is in the area.
- The sender answers each `accessibility.get` with one or more `accessibility.tree` messages that have the same `request_id`. Each message except the last one has the more bit. All messages of one answer have the same `status` and truncated bit. A record is never split between two messages. An answer with a status other than OK is one message.
- The window records come first, from the front window to the back window, at most 64. Zero or one window has the focus flag.
- The element records come after the window records. They are the controls of the window that has the keyboard focus, each parent before its children. An element of depth *n* is in the nearest element of depth *n* − 1 before it. On macOS, the menu bar of the application comes before the controls of the window.
- The answer has no elements of other windows. To get them, the KVM clicks the window and sends a new `accessibility.get`.
- An answer has at most `max_elements` element records. The sender leaves out an element that is not in view, and an element without name and value that the user cannot operate, such as a group. The children of an element that is left out take its depth.
- The sender cuts a longer text at a character boundary. It does not translate `role`, and the KVM must accept every role.
- The password flag marks an element that holds a secret, such as a password field. Its `value` is always empty, and the answer has no elements below it.
- A read ends after `time_limit_ms`, and the answer has the elements that the sender read until then, with the truncated bit if elements are missing. The sender also has its own limit: 1 second on macOS and Linux and 4 seconds on Windows. The shorter of the two limits applies. An application that does not answer can hold a read for 2 seconds more.
- The sender does one read at a time, and answers an `accessibility.get` during a read with Busy. The KVM can stop waiting at any time, and it ignores a late answer.
- When the sender withdraws the service, an open request ends. The sender sends no more `accessibility.tree` for it, also after a message with the more bit, and the KVM stops waiting.
- The sender never sends an `accessibility.tree` without a request, and keeps no copy of what it read.

## Message flows

In these flows, `→ KVM` is a message from the sender, and `→ sender` is a message from the KVM.

Session start with video on:

```text
→ KVM     RESET, STATUS ... phase=1      (vendor control requests)
→ KVM     session.hello
→ sender  session.ready
→ sender  session.config
→ KVM     clipboard.capabilities, terminal.capabilities, file.capabilities,
          update.capabilities
→ KVM     video.capabilities             # if the sender can capture
→ KVM     session.info                   # then every 5 seconds
→ sender  clipboard.config
→ sender  video.config  { enabled=1 }
→ KVM     video.status  { enabled=1, stream_reset=1 }
→ KVM     video.frame   { keyframe=1, parameter_sets=1 }
→ KVM     video.frame ...
```

Video turned off and on in the KVM settings:

```text
→ sender  video.config  { enabled=0 }
→ KVM     video.status  { enabled=0 }    # the KVM returns to hardware capture
→ sender  video.config  { enabled=1 }
→ KVM     video.status  { enabled=1, stream_reset=1 }
→ KVM     video.frame   { keyframe=1, parameter_sets=1 }
```

A picture of the screen with its controls, while the sender sends the video:

```text
→ sender  session.config  { video_snapshot=true, accessibility_enabled=true }
→ KVM     video.capabilities          { codec_flags: snapshot }
→ KVM     accessibility.capabilities  { flags=1 }
...
→ sender  video.snapshot     { request_id=7, max 1280x720, settle_ms=1200 }
→ KVM     video.image        { request_id=7, status=0, more=1, image 1280x720 }
→ KVM     video.image        { request_id=7, status=0, more=0 }
→ sender  accessibility.get  { request_id=8, picture 1280x720, max_elements=500 }
→ KVM     accessibility.tree { request_id=8, status=0, more=0 }
```

## Power over a direct connection

This extension belongs to the authenticated WebRTC connection between a viewer and OS Services.
It changes no USB service, flag or version above.

When the desktop user allows a terminal, OS Services includes `guestPower` in
`videoInputState` and the result of `getVideoState`.
The value is an object with `mac` equal to the six bytes of the local network interface as an
array of numbers, or `null` without such an address, including over Tailscale.
An older viewer ignores the extra member.
Its absence in a complete report withdraws the offer, even when `guestCreditTerminal` is true.

After confirmation the viewer sends one JSON-RPC call on `rpc`, with method `guestPower` and
`params` of the form `{"action":"restart"}`.
The actions are `restart`, `sleep` and `shutdown`.
Only a viewer in the active session with the offer can use the method.
An unavailable method returns -32601, invalid parameters -32602, and a busy or failed request -32000.
A null result means the system accepted the request. An application can still cancel a restart or shutdown.
The connection may end before the reply, so the viewer never repeats the call on reconnect.

Wake uses no call.
After a local connection ends the viewer can broadcast a Wake-on-LAN packet on that network.

## Sound and microphone over a direct connection

In both `videoInputState` and the result of `getVideoState`, alongside `guestCreditTerminal` and
`guestFile`, OS Services reports two booleans even if the viewer offered no audio track.

| Member | What this computer allows when true |
|---|---|
| `guestSoundAllowed` | The viewer can hear this computer. |
| `guestMicrophoneAllowed` | Programs on this computer can hear the viewer. |

For `false`, the viewer can say in its side window that this computer does not allow sound or
the microphone. Both are false at the sign-in screen, where `beforeSignIn` explains why.
An older service omits these members. A missing member says nothing about permission.
A true value leaves availability to `getAudioConfig` and `getMicrophoneState`.
For example, a missing microphone driver still gives error -32000 with instructions.

On Linux, OS Services creates the [two devices](docs/development.md#pipewire-devices-for-a-direct-connection)
when PipeWire is available. The viewer takes over the directions its SDP carries, even while muted.
Without the devices, `getAudioConfig` reports whether capture of the default output over PulseAudio is
available. The speakers stay on, and `getMicrophoneState` and `guestMicrophoneSet` return -32000.
On Windows, both microphone calls return -32000 too.

Sound and voice share one Opus line. The SDP answer sends only when sound is allowed and the
viewer offered to receive it, and receives only when the microphone is allowed and the viewer
offered to send. With neither allowed the answer rejects the audio line.
The audio session starts with the direct connection for the directions the SDP carries, ends
when the connection ends or nothing arrives from the viewer for four seconds, and starts again
with the microphone off when the same connection is heard again. When silence ends an active
microphone for a viewer that requested `notifyEnded`, the service sends `guestMicrophoneEnded`.
`from` of `guestMicrophoneSet` is the RTP time at which the new recording begins at the earliest. The
service leaves out what was recorded before. Without it, the service goes by when the call arrives.
On macOS 15 or newer with permission to record system audio, the tap silences the speakers while
the audio session lives; otherwise the speakers keep playing.
On the desktop, a denied direction returns `{"enabled":false}` from its query, and error -32601
from `guestMicrophoneSet` for a denied microphone.
