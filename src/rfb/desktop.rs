//! Negotiated desktop layout and resize results. Geometry is always server-confirmed.
use crate::rfb::{Rect, VncError, limits::dimensions};
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenLayout {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopLayout {
    pub width: u16,
    pub height: u16,
    pub screens: Vec<ScreenLayout>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopReason {
    Server,
    ThisClient,
    OtherClient,
    Unknown(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopStatus {
    Success,
    Prohibited,
    OutOfResources,
    InvalidLayout,
    Forwarded,
    Unknown(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopUpdate {
    pub reason: DesktopReason,
    pub status: DesktopStatus,
    /// Absent on failed/forwarded replies, whose geometry is undefined on the wire.
    pub layout: Option<DesktopLayout>,
}

impl DesktopLayout {
    pub(crate) fn validate(&self) -> Result<(), VncError> {
        dimensions(self.width, self.height)?;
        if self.screens.len() > 255 {
            return Err(VncError::InvalidImageData);
        }
        for (index, s) in self.screens.iter().enumerate() {
            if s.width == 0
                || s.height == 0
                || u32::from(s.x) + u32::from(s.width) > u32::from(self.width)
                || u32::from(s.y) + u32::from(s.height) > u32::from(self.height)
            {
                return Err(VncError::InvalidImageData);
            }
            if self.screens[..index].iter().any(|other| other.id == s.id) {
                return Err(VncError::InvalidImageData);
            }
        }
        Ok(())
    }
}

impl DesktopUpdate {
    pub(crate) async fn read<S: AsyncRead + Unpin>(
        reader: &mut S,
        rect: Rect,
    ) -> Result<Self, VncError> {
        let count = reader.read_u8().await?;
        let mut padding = [0; 3];
        reader.read_exact(&mut padding).await?;
        let mut screens = Vec::with_capacity(usize::from(count));
        for _ in 0..count {
            screens.push(ScreenLayout {
                id: reader.read_u32().await?,
                x: reader.read_u16().await?,
                y: reader.read_u16().await?,
                width: reader.read_u16().await?,
                height: reader.read_u16().await?,
                flags: reader.read_u32().await?,
            });
        }
        let reason = match rect.x {
            0 => DesktopReason::Server,
            1 => DesktopReason::ThisClient,
            2 => DesktopReason::OtherClient,
            n => DesktopReason::Unknown(n),
        };
        let status = if reason != DesktopReason::ThisClient {
            DesktopStatus::Success
        } else {
            match rect.y {
                0 => DesktopStatus::Success,
                1 => DesktopStatus::Prohibited,
                2 => DesktopStatus::OutOfResources,
                3 => DesktopStatus::InvalidLayout,
                4 => DesktopStatus::Forwarded,
                n => DesktopStatus::Unknown(n),
            }
        };
        let layout = if status == DesktopStatus::Success {
            let layout = DesktopLayout {
                width: rect.width,
                height: rect.height,
                screens,
            };
            layout.validate()?;
            Some(layout)
        } else {
            None
        };
        Ok(Self {
            reason,
            status,
            layout,
        })
    }
}
