//! Command line surface.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

/// A pixel-perfect VNC client for terminals that speak the Kitty graphics protocol.
#[derive(Debug, Parser)]
#[command(name = "desktui", version, about, long_about = None)]
pub struct Args {
    /// VNC server to connect to, as `host`, `host:port` or `host::port`.
    ///
    /// A bare `host` uses port 5900. A single colon is interpreted the way every
    /// other VNC client does it: `host:1` means display 1, i.e. port 5901. Use a
    /// double colon to give a raw port number: `host::5900`.
    #[arg(value_name = "HOST[:DISPLAY]", required_unless_present_any = ["print_caps", "test_pattern"])]
    pub server: Option<String>,

    /// Read the VNC password from this file (first line, trailing newline stripped).
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,

    /// How remote pixels map onto terminal pixels.
    #[arg(long, value_enum, default_value_t = ScaleMode::Native)]
    pub scale: ScaleMode,

    /// How image data reaches the terminal.
    #[arg(long, value_enum, default_value_t = Transfer::Auto)]
    pub transfer: Transfer,

    /// JPEG quality for Tight, 0 (worst) to 9 (best).
    ///
    /// Unset means no JPEG at all: the protocol says Tight only uses JPEG when a
    /// quality level is given, so leaving this alone is how to ask for a lossless
    /// picture. Set it on a slow link, where lossless is unaffordable.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=9))]
    pub quality: Option<u8>,

    /// Which pixel encoding to ask the server for.
    ///
    /// `auto` offers everything this client decodes and leaves the choice to the
    /// server, which is right over any real network. `raw` sends pixels uncompressed:
    /// far more bytes, and no time spent compressing them, which on a virtual machine
    /// on this same computer is the faster trade by an order of magnitude -- a Retina
    /// macOS guest went from 4 full-screen updates a second under ZRLE to 60.
    #[arg(long, value_enum, default_value_t = Encoding::Auto)]
    pub encoding: Encoding,

    /// Compression level, 0 (least) to 9 (most).
    ///
    /// Lossless either way; this trades the server's CPU against bandwidth. Unset
    /// leaves the choice to the server.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=9))]
    pub compression: Option<u8>,

    /// Target frame rate. Frames are dropped rather than queued when the
    /// terminal cannot keep up.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=240))]
    pub fps: u32,

    /// Never send input to the server.
    #[arg(long)]
    pub view_only: bool,

    /// Do not synchronise clipboards in either direction.
    #[arg(long)]
    pub no_clipboard: bool,

    /// Ask for each frame instead of letting the server push them.
    ///
    /// Pushed frames save a round trip each, and cost the pace: a server pushing as
    /// fast as it can encode decides how hard both ends work, and every update has to
    /// be decoded whether or not there is time to draw it. On a busy screen -- a page
    /// being scrolled -- that can saturate the server, this end, or both. Asking for
    /// one frame at a time gives the pace back, at a round trip per frame.
    #[arg(long)]
    pub no_push: bool,

    /// Local command prefix key, as a single character interpreted as Ctrl+<char>.
    #[arg(long, default_value = "a", value_name = "CHAR")]
    pub prefix: char,

    /// Reconnect automatically, with backoff, when the session drops.
    #[arg(long)]
    pub reconnect: bool,

    /// Render even if the terminal does not answer the Kitty graphics probe.
    #[arg(long)]
    pub force: bool,

    /// Report terminal capabilities and exit.
    #[arg(long)]
    pub print_caps: bool,

    /// Render a synthetic test pattern instead of connecting to a server.
    #[arg(long)]
    pub test_pattern: bool,

    /// Append diagnostics to this file. Logging is off when unset, because
    /// anything written to stdout would corrupt the graphics stream.
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Which pixel encoding to ask the server for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Encoding {
    /// Tight, then ZRLE, then raw: the server picks the best it has.
    #[default]
    Auto,
    /// Tight only, with JPEG when `--quality` is set.
    Tight,
    /// ZRLE only: zlib, lossless. What macOS Screen Sharing speaks.
    Zrle,
    /// Uncompressed. For a server on this machine or a very fast link.
    Raw,
}

/// How the remote framebuffer is mapped onto the terminal's pixel area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ScaleMode {
    /// Ask the server to resize its desktop to exactly the terminal's pixel
    /// area, so one remote pixel is one terminal pixel. Falls back to `fit` if
    /// the server refuses.
    Native,
    /// Scale to fit, preserving aspect ratio, letterboxing the remainder.
    Fit,
    /// Largest whole-number scale factor that fits. Never interpolates.
    Integer,
    /// No scaling: show a 1:1 window onto the remote desktop and pan it.
    #[value(name = "1:1")]
    OneToOne,
}

