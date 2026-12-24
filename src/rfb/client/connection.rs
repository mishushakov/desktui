//! The connected client: one task decoding the server's stream, one writing ours.
//!
//! Upstream bridges the socket into the decoder through a 4096-deep channel of
//! `Vec<u8>` chunks, so that the same code runs on wasm, where the socket is a
//! JavaScript stream. Every byte is copied twice on the way in, which on
//! multi-megabyte frames is the difference between comfortable and not. Here the
//! reader decodes straight from a buffered read half. Everything else follows
//! upstream: the framebuffer size lives in one atomic shared between the decoder,
//! which learns of resizes, and the input path, which sizes refresh requests.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::task::JoinHandle;
use tracing::*;

use super::clipboard;
use super::messages::{ClientMsg, ServerMsg};
use crate::rfb::{
    DesktopUpdate, PixelFormat, Rect, VncEncoding, VncError, VncEvent, X11Event, codec, limits,
};

const INPUT_CHANNEL_SIZE: usize = 4096;
/// Upstream's is two, which makes the decoder wait on the consumer after every
/// other event. The session here reads events from a `select!` alongside terminal
/// input and render ticks, and a decoder held that short serialises decoding with
/// drawing.
const OUTPUT_CHANNEL_SIZE: usize = 4096;

/// Read buffer for the decode side, large enough that a rectangle's worth of
/// pixels rarely needs more than a couple of syscalls.
const READ_BUFFER: usize = 256 * 1024;

struct ImageRect {
    rect: Rect,
    encoding: VncEncoding,
}

impl TryFrom<[u8; 12]> for ImageRect {
    type Error = VncError;
    fn try_from(buf: [u8; 12]) -> Result<Self, VncError> {
        Ok(Self {
            rect: Rect {
                x: ((buf[0] as u16) << 8) | buf[1] as u16,
                y: ((buf[2] as u16) << 8) | buf[3] as u16,
                width: ((buf[4] as u16) << 8) | buf[5] as u16,
                height: ((buf[6] as u16) << 8) | buf[7] as u16,
            },
            encoding: VncEncoding::from_wire(
                ((buf[8] as u32) << 24)
                    | ((buf[9] as u32) << 16)
                    | ((buf[10] as u32) << 8)
                    | (buf[11] as u32),
            )?,
        })
    }
}

impl ImageRect {
    async fn read<S>(reader: &mut S) -> Result<Self, VncError>
    where
        S: AsyncRead + Unpin,
    {
        let mut rect_buf = [0_u8; 12];
        reader.read_exact(&mut rect_buf).await?;
        rect_buf.try_into()
    }
}

/// The framebuffer size is shared between the decoder, which learns of resizes,
/// and the input path, which sizes refresh requests; pack it into one atomic.
fn pack_screen((width, height): (u16, u16)) -> u32 {
    (u32::from(width) << 16) | u32::from(height)
}

fn unpack_screen(packed: u32) -> (u16, u16) {
    ((packed >> 16) as u16, packed as u16)
}

struct VncInner {
    name: String,
    screen: Arc<AtomicU32>,
    input_ch: Sender<ClientMsg>,
    output_ch: Receiver<VncEvent>,
    tasks: Vec<JoinHandle<()>>,
    closed: bool,
}

/// The instance of a connected vnc client
///
impl VncInner {
    async fn new<S>(
        mut stream: S,
        shared: bool,
        mut pixel_format: Option<PixelFormat>,
        encodings: Vec<VncEncoding>,
        quality: Option<u8>,
        compression: Option<u8>,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (input_ch_tx, input_ch_rx) = channel(INPUT_CHANNEL_SIZE);
        let (output_ch_tx, output_ch_rx) = channel(OUTPUT_CHANNEL_SIZE);

        trace!("client init msg");
        send_client_init(&mut stream, shared).await?;

        trace!("server init msg");
        let adopted_server_format = pixel_format.is_none();
        let (name, (width, height)) =
            read_server_init(&mut stream, &mut pixel_format, &|e| async {
                output_ch_tx.send(e).await?;
                Ok(())
            })
            .await?;

        let screen = Arc::new(AtomicU32::new(pack_screen((width, height))));
        let decoder_screen = Arc::clone(&screen);
        trace!("client encodings: {:?}", encodings);
        send_client_encoding(&mut stream, &encodings, quality, compression).await?;

        // Nothing extended goes out here. A server that understands the extension
        // answers the `SetEncodings` above with a `caps` message, and ours is the reply
        // to that -- see [`X11Event::ClipboardCaps`]. Sending it unasked costs a server
        // that does not understand the extension the whole session: the length of an
        // extended `ClientCutText` is negative, and macOS's Screen Sharing reads that as
        // a protocol error and hangs up.

        trace!("Require the first frame");
        // Besides fetching the first frame, a non-incremental request is the only way
        // to learn the screen layout: a server supporting ExtendedDesktopSize must
        // answer one with a layout rectangle, and its absence is how we discover it
        // does not.
        input_ch_tx
            .send(ClientMsg::FramebufferUpdateRequest(
                Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                },
                0,
            ))
            .await?;

        let pf = pixel_format.expect("read_server_init always leaves a pixel format");
        if adopted_server_format {
            debug!("using the server's pixel format: {pf:?}");
        }

