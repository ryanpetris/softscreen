#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    I420,
    Nv12,
}

impl PixelFormat {
    pub fn name(self) -> &'static str {
        match self {
            Self::I420 => "I420",
            Self::Nv12 => "NV12",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub kr: f32,
    pub kb: f32,
    pub full_range: bool,
}

impl Color {
    pub(crate) fn from_caps(caps: &gstreamer::CapsRef) -> Self {
        use gstreamer_video::{VideoColorRange, VideoColorimetry};

        let tag = caps
            .structure(0)
            .and_then(|s| s.get::<&str>("colorimetry").ok())
            .and_then(|s| s.parse::<VideoColorimetry>().ok());
        // Untagged VP8 uses limited-range BT.601, including HD browser captures.
        let (kr, kb) = tag
            .as_ref()
            .and_then(|c| c.matrix().kr_kb().ok())
            .unwrap_or((0.299, 0.114));
        Self {
            kr: kr as f32,
            kb: kb as f32,
            full_range: tag.is_some_and(|c| c.range() == VideoColorRange::Range0_255),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoFormat {
    pub pixel: PixelFormat,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub(crate) format: VideoFormat,
    pub(crate) planes: [Option<Plane>; 3],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Plane {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub channels: u32,
    pub offset: usize,
}

impl Layout {
    /// Describes each plane by its offset and positive row stride in the decoded buffer.
    pub fn new(format: VideoFormat, offsets_and_strides: &[(usize, u32)]) -> Option<Self> {
        let VideoFormat {
            width,
            height,
            pixel,
        } = format;
        let count = if pixel == PixelFormat::I420 { 3 } else { 2 };
        if width == 0 || height == 0 || offsets_and_strides.len() != count {
            return None;
        }

        let mut planes = [None; 3];
        for (i, &(offset, stride)) in offsets_and_strides.iter().enumerate() {
            let (width, height, channels) = if i == 0 {
                (width, height, 1)
            } else {
                let channels = if pixel == PixelFormat::Nv12 { 2 } else { 1 };
                (width.div_ceil(2), height.div_ceil(2), channels)
            };
            if stride < width.checked_mul(channels)? || !stride.is_multiple_of(channels) {
                return None;
            }
            planes[i] = Some(Plane {
                width,
                height,
                channels,
                stride,
                offset,
            });
        }
        Some(Self { format, planes })
    }

    pub fn fits(&self, len: usize) -> bool {
        self.planes.iter().flatten().all(|p| {
            let rows = u64::from(p.stride) * u64::from(p.height - 1);
            let last = u64::from(p.width) * u64::from(p.channels);
            len.checked_sub(p.offset)
                .is_some_and(|remaining| remaining as u64 >= rows + last)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_odd_frames_require_the_last_chroma_sample() {
        let format = VideoFormat {
            pixel: PixelFormat::I420,
            width: 5,
            height: 3,
        };
        let i420 = Layout::new(format, &[(3, 8), (27, 4), (35, 4)]).unwrap();
        assert!(i420.fits(42));
        assert!(!i420.fits(41));

        let format = VideoFormat {
            pixel: PixelFormat::Nv12,
            ..format
        };
        let nv12 = Layout::new(format, &[(3, 8), (27, 8)]).unwrap();
        assert!(nv12.fits(41));
        assert!(!nv12.fits(40));
        assert!(Layout::new(format, &[(0, 5), (15, 5)]).is_none());
        let overflow = Layout::new(format, &[(0, 5), (usize::MAX, 6)]).unwrap();
        assert!(!overflow.fits(usize::MAX));
    }
}
