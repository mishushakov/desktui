# The RFB layer

`src/rfb/` is vendored from [`vnc-rs`](https://github.com/HsuJv/vnc-rs) at commit
`74c3887` (the code behind the 0.6.1 release, November 2026; MIT OR Apache-2.0)
rather than used as a dependency. The first vendoring was of 0.5.3 and fixed nine
remotely reachable panics, allocations and unsound casts along the way. Upstream has
since fixed every one of them in its own way, and this copy follows upstream's code
for all of them: the size limits in `limits.rs`, `PixelFormat::validate`, `TryFrom`
for every enum built from the wire, bounds-checked palettes, a cursor decoder that
refuses any depth but 32, and a rectangle check against the current framebuffer.

## Syncing with upstream

The copy is upstream's `src/` with `lib.rs` renamed to `mod.rs`, every `crate::`
rewritten to `crate::rfb::`, and the differences below. To see them, copy both trees
somewhere, apply the same two rewrites to upstream's, run `rustfmt --edition 2024`
over both, and `diff -ru`. Everything that shows up should be in one of these lists;
anything else is drift.

## Not taken from upstream

- **`client/security/ard/`**, Apple Remote Desktop authentication (security type
  30). It needs `num-bigint`, `md-5`, `aes` and `getrandom`, and a username this
  client has no option for. `SecurityType::AppleArd` stays so a server's offer of it
  is recognised and declined rather than refused as unknown.
- **`codec/trle.rs`.** Upstream's decoder reads a length prefix and a 64x64 tile grid
  that TRLE does not have (RFC 6143 §7.7.5), so it desynchronises the stream on first
  use. Upstream PR #24 rewrites it; dropped until that lands.
- **`client/resize.rs`**, with `resize_desktop`, `desktop_layout`, `UpdateBatch`,
  `DesktopLayout::resized` and `ResizeError`. Resizing here is fire-and-forget through
  `X11Event::SetDesktopSize`, and the session tracks the replies: it asks for a new
  size on every terminal resize, and a blocking call that refuses while another is
  pending would drop the one that matters, the last. Upstream also batches a reply to
  the client's own request and refuses one that shares a `FramebufferUpdate` with pixel
  rectangles; the spec says rectangles sent for other reasons "may be interleaved" with
  them, so every layout is applied as it arrives.
- **`client/connection/`**, upstream's tests and `output.rs`, which are shaped around
  the transport this copy replaces (next section).
- **`poll_event`.**

## Deliberate differences

- **`client/connection.rs` decodes straight from the socket.** Upstream bridges the
  socket into the decoder through a 4096-deep channel of `Vec<u8>` chunks so the same
  code runs on wasm, which copies every byte twice; here the decoder reads from a
  buffered read half. The output channel is 4096 deep rather than upstream's 2, because
  the session reads events from a `select!` alongside terminal input and a decoder
  held that short serialises decoding with drawing. The framebuffer size is shared
  through one atomic exactly as upstream does it.
- **`limits.rs` admits bigger desktops.** Upstream's 3840x2160 refuses a 5K or 6K
  display at `ServerInit`; this copy allows 7680x4320 and a 16384 edge.
- `VncError::InvalidSecurityType` is spelled correctly.

## Local additions: the candidates to submit upstream

Extensions upstream does not have:

1. **`VncEvent::FramebufferUpdateEnd`**, emitted after the last rectangle of every
   update, so a client can keep exactly one request in flight instead of asking on a
   timer, and timed from the update's header so a client can tell the server's delivery
   from its own drawing. One variant and two lines in the read loop.
2. **ContinuousUpdates and Fence** (-313, -312): `EnableContinuousUpdates` and `Fence`
   client messages, `EndOfContinuousUpdates` and `ServerFence` server messages with
   the 64-byte payload cap, and events for both.
3. **QEMU LED state** (-261): a pseudo-rectangle carrying one byte.
4. **ExtendedClipboard** (0xc0a1e5ce): `client/clipboard.rs` in full, the negative
   length on `ServerCutText` and `ClientCutText`, and the caps, notify, request and
   provide events. Caps are sent only in reply to the server's, never at setup;
   macOS Screen Sharing closes the connection on an unsolicited one.
5. **Quality and compression hints** (-32..-23, -256..-247): the `hint` module,
   `SetEncodings` carrying numbers rather than variants, and `set_quality`,
   `set_compression` and `add_encodings` on the connector.

Fixes upstream still needs:

6. **`ClientCutText` goes out as Latin-1.** Upstream writes the string's UTF-8 bytes
   under a byte length, so a server reading Latin-1 shows "café" as "cafÃ©".
7. **Tight and ZRLE hand their zlib stream back after a failed rectangle.** Upstream
   takes the decompressor out of its slot and only restores it on success, so one
   malformed rectangle fails every later one on that stream.
8. **An oversized `ServerCutText` is clipped and skipped past**, up to 64 MiB, rather
   than ending the session at 1 MiB.
9. **A colour-map message is drained before it is refused**, so the error is reported
   from an aligned stream.
10. **Clearer errors** for an encoding this client does not implement and for one that
    was never requested, both of which end the session and both of which upstream
    reports as "image data cannot be decoded".
11. **`Rect` derives `PartialEq` and `Eq`**, and **`VncClient::resolution()`** exposes
    the framebuffer size the atomic already tracks.
12. **The size limits**, as above.

Tests: around 1,900 lines, in `codec/tests.rs`, `codec/zrle/tests.rs` and the test
modules of `auth.rs`, `connector.rs`, `messages.rs` and `connection.rs`. They cover
every decoder against hand-built rectangles, the handshake by exact bytes across all
three protocol versions, every server message including what is left on the stream
after a refused one, and the read loop's handling of layouts, limits and the
extensions.

## Known gap, in both copies

`ServerCutText` is decoded as UTF-8 with substitution, where the spec says Latin-1.
TigerVNC sends Latin-1 on this message, so a remote "café" arrives with a replacement
character unless the extended clipboard was negotiated, which with TigerVNC it is.
Apple's server sends UTF-8 here, so a Latin-1 decode would mangle it the other way;
the right fix is to try UTF-8 and fall back to Latin-1.