impl ScaleMode {
    /// The next scaling mode in the cycle, in declaration order and wrapping round.
    pub fn next(self) -> Self {
        match self {
            ScaleMode::Native => ScaleMode::Fit,
            ScaleMode::Fit => ScaleMode::Integer,
            ScaleMode::Integer => ScaleMode::OneToOne,
            ScaleMode::OneToOne => ScaleMode::Native,
        }
    }
}

impl Transfer {
    /// Pick a concrete medium.
    ///
    /// Shared memory needs two things: a terminal that answered the `t=s` probe,
    /// and a terminal on this machine. Over SSH the object would be created on the
    /// wrong side of the connection, and an unprobed terminal would fail silently,
    /// because frames go out with responses suppressed.
    pub fn resolve(self, caps: &crate::term::caps::Caps) -> crate::render::Transfer {
        match self {
            Transfer::Direct => crate::render::Transfer::Direct,
            // An explicit request is honoured, but say so if the terminal never
            // agreed to it.
            Transfer::Shm => {
                if !caps.shm_graphics {
                    tracing::warn!(
                        "shared memory was requested but the terminal did not \
                         answer the t=s probe; expect a blank screen"
                    );
                }
                if !crate::term::shm::terminal_is_local() {
                    tracing::warn!(
                        "shared memory was requested but this looks like an ssh \
                         session; the object would be created on the wrong machine"
                    );
                }
                crate::render::Transfer::Shm
            }
            // Shared memory whenever it is actually available, because the gap is
            // not small. Measured on a full-screen 1600x832 update in 91 tiles
            // (`cargo test --release --test perf -- --ignored --nocapture`):
            //
            //   pack BGRA->RGB into a buffer     1.1 ms/frame
            //   direct: +zlib +base64           14.0 ms/frame   ->   71 fps ceiling
            //   shm: object per tile             1.6 ms/frame   ->  633 fps ceiling
            //   shm: per tile, packed in place   0.9 ms/frame   -> 1124 fps ceiling
            //
            // zlib is the whole story on the direct path. On the shared memory one it
            // is the pack: writing into the mapping rather than into a buffer for a
            // copy to follow is most of the difference between the last two rows. One
            // object for the whole frame would be faster still -- 0.7 ms/frame, also
            // measured -- but an object can be placed only once, because the terminal
            // unlinks what it reads; see RENDERING.md. The probe is what makes this
            // safe to default to --
            // frames go out with responses suppressed, so a medium the terminal
            // cannot handle would fail invisibly, and silence about `t=s` sends us
            // down the path that always works.
            Transfer::Auto => {
                if caps.shm_graphics && crate::term::shm::terminal_is_local() {
                    crate::render::Transfer::Shm
                } else {
                    crate::render::Transfer::Direct
                }
            }
        }
    }
}

/// Which Kitty graphics transmission medium to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Transfer {
    /// Whatever is known to work everywhere, currently the same as `direct`.
    Auto,
    /// Base64 in the escape sequence itself. Works everywhere, including SSH.
    Direct,
    /// POSIX shared memory: skips base64 and compression, at six syscalls per
    /// tile. Worth it for heavy motion on a local terminal, and useless over SSH,
    /// where the object would be created on the wrong machine.
    Shm,
}

impl Args {
    /// Resolve the `host[:display]` argument into a socket address string.
    pub fn server_addr(&self) -> anyhow::Result<String> {
        let spec = self
            .server
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no server given"))?;
        parse_server(spec)
    }

    /// The prefix key as a control byte, e.g. `a` -> 0x01.
    pub fn prefix_char(&self) -> char {
        self.prefix.to_ascii_lowercase()
    }
}

