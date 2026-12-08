//! RFB (VNC) client protocol.
//!
//! Vendored from [`vnc-rs`](https://github.com/HsuJv/vnc-rs) at commit `74c3887`
//! (the code behind the 0.6.1 release, November 2026; MIT OR Apache-2.0, see
//! `LICENSE-MIT` and `LICENSE-APACHE` in this directory) rather than used as a
//! dependency. The first vendoring was of 0.5.3 and fixed nine remotely reachable
//! panics, allocations and unsound casts along the way; upstream has since fixed
//! every one of them in its own way, and this copy follows upstream's code for all
//! of them. [`README.md`](README.md) lists what is still local, and why.
//!
//! What stays local falls in three groups:
//!
//! * **Extensions upstream does not have.** `ContinuousUpdates` and `Fence`, the
//!   QEMU LED state, the `ExtendedClipboard` (UTF-8 clipboard), the quality and
//!   compression hints, and a [`VncEvent::FramebufferUpdateEnd`] so a client can
//!   keep exactly one update request in flight.
//! * **Fixes not yet upstream.** Cut text goes out as Latin-1, a Tight or ZRLE
//!   rectangle that fails mid-way hands its zlib stream back, an oversized
//!   clipboard is clipped and skipped past rather than ending the session, and the
//!   size limits admit a 5K or 6K display.
//! * **Deliberate differences.** The connection decodes straight from the socket
//!   instead of through upstream's chunk channel, which exists so the same code
//!   runs on wasm and costs a copy of every byte. Resizing is fire-and-forget
//!   through [`X11Event::SetDesktopSize`] rather than upstream's blocking
//!   `resize_desktop`, because the session owns that policy. The TRLE decoder and
//!   Apple Remote Desktop authentication are left out: the first is broken
//!   upstream and a fix is pending there, the second needs four more crates and a
//!   username this client has no way to ask for.

pub mod client;
mod codec;
pub mod config;
mod desktop;
pub mod error;
pub mod event;
mod limits;

pub use client::clipboard::Caps as ClipboardCaps;
pub use client::{VncClient, VncConnector};
pub use config::{PixelFormat, VncEncoding, VncVersion, hint};
pub use desktop::{DesktopLayout, DesktopReason, DesktopStatus, DesktopUpdate, ScreenLayout};
pub use error::VncError;
pub use event::{ClientKeyEvent, ClientMouseEvent, Rect, Screen, VncEvent, X11Event, fence};