        let (read_half, write_half) = tokio::io::split(stream);

        // start the decoding thread
        let reader = tokio::spawn(async move {
            trace!("Decoding thread starts");
            let mut reader = BufReader::with_capacity(READ_BUFFER, read_half);
            let output_func = |e| {
                let tx = output_ch_tx.clone();
                async move {
                    tx.send(e).await?;
                    Ok(())
                }
            };
            let result =
                read_vnc_messages(&mut reader, &pf, &output_func, &encodings, &decoder_screen)
                    .await;
            if let Err(err) = result {
                match &err {
                    // The peer going away is how a session normally ends.
                    VncError::IoError(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
                        trace!("server closed the connection");
                    }
                    _ => error!("Error occurs during the decoding {err:?}"),
                }
                let _ = output_func(VncEvent::Error(err.to_string())).await;
            }
            trace!("Decoding thread stops");
        });

        // start the traffic process thread
        let writer = tokio::spawn(async move {
            trace!("Net Connection thread starts");
            write_loop(write_half, input_ch_rx).await;
            trace!("Net Connection thread stops");
        });

        info!("VNC Client {name} starts");
        Ok(Self {
            name,
            screen,
            input_ch: input_ch_tx,
            output_ch: output_ch_rx,
            tasks: vec![reader, writer],
            closed: false,
        })
    }

    fn input_message(&self, event: X11Event) -> Result<ClientMsg, VncError> {
        if self.closed {
            Err(VncError::ClientNotRunning)
        } else {
            let (width, height) = unpack_screen(self.screen.load(Ordering::Acquire));
            let msg = match event {
                X11Event::Refresh => ClientMsg::FramebufferUpdateRequest(
                    Rect {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    1,
                ),
                X11Event::FullRefresh => ClientMsg::FramebufferUpdateRequest(
                    Rect {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    0, // non-incremental: server sends entire framebuffer
                ),
                X11Event::KeyEvent(key) => ClientMsg::KeyEvent(key.keycode, key.down),
                X11Event::PointerEvent(mouse) => {
                    ClientMsg::PointerEvent(mouse.position_x, mouse.position_y, mouse.bottons)
                }
                X11Event::CopyText(text) => {
                    if text.len() > limits::MAX_TEXT {
                        return Err(VncError::General(format!(
                            "clipboard text of {} bytes is over the {} byte limit",
                            text.len(),
                            limits::MAX_TEXT
                        )));
                    }
                    ClientMsg::ClientCutText(text)
                }
                X11Event::ClipboardCaps => ClientMsg::ExtendedCutText(clipboard::caps()),
                X11Event::ClipboardRequest => ClientMsg::ExtendedCutText(clipboard::request()),
                X11Event::ClipboardNotify => ClientMsg::ExtendedCutText(clipboard::notify()),
                X11Event::ClipboardProvide(text) => {
                    ClientMsg::ExtendedCutText(clipboard::provide(&text))
                }
                X11Event::SetDesktopSize(layout) => ClientMsg::SetDesktopSize(layout),
                X11Event::EnableContinuousUpdates { enable, rect } => {
                    ClientMsg::EnableContinuousUpdates { enable, rect }
                }
                X11Event::Fence { flags, payload } => ClientMsg::Fence { flags, payload },
            };
            Ok(msg)
        }
    }

    async fn recv_event(&mut self) -> Result<VncEvent, VncError> {
        if self.closed {
            Err(VncError::ClientNotRunning)
        } else {
            match self.output_ch.recv().await {
                Some(e) => Ok(e),
                None => {
                    self.closed = true;
                    Err(VncError::ClientNotRunning)
                }
            }
        }
    }

    /// Stop the VNC engine and release resources
    ///
    fn close(&mut self) -> Result<(), VncError> {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.closed = true;
        Ok(())
    }
}

impl Drop for VncInner {
    fn drop(&mut self) {
        info!("VNC Client {} stops", self.name);
        let _ = self.close();
    }
}

pub struct VncClient {
    server_name: Arc<str>,
    inner: Arc<Mutex<VncInner>>,
    screen: Arc<AtomicU32>,
}

impl VncClient {
    pub(super) async fn new<S>(
        stream: S,
        shared: bool,
        pixel_format: Option<PixelFormat>,
        encodings: Vec<VncEncoding>,
        quality: Option<u8>,
        compression: Option<u8>,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let inner = VncInner::new(
            stream,
            shared,
            pixel_format,
            encodings,
            quality,
            compression,
        )
        .await?;
        Ok(Self {
            server_name: Arc::from(inner.name.as_str()),
            screen: Arc::clone(&inner.screen),
            inner: Arc::new(Mutex::new(inner)),
        })
    }

    /// Desktop name advertised during the initial server handshake.
    /// This is a server-supplied label, not an authenticated machine identity.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// The framebuffer size as the decoder last learned it: from `ServerInit`, or
    /// from the most recent resize the server stood behind.
    pub fn resolution(&self) -> (u16, u16) {
        unpack_screen(self.screen.load(Ordering::Acquire))
    }

    /// Input a `X11Event` from the frontend
    ///
    pub async fn input(&self, event: X11Event) -> Result<(), VncError> {
        let sender = {
            let inner = self.inner.lock().await;
            if inner.closed {
                return Err(VncError::ClientNotRunning);
            }
            inner.input_ch.clone()
        };
        // Do not hold the client mutex while backpressure waits: close needs it.
        let permit = sender.reserve().await?;
        let inner = self.inner.lock().await;
        permit.send(inner.input_message(event)?);
        Ok(())
    }

    /// Receive a `VncEvent` from the engine
    /// This function will block until a `VncEvent` is received
    ///
    pub async fn recv_event(&self) -> Result<VncEvent, VncError> {
        self.inner.lock().await.recv_event().await
    }

    /// Stop the VNC engine and release resources
    ///
    pub async fn close(&self) -> Result<(), VncError> {
        self.inner.lock().await.close()
    }
}

impl Clone for VncClient {
    fn clone(&self) -> Self {
        Self {
            server_name: Arc::clone(&self.server_name),
            inner: self.inner.clone(),
            screen: Arc::clone(&self.screen),
        }
    }
}

async fn send_client_init<S>(stream: &mut S, shared: bool) -> Result<(), VncError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    trace!("Send shared flag: {}", shared);
    stream.write_u8(shared as u8).await?;
    Ok(())
}