/// Turn a VNC server spec into `host:port`.
///
/// * `host`         -> `host:5900`
/// * `host:1`       -> `host:5901`   (display number, as per convention)
/// * `host:5901`    -> `host:5901`   (values >= 5900 are taken as ports)
/// * `host::5901`   -> `host:5901`   (explicit port)
/// * `[::1]:1`      -> `[::1]:5901`  (bracketed IPv6)
fn parse_server(spec: &str) -> anyhow::Result<String> {
    let spec = spec.trim();
    if spec.is_empty() {
        anyhow::bail!("empty server address");
    }

    // `fe80::1` is a valid IPv6 address and also looks exactly like
    // `host::port`. Resolve the ambiguity by testing for an address first: no
    // hostname can parse as one, so this only ever wins when it should.
    if spec.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok(format!("[{spec}]:5900"));
    }

    // Split off the host part first so IPv6 colons don't confuse us.
    let (host, rest) = if let Some(stripped) = spec.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| anyhow::anyhow!("unterminated IPv6 address in `{spec}`"))?;
        (&stripped[..end], &stripped[end + 1..])
    } else {
        match spec.split_once(':') {
            // A bare IPv6 literal has more than one colon and no brackets.
            Some((_, tail)) if tail.contains(':') && !tail.starts_with(':') => (spec, ""),
            Some((host, _)) => (host, &spec[host.len()..]),
            None => (spec, ""),
        }
    };

    if host.is_empty() {
        anyhow::bail!("missing host in `{spec}`");
    }

    let port = if let Some(explicit) = rest.strip_prefix("::") {
        explicit
            .parse::<u16>()
            .map_err(|_| anyhow::anyhow!("invalid port `{explicit}` in `{spec}`"))?
    } else if let Some(display) = rest.strip_prefix(':') {
        let n: u32 = display
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid display or port `{display}` in `{spec}`"))?;
        if n >= 5900 {
            u16::try_from(n).map_err(|_| anyhow::anyhow!("port {n} out of range"))?
        } else {
            u16::try_from(5900 + n).map_err(|_| anyhow::anyhow!("display {n} out of range"))?
        }
    } else if rest.is_empty() {
        5900
    } else {
        anyhow::bail!("trailing junk `{rest}` in `{spec}`");
    };

    if host.contains(':') {
        Ok(format!("[{host}]:{port}"))
    } else {
        Ok(format!("{host}:{port}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{ScaleMode, parse_server};

    #[test]
    fn bare_host_defaults_to_5900() {
        assert_eq!(parse_server("desk").unwrap(), "desk:5900");
    }

    #[test]
    fn single_colon_is_a_display_number() {
        assert_eq!(parse_server("desk:1").unwrap(), "desk:5901");
        assert_eq!(parse_server("desk:0").unwrap(), "desk:5900");
    }

    #[test]
    fn large_single_colon_values_are_ports() {
        assert_eq!(parse_server("desk:5901").unwrap(), "desk:5901");
    }

    #[test]
    fn double_colon_is_an_explicit_port() {
        assert_eq!(parse_server("desk::5999").unwrap(), "desk:5999");
        assert_eq!(parse_server("desk::80").unwrap(), "desk:80");
    }

    #[test]
    fn ipv6_needs_brackets_for_a_display() {
        assert_eq!(parse_server("[::1]:1").unwrap(), "[::1]:5901");
        assert_eq!(parse_server("[::1]::5900").unwrap(), "[::1]:5900");
        // Unbracketed IPv6 is accepted as a host with the default port.
        assert_eq!(parse_server("fe80::1").unwrap(), "[fe80::1]:5900");
    }

    #[test]
    fn rejects_nonsense() {
        assert!(parse_server("").is_err());
        assert!(parse_server(":1").is_err());
        assert!(parse_server("desk:abc").is_err());
        assert!(parse_server("[::1").is_err());
    }

    #[test]
    fn the_scale_modes_cycle_and_come_back_round() {
        let mut mode = ScaleMode::Native;
        let mut seen = vec![mode];
        for _ in 0..3 {
            mode = mode.next();
            seen.push(mode);
        }
        assert_eq!(
            seen,
            vec![
                ScaleMode::Native,
                ScaleMode::Fit,
                ScaleMode::Integer,
                ScaleMode::OneToOne,
            ]
        );
        assert_eq!(mode.next(), ScaleMode::Native);
    }
}