async fn read_server_init<S, F, Fut>(
    stream: &mut S,
    pf: &mut Option<PixelFormat>,
    output_func: &F,
) -> Result<(String, (u16, u16)), VncError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn(VncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    // +--------------+--------------+------------------------------+
    // | No. of bytes | Type [Value] | Description                  |
    // +--------------+--------------+------------------------------+
    // | 2            | U16          | framebuffer-width in pixels  |
    // | 2            | U16          | framebuffer-height in pixels |
    // | 16           | PIXEL_FORMAT | server-pixel-format          |
    // | 4            | U32          | name-length                  |
    // | name-length  | U8 array     | name-string                  |
    // +--------------+--------------+------------------------------+

    let screen_width = stream.read_u16().await?;
    let screen_height = stream.read_u16().await?;
    limits::dimensions(screen_width, screen_height)?;
    let mut send_our_pf = false;

    output_func(VncEvent::SetResolution(
        (screen_width, screen_height).into(),
    ))
    .await?;

    let pixel_format = PixelFormat::read(stream).await?;
    if pf.is_none() {
        output_func(VncEvent::SetPixelFormat(pixel_format)).await?;
        let _ = pf.insert(pixel_format);
    } else {
        send_our_pf = true;
    }

    let name = limits::string(stream, limits::MAX_NAME).await?;

    if send_our_pf {
        trace!("Send customized pixel format {:#?}", pf);
        ClientMsg::SetPixelFormat(*pf.as_ref().unwrap())
            .write(stream)
            .await?;
    }
    Ok((name, (screen_width, screen_height)))
}

async fn send_client_encoding<S>(
    stream: &mut S,
    encodings: &[VncEncoding],
    quality: Option<u8>,
    compression: Option<u8>,
) -> Result<(), VncError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // The hints are encoding numbers with no rectangle behind them, so they belong in
    // the same list -- and it has to be one message, because a second `SetEncodings`
    // replaces the first rather than adding to it.
    let mut ids: Vec<i32> = encodings.iter().map(|e| *e as i32).collect();
    if let Some(level) = quality {
        ids.push(crate::rfb::hint::quality(level));
    }
    if let Some(level) = compression {
        ids.push(crate::rfb::hint::compression(level));
    }
    ClientMsg::SetEncodings(ids).write(stream).await?;
    Ok(())
}

async fn read_vnc_messages<S, F, Fut>(
    stream: &mut S,
    pf: &PixelFormat,
    output_func: &F,
    encodings: &[VncEncoding],
    shared_screen: &AtomicU32,
) -> Result<(), VncError>
where
    S: AsyncRead + Unpin,
    F: Fn(VncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    let mut raw_decoder = codec::RawDecoder::new();
    let mut zrle_decoder = codec::ZrleDecoder::new();
    let mut tight_decoder = codec::TightDecoder::new();
    let mut cursor = codec::CursorDecoder::new();
    let mut screen = unpack_screen(shared_screen.load(Ordering::Acquire));

    // main decoding loop
    loop {
        let server_msg = ServerMsg::read(stream).await?;
        trace!("Server message got: {:?}", server_msg);
        match server_msg {
            ServerMsg::FramebufferUpdate(rect_num) => {
                let arrived = std::time::Instant::now();
                for _ in 0..rect_num {
                    let rect = ImageRect::read(stream).await?;
                    // An encoding we never asked for cannot be skipped: without
                    // knowing its length there is no way back to a rectangle boundary.
                    if rect.encoding != VncEncoding::Raw && !encodings.contains(&rect.encoding) {
                        return Err(VncError::General(format!(
                            "server used encoding {:?} which was never requested",
                            rect.encoding
                        )));
                    }
                    // Pseudo-rectangles put other things in the position and size
                    // fields: a cursor's hotspot, a resize's reason, nothing at all.
                    if !matches!(
                        rect.encoding,
                        VncEncoding::DesktopSizePseudo
                            | VncEncoding::ExtendedDesktopSizePseudo
                            | VncEncoding::LastRectPseudo
                            | VncEncoding::CursorPseudo
                            | VncEncoding::QemuLedStatePseudo
                            | VncEncoding::FencePseudo
                            | VncEncoding::ContinuousUpdatesPseudo
                            | VncEncoding::ExtendedClipboardPseudo
                    ) {
                        limits::rectangle(&rect.rect, screen)?;
                    }

                    match rect.encoding {
                        VncEncoding::Raw => {
                            raw_decoder
                                .decode(pf, &rect.rect, stream, output_func)
                                .await?;
                        }
                        VncEncoding::CopyRect => {
                            let source_x = stream.read_u16().await?;
                            let source_y = stream.read_u16().await?;
                            let mut src_rect = rect.rect;
                            src_rect.x = source_x;
                            src_rect.y = source_y;
                            limits::rectangle(&src_rect, screen)?;
                            output_func(VncEvent::Copy(rect.rect, src_rect)).await?;
                        }
                        VncEncoding::Tight => {
                            tight_decoder
                                .decode(pf, &rect.rect, stream, output_func)
                                .await?;
                        }
                        VncEncoding::Zrle => {
                            zrle_decoder
                                .decode(pf, &rect.rect, stream, output_func)
                                .await?;
                        }
                        VncEncoding::CursorPseudo => {
                            cursor.decode(pf, &rect.rect, stream, output_func).await?;
                        }
                        VncEncoding::ExtendedDesktopSizePseudo => {
                            let update = DesktopUpdate::read(stream, rect.rect).await?;
                            // Applied as it arrives, whatever the reason. The spec allows
                            // a reply to our own request to share an update with other
                            // rectangles, and servers such as wayvnc announce a layout
                            // before the pixels for it in the same message, so the new
                            // bounds have to be in force before those are checked. A
                            // refused reply carries no layout: its dimensions are
                            // undefined on the wire.
                            if let Some(layout) = &update.layout {
                                screen = (layout.width, layout.height);
                                shared_screen.store(pack_screen(screen), Ordering::Release);
                            }
                            debug!(
                                "desktop layout: {:?} {:?} {:?}",
                                update.reason,
                                update.status,
                                update.layout.as_ref().map(|l| (l.width, l.height))
                            );
                            output_func(VncEvent::DesktopUpdate(update)).await?;
                        }
                        VncEncoding::DesktopSizePseudo => {
                            limits::dimensions(rect.rect.width, rect.rect.height)?;
                            if rect.rect.x != 0 || rect.rect.y != 0 {
                                return Err(VncError::InvalidImageData);
                            }
                            screen = (rect.rect.width, rect.rect.height);
                            shared_screen.store(pack_screen(screen), Ordering::Release);
                            output_func(VncEvent::SetResolution(
                                (rect.rect.width, rect.rect.height).into(),
                            ))
                            .await?;
                        }
                        VncEncoding::QemuLedStatePseudo => {
                            // One byte: scroll lock, num lock, caps lock.
                            let state = stream.read_u8().await?;
                            output_func(VncEvent::LedState {
                                scroll: state & 1 != 0,
                                num: state & 2 != 0,
                                caps: state & 4 != 0,
                            })
                            .await?;
                        }
                        // All three are negotiated through SetEncodings and answered
                        // with messages, never with rectangles. A server sending one
                        // here is out of contract, and guessing at a length would lose
                        // the stream.
                        VncEncoding::FencePseudo
                        | VncEncoding::ContinuousUpdatesPseudo
                        | VncEncoding::ExtendedClipboardPseudo => {
                            return Err(VncError::General(format!(
                                "server sent {:?} as a rectangle",
                                rect.encoding
                            )));
                        }
                        VncEncoding::LastRectPseudo => {
                            break;
                        }
                    }
                }
                // Tell the caller the update is complete, so it can ask for the
                // next one instead of guessing on a timer.
                output_func(VncEvent::FramebufferUpdateEnd {
                    took: arrived.elapsed(),
                })
                .await?;
            }
            // SetColorMapEntries,
            ServerMsg::Bell => {
                output_func(VncEvent::Bell).await?;
            }
            ServerMsg::ServerCutText(text) => {
                output_func(VncEvent::Text(text)).await?;
            }
            ServerMsg::ExtendedClipboard(msg) => match msg {
                clipboard::Message::Caps(caps) => {
                    debug!("server extended clipboard: {caps:?}");
                    output_func(VncEvent::ClipboardCaps(caps)).await?;
                }
                clipboard::Message::Notify { text } => {
                    output_func(VncEvent::ClipboardNotify { text }).await?;
                }
                clipboard::Message::Request => {
                    output_func(VncEvent::ClipboardRequest).await?;
                }
                clipboard::Message::Provide(text) => {
                    output_func(VncEvent::Text(text)).await?;
                }
                // A peek asks us to re-announce what we hold. We never advertised the
                // action, so a server sending one has gone past its own contract, and
                // the notify it wants would say nothing new.
                clipboard::Message::Peek | clipboard::Message::Ignored => {}
            },
            ServerMsg::EndOfContinuousUpdates => {
                output_func(VncEvent::EndOfContinuousUpdates).await?;
            }
            ServerMsg::ServerFence { flags, payload } => {
                output_func(VncEvent::Fence { flags, payload }).await?;
            }
        }
    }
}

async fn write_loop<W>(mut writer: W, mut input_ch: Receiver<ClientMsg>)
where
    W: AsyncWrite + Unpin,
{
    while let Some(msg) = input_ch.recv().await {
        if let Err(err) = msg.write(&mut writer).await {
            error!("failed to send a message to the server: {err:?}");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rfb::{DesktopReason, DesktopStatus};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Everything this client can negotiate, so that no test trips over the
    /// "never requested" check unless it means to.
    const ALL: &[VncEncoding] = &[
        VncEncoding::Raw,
        VncEncoding::CopyRect,
        VncEncoding::Tight,
        VncEncoding::Zrle,
        VncEncoding::CursorPseudo,
        VncEncoding::DesktopSizePseudo,
        VncEncoding::LastRectPseudo,
        VncEncoding::ExtendedDesktopSizePseudo,
        VncEncoding::QemuLedStatePseudo,
        VncEncoding::FencePseudo,
        VncEncoding::ContinuousUpdatesPseudo,
        VncEncoding::ExtendedClipboardPseudo,
    ];

    /// Run the decode loop over a canned server stream with the given negotiated
    /// encodings and framebuffer size, and collect what came out of it: the loop's
    /// result, the events, and the framebuffer size it ended up believing in.
    async fn run_with(
        mut bytes: &[u8],
        encodings: &[VncEncoding],
        screen: (u16, u16),
    ) -> (Result<(), VncError>, Vec<VncEvent>, (u16, u16)) {
        let collected = Rc::new(RefCell::new(Vec::new()));
        let sink = |event: VncEvent| {
            let collected = Rc::clone(&collected);
            async move {
                collected.borrow_mut().push(event);
                Ok(())
            }
        };
        let shared = AtomicU32::new(pack_screen(screen));
        let result =
            read_vnc_messages(&mut bytes, &PixelFormat::bgra(), &sink, encodings, &shared).await;
        let events = collected.borrow().clone();
        (
            result,
            events,
            unpack_screen(shared.load(Ordering::Acquire)),
        )
    }

    async fn run(
        bytes: &[u8],
        screen: (u16, u16),
    ) -> (Result<(), VncError>, Vec<VncEvent>, (u16, u16)) {
        run_with(bytes, ALL, screen).await
    }

    /// Run over a canned stream and collect the events.
    ///
    /// The stream always ends short, so the loop finishes with an EOF error; the
    /// events emitted before that are what is under test.
    async fn events_from(bytes: &[u8]) -> Vec<VncEvent> {
        let (result, events, _) = run(bytes, (800, 600)).await;
        let err = result.unwrap_err();
        assert!(
            matches!(&err, VncError::IoError(io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
            "expected the stream to run out, got {err:?}"
        );
        events
    }

    /// A `FramebufferUpdate` header for `n` rectangles.
    fn update_header(n: u16) -> Vec<u8> {
        let mut v = vec![0, 0];
        v.extend_from_slice(&n.to_be_bytes());
        v
    }

    fn rect_header(x: u16, y: u16, w: u16, h: u16, encoding: i32) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&x.to_be_bytes());
        v.extend_from_slice(&y.to_be_bytes());
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&encoding.to_be_bytes());
        v
    }

    /// One `SCREEN` entry of an `ExtendedDesktopSize` rectangle.
    fn screen_entry(id: u32, x: u16, y: u16, w: u16, h: u16, flags: u32) -> Vec<u8> {
        let mut v = id.to_be_bytes().to_vec();
        for n in [x, y, w, h] {
            v.extend_from_slice(&n.to_be_bytes());
        }
        v.extend_from_slice(&flags.to_be_bytes());
        v
    }

    #[tokio::test]
    async fn a_raw_rectangle_is_followed_by_an_update_end() {
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 2, 1, 0));
        stream.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]); // 2 pixels, BGRA

        let events = events_from(&stream).await;
        assert_eq!(events.len(), 2, "{events:?}");
        match &events[0] {
            VncEvent::RawImage(rect, data) => {
                assert_eq!(rect.width, 2);
                assert_eq!(rect.height, 1);
                assert_eq!(data, &[1, 2, 3, 4, 5, 6, 7, 8]);
            }
            other => panic!("expected a raw image, got {other:?}"),
        }
        assert!(matches!(events[1], VncEvent::FramebufferUpdateEnd { .. }));
    }

    #[tokio::test]
    async fn last_rect_ends_the_update_exactly_once() {
        // Servers that do not know how many rectangles they will send announce an
        // absurd count and terminate with LastRect instead.
        let mut stream = update_header(0xffff);
        stream.extend(rect_header(0, 0, 1, 1, 0));
        stream.extend_from_slice(&[9, 9, 9, 9]);
        stream.extend(rect_header(0, 0, 0, 0, -224)); // LastRectPseudo

        let events = events_from(&stream).await;
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, VncEvent::FramebufferUpdateEnd { .. }))
                .count(),
            1
        );
        assert!(matches!(
            events.last(),
            Some(VncEvent::FramebufferUpdateEnd { .. })
        ));
    }

    #[tokio::test]
    async fn extended_desktop_size_decodes_reason_status_and_screens() {
        // A reply to our own request: reason 1, status 0, new size 1600x833.
        let mut stream = update_header(1);
        stream.extend(rect_header(1, 0, 1600, 833, -308));
        stream.push(1); // one screen
        stream.extend_from_slice(&[0, 0, 0]); // padding
        stream.extend(screen_entry(42, 0, 0, 1600, 833, 7));

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::DesktopUpdate(update) => {
                assert_eq!(update.reason, DesktopReason::ThisClient);
                assert_eq!(update.status, DesktopStatus::Success);
                let layout = update
                    .layout
                    .as_ref()
                    .expect("an accepted reply carries its layout");
                assert_eq!((layout.width, layout.height), (1600, 833));
                assert_eq!(layout.screens.len(), 1);
                assert_eq!(layout.screens[0].id, 42);
                assert_eq!(layout.screens[0].flags, 7);
            }
            other => panic!("expected a desktop layout, got {other:?}"),
        }
        assert!(matches!(events[1], VncEvent::FramebufferUpdateEnd { .. }));
    }

    #[tokio::test]
    async fn a_refused_resize_carries_the_reason() {
        // Status 1, administratively prohibited. x11vnc answers this.
        let mut stream = update_header(1);
        stream.extend(rect_header(1, 1, 0, 0, -308));
        stream.push(0);
        stream.extend_from_slice(&[0, 0, 0]);

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::DesktopUpdate(update) => {
                assert_eq!(update.reason, DesktopReason::ThisClient);
                assert_eq!(update.status, DesktopStatus::Prohibited);
                assert!(update.layout.is_none(), "a refusal's geometry is undefined");
            }
            other => panic!("expected a desktop layout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_forwarded_resize_is_not_a_failure() {
        // QEMU passes the request to the guest and cannot say yet.
        let mut stream = update_header(1);
        stream.extend(rect_header(1, 4, 1024, 768, -308));
        stream.push(0);
        stream.extend_from_slice(&[0, 0, 0]);

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::DesktopUpdate(update) => {
                assert_eq!(update.status, DesktopStatus::Forwarded);
            }
            other => panic!("expected a desktop layout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_server_side_resize_reports_reason_zero() {
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 1280, 720, -308));
        stream.push(0);
        stream.extend_from_slice(&[0, 0, 0]);

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::DesktopUpdate(update) => {
                assert_eq!(update.reason, DesktopReason::Server);
                assert_eq!(update.layout.as_ref().map(|l| l.width), Some(1280));
            }
            other => panic!("expected a desktop layout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_framebuffer_size_follows_layouts_the_server_stands_behind() {
        // A refusal leaves the dimensions undefined -- the spec says so -- and adopting
        // them would size every later refresh request for a framebuffer that does not
        // exist. Everything else is the real size, whoever asked for it.
        for (reason, status, w, h, expected) in [
            (1u16, 1u16, 0u16, 0u16, (1024u16, 768u16)), // refused: unchanged
            (1, 4, 1024, 768, (1024, 768)),              // forwarded: not yet
            (1, 0, 1600, 833, (1600, 833)),              // accepted
            (0, 0, 800, 600, (800, 600)),                // the server's own change
            (2, 0, 640, 480, (640, 480)),                // another client's
        ] {
            let mut stream = update_header(1);
            stream.extend(rect_header(reason, status, w, h, -308));
            stream.push(0);
            stream.extend_from_slice(&[0, 0, 0]);

            let (_, _, screen) = run(&stream, (1024, 768)).await;
            assert_eq!(screen, expected, "reason {reason} status {status}");
        }
    }

    #[tokio::test]
    async fn a_layout_in_the_same_update_as_pixels_applies_before_them() {
        // wayvnc announces a new size and then sends pixels for it in the same
        // FramebufferUpdate. The bounds check has to see the new size, or every
        // rectangle past the old edge is refused.
        let mut stream = update_header(2);
        stream.extend(rect_header(0, 0, 160, 100, -308));
        stream.push(1);
        stream.extend_from_slice(&[0, 0, 0]);
        stream.extend(screen_entry(42, 0, 0, 160, 100, 0));
        stream.extend(rect_header(159, 99, 1, 1, 0));
        stream.extend_from_slice(&[1, 2, 3, 4]);

        let (_, events, screen) = run(&stream, (80, 60)).await;
        assert!(
            matches!(events[0], VncEvent::DesktopUpdate(_)),
            "{events:?}"
        );
        assert!(
            matches!(&events[1], VncEvent::RawImage(rect, data)
                if (rect.x, rect.y) == (159, 99) && data == &[1, 2, 3, 4]),
            "{events:?}"
        );
        assert!(matches!(events[2], VncEvent::FramebufferUpdateEnd { .. }));
        assert_eq!(screen, (160, 100));
    }

    #[tokio::test]
    async fn a_rectangle_past_the_edge_of_the_framebuffer_is_refused() {
        // A rectangle the framebuffer cannot hold is a server gone wrong, and the
        // decoder would otherwise read a rectangle's worth of pixels into nowhere.
        let mut stream = update_header(1);
        stream.extend(rect_header(80, 0, 1, 1, 0));
        stream.extend_from_slice(&[0; 4]);

        let (result, events, _) = run(&stream, (80, 60)).await;
        assert!(
            matches!(result, Err(VncError::InvalidImageData)),
            "{result:?}"
        );
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn led_state_decodes_each_lock_key() {
        for (byte, scroll, num, caps) in [
            (0b000u8, false, false, false),
            (0b001, true, false, false),
            (0b010, false, true, false),
            (0b100, false, false, true),
            (0b111, true, true, true),
            // The remaining bits are reserved and must be ignored rather than
            // mistaken for another lock key.
            (0b1111_1100, false, false, true),
        ] {
            let mut stream = update_header(1);
            stream.extend(rect_header(0, 0, 0, 0, -261));
            stream.push(byte);

            let events = events_from(&stream).await;
            match &events[0] {
                VncEvent::LedState {
                    scroll: s,
                    num: n,
                    caps: c,
                } => {
                    assert_eq!((*s, *n, *c), (scroll, num, caps), "byte {byte:#010b}");
                }
                other => panic!("expected LED state, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn end_of_continuous_updates_is_reported() {
        // A server sends this the first time it sees the encoding requested, which is
        // how support is discovered.
        let events = events_from(&[150]).await;
        assert!(matches!(events[0], VncEvent::EndOfContinuousUpdates));
    }

    #[tokio::test]
    async fn a_server_fence_arrives_with_its_flags_and_payload() {
        let mut stream = vec![248, 0, 0, 0];
        stream.extend_from_slice(&(0x8000_0003u32).to_be_bytes()); // request | before | after
        stream.push(4);
        stream.extend_from_slice(b"ping");

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::Fence { flags, payload } => {
                assert_eq!(*flags, 0x8000_0003);
                assert_eq!(payload, b"ping");
            }
            other => panic!("expected a fence, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_overlong_fence_payload_is_read_in_full_but_kept_short() {
        // The stream has to stay aligned even when a server ignores the 64-byte cap,
        // so all of it is read and only what we keep is clipped.
        let mut stream = vec![248, 0, 0, 0];
        stream.extend_from_slice(&0u32.to_be_bytes());
        stream.push(200);
        stream.extend_from_slice(&[0xcd; 200]);
        // A message after it proves the reader did not lose its place.
        stream.push(2); // Bell

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::Fence { payload, .. } => assert_eq!(payload.len(), 64),
            other => panic!("expected a fence, got {other:?}"),
        }
        assert!(
            matches!(events[1], VncEvent::Bell),
            "the stream lost alignment: {:?}",
            events
        );
    }

    #[tokio::test]
    async fn a_negotiation_only_encoding_sent_as_a_rectangle_is_refused() {
        // Fence and ContinuousUpdates are answered with messages. As a rectangle they
        // have no length, so guessing would lose the stream.
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 0, 0, -313));

        let (result, _, _) = run(&stream, (800, 600)).await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("as a rectangle"), "{err}");
    }

    #[tokio::test]
    async fn the_older_desktop_size_encoding_still_works() {
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 640, 480, -223));

        let (_, events, screen) = run(&stream, (800, 600)).await;
        match &events[0] {
            VncEvent::SetResolution(size) => {
                assert_eq!((size.width, size.height), (640, 480));
            }
            other => panic!("expected a resolution, got {other:?}"),
        }
        assert_eq!(screen, (640, 480));
    }

    #[tokio::test]
    async fn an_unrequested_encoding_is_an_error_not_a_guess() {
        // Guessing would mean reading a rectangle's worth of pixels out of a
        // stream that holds something else, and never resynchronising. Hextile
        // first, which this client does not implement at all.
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 4, 4, 5));
        stream.extend_from_slice(&[0; 64]);

        let (result, _, _) = run(&stream, (800, 600)).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("encoding 5"), "{message}");

        // Then ZRLE, which it implements but did not ask for this time.
        let mut stream = update_header(1);
        stream.extend(rect_header(0, 0, 4, 4, 16));

        let (result, _, _) = run_with(&stream, &[VncEncoding::Raw], (800, 600)).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("never requested"), "{message}");
    }

    #[tokio::test]
    async fn a_copy_rect_reports_both_rectangles() {
        let mut stream = update_header(1);
        stream.extend(rect_header(10, 20, 30, 40, 1));
        stream.extend_from_slice(&[0, 1, 0, 2]); // source at 1,2

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::Copy(dst, src) => {
                assert_eq!((dst.x, dst.y, dst.width, dst.height), (10, 20, 30, 40));
                assert_eq!((src.x, src.y), (1, 2));
                assert_eq!((src.width, src.height), (30, 40));
            }
            other => panic!("expected a copy, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_colour_map_is_reported_rather_than_panicking() {
        let stream: &[u8] = &[1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        let (result, _, _) = run(stream, (800, 600)).await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("colour map"), "{err}");
    }

    #[tokio::test]
    async fn extended_clipboard_messages_become_events_not_four_billion_bytes() {
        // The length is signed, and negative means the extended clipboard form. Read
        // as unsigned it becomes four billion, and the client spends the rest of the
        // session trying to skip that many bytes.
        let mut caps = (clipboard::flag::CAPS
            | clipboard::flag::TEXT
            | clipboard::flag::PROVIDE
            | clipboard::flag::REQUEST)
            .to_be_bytes()
            .to_vec();
        caps.extend_from_slice(&1024u32.to_be_bytes());

        let mut bytes = Vec::new();
        for body in [caps, clipboard::notify()] {
            bytes.extend_from_slice(&[3, 0, 0, 0]); // ServerCutText
            bytes.extend_from_slice(&(-(body.len() as i32)).to_be_bytes());
            bytes.extend_from_slice(&body);
        }

        // Both messages are consumed by their lengths, so the loop runs on until the
        // stream simply ends.
        let (_, events, _) = run(&bytes, (800, 600)).await;
        assert!(
            matches!(events.first(), Some(VncEvent::ClipboardCaps(caps))
                if caps.takes_text() && caps.unsolicited_text() == 1024),
            "{events:?}"
        );
        assert!(
            matches!(
                events.get(1),
                Some(VncEvent::ClipboardNotify { text: true })
            ),
            "{events:?}"
        );
    }

    /// A stream that reads a canned `ServerInit` and remembers what was written back.
    ///
    /// Cloneable and `'static` because `VncInner::new` takes the stream by value and
    /// hands it to spawned tasks; the recording half stays reachable from the test.
    #[derive(Clone, Default)]
    struct Duplex {
        inbound: Arc<std::sync::Mutex<std::collections::VecDeque<u8>>>,
        outbound: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl AsyncRead for Duplex {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let mut inbound = self.inbound.lock().unwrap();
            while buf.remaining() > 0 {
                match inbound.pop_front() {
                    Some(byte) => buf.put_slice(&[byte]),
                    // Running dry is end of stream, so the decode task stops rather
                    // than parking forever on a script that said all it had to say.
                    None => break,
                }
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Duplex {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.outbound.lock().unwrap().extend_from_slice(data);
            std::task::Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A `ServerInit` for an 800x600 desktop called "test".
    fn server_init() -> Vec<u8> {
        let mut bytes = 800u16.to_be_bytes().to_vec();
        bytes.extend_from_slice(&600u16.to_be_bytes());
        bytes.extend_from_slice(&[32, 24, 0, 1]); // bpp, depth, big endian, true colour
        bytes.extend_from_slice(&[0, 255, 0, 255, 0, 255]); // the three maxima
        bytes.extend_from_slice(&[16, 8, 0, 0, 0, 0]); // the three shifts, then padding
        bytes.extend_from_slice(&4u32.to_be_bytes());
        bytes.extend_from_slice(b"test");
        bytes
    }

    #[tokio::test]
    async fn setting_up_sends_nothing_the_server_has_not_agreed_to() {
        // The extended clipboard is offered by naming its pseudo-encoding and agreed to
        // by the server answering with `caps`. Sending our own caps as part of setup
        // jumped that second step, and it is not a harmless extra: the length of an
        // extended `ClientCutText` is negative, and macOS's Screen Sharing reads one it
        // never agreed to as a protocol error and closes the connection -- so the
        // session died moments after the password was accepted.
        let stream = Duplex::default();
        stream
            .inbound
            .lock()
            .unwrap()
            .extend(server_init().into_iter());

        let inner = VncInner::new(
            stream.clone(),
            true,
            Some(PixelFormat::bgra()),
            vec![VncEncoding::Raw, VncEncoding::ExtendedClipboardPseudo],
            None,
            None,
        )
        .await
        .unwrap();

        let written = stream.outbound.lock().unwrap().clone();
        assert_eq!(written[0], 1, "ClientInit's shared flag comes first");
        assert_eq!(written[1], 0, "then SetPixelFormat");
        assert_eq!(written[21], 2, "then SetEncodings, and nothing else");
        assert!(
            !written[21..].contains(&6),
            "a ClientCutText went out before the server offered a clipboard: {written:?}"
        );

        assert_eq!(
            unpack_screen(inner.screen.load(Ordering::Acquire)),
            (800, 600),
            "the size is known from ServerInit, before any rectangle arrives"
        );
        drop(inner);
    }

    #[tokio::test]
    async fn an_implausible_clipboard_length_is_refused_rather_than_skipped() {
        // Just under two gigabytes: skipping it would read for minutes.
        let stream: &[u8] = &[3, 0, 0, 0, 0x7f, 0xff, 0xff, 0xff];
        let (result, _, _) = run(stream, (800, 600)).await;
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("clipboard payload"),
            "expected a refusal, got {err}"
        );
    }

    #[tokio::test]
    async fn a_clipboard_message_within_the_cap_arrives_intact() {
        let text = b"hello clipboard";
        let mut stream = vec![3, 0, 0, 0];
        stream.extend_from_slice(&(text.len() as u32).to_be_bytes());
        stream.extend_from_slice(text);

        let events = events_from(&stream).await;
        match &events[0] {
            VncEvent::Text(got) => assert_eq!(got, "hello clipboard"),
            other => panic!("expected clipboard text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_clipboard_payload_over_the_cap_is_truncated_not_allocated() {
        // Two megabytes is plausible enough to accept but past what is kept, so the
        // content is clipped and the rest read past. The stream ends early here, so
        // the read fails on the missing bytes rather than reserving them.
        let mut stream = vec![3, 0, 0, 0];
        stream.extend_from_slice(&(2_000_000u32).to_be_bytes());
        stream.extend_from_slice(b"the beginning of a very long selection");

        let (result, _, _) = run(&stream, (800, 600)).await;
        let err = result.unwrap_err();
        assert!(
            matches!(&err, VncError::IoError(io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
            "got {err:?}"
        );
    }
}
