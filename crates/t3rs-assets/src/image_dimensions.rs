//! Displayed image dimensions read from a file's header bytes.

/// Allows several 64 KiB JPEG metadata segments before the dimensions header.
pub const IMAGE_DIMENSIONS_HEADER_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
}

impl ImageDimensions {
    fn swapped(self) -> Self {
        Self {
            width: self.height,
            height: self.width,
        }
    }
}

fn u16_at(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u16> {
    let raw: [u8; 2] = bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
    Some(if little_endian {
        u16::from_le_bytes(raw)
    } else {
        u16::from_be_bytes(raw)
    })
}

fn u32_at(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u32> {
    let raw: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(if little_endian {
        u32::from_le_bytes(raw)
    } else {
        u32::from_be_bytes(raw)
    })
}

/// Width and height as displayed (EXIF rotation applied) for PNG, GIF, WebP and JPEG headers.
pub fn read_image_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    read_png(bytes)
        .or_else(|| read_gif(bytes))
        .or_else(|| read_webp(bytes))
        .or_else(|| read_jpeg(bytes))
        .filter(|dimensions| dimensions.width > 0 && dimensions.height > 0)
}

fn read_png(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 24 || &bytes[..4] != b"\x89PNG" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let dimensions = ImageDimensions {
        width: u32_at(bytes, 16, false)?,
        height: u32_at(bytes, 20, false)?,
    };
    let mut offset = 8usize;
    while offset + 8 <= bytes.len() {
        let length = u32_at(bytes, offset, false)? as usize;
        let end = offset + 12 + length;
        let chunk_type = &bytes[offset + 4..offset + 8];
        if end > bytes.len() || chunk_type == b"IDAT" {
            break;
        }
        if chunk_type == b"eXIf" {
            if !tiff_orientation_swaps_axes(bytes, offset + 8, end - 4) {
                break;
            }
            return Some(dimensions.swapped());
        }
        offset = end;
    }
    Some(dimensions)
}

fn read_gif(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 10 || &bytes[..4] != b"GIF8" {
        return None;
    }
    Some(ImageDimensions {
        width: u16_at(bytes, 6, true)?.into(),
        height: u16_at(bytes, 8, true)?.into(),
    })
}

fn read_webp(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 16 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8 " if bytes.len() >= 30 => Some(ImageDimensions {
            width: (u16_at(bytes, 26, true)? & 0x3fff).into(),
            height: (u16_at(bytes, 28, true)? & 0x3fff).into(),
        }),
        b"VP8L" if bytes.len() >= 25 => {
            let packed = u32_at(bytes, 21, true)?;
            Some(ImageDimensions {
                width: (packed & 0x3fff) + 1,
                height: ((packed >> 14) & 0x3fff) + 1,
            })
        }
        b"VP8X" if bytes.len() >= 30 => {
            let u24 = |offset: usize| {
                u32::from(bytes[offset])
                    | u32::from(bytes[offset + 1]) << 8
                    | u32::from(bytes[offset + 2]) << 16
            };
            Some(ImageDimensions {
                width: u24(24) + 1,
                height: u24(27) + 1,
            })
        }
        _ => None,
    }
}

fn read_jpeg(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut offset = 2usize;
    let mut rotated = false;
    let mut frame: Option<ImageDimensions> = None;
    while offset + 9 <= bytes.len() {
        if bytes[offset] != 0xff {
            break;
        }
        let marker = bytes[offset + 1];
        if marker == 0xff {
            offset += 1;
            continue;
        }
        // Exclude arithmetic-coding and Huffman-table markers from the frame-header range.
        if (0xc0..=0xcf).contains(&marker)
            && !matches!(marker, 0xc4 | 0xc8 | 0xcc)
            && frame.is_none()
        {
            frame = Some(ImageDimensions {
                height: u16_at(bytes, offset + 5, false)?.into(),
                width: u16_at(bytes, offset + 7, false)?.into(),
            });
        }
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        // TEM and the restart markers stand alone, with no length field.
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            offset += 2;
            continue;
        }
        let length = usize::from(u16_at(bytes, offset + 2, false)?);
        // EXIF rotation swaps the displayed axes.
        if marker == 0xe1 && !rotated {
            rotated = exif_orientation_swaps_axes(bytes, offset + 4, offset + 2 + length);
        }
        if let (Some(frame), true) = (frame, rotated) {
            return Some(frame.swapped());
        }
        if length < 2 {
            break;
        }
        offset += 2 + length;
    }
    frame
}

fn exif_orientation_swaps_axes(bytes: &[u8], start: usize, end: usize) -> bool {
    let end = end.min(bytes.len());
    if end < start + 14 || &bytes[start..start + 4] != b"Exif" {
        return false;
    }
    tiff_orientation_swaps_axes(bytes, start + 6, end)
}

fn tiff_orientation_swaps_axes(bytes: &[u8], tiff: usize, end: usize) -> bool {
    let end = end.min(bytes.len());
    if end < tiff + 8 {
        return false;
    }
    let little_endian = match &bytes[tiff..tiff + 2] {
        b"II" => true,
        b"MM" => false,
        _ => return false,
    };
    let scan = || -> Option<bool> {
        let ifd = tiff + u32_at(bytes, tiff + 4, little_endian)? as usize;
        if ifd + 2 > end {
            return Some(false);
        }
        let entries = usize::from(u16_at(bytes, ifd, little_endian)?);
        for index in 0..entries {
            let entry = ifd + 2 + index * 12;
            if entry + 12 > end {
                return Some(false);
            }
            if u16_at(bytes, entry, little_endian)? == 0x0112 {
                let orientation = u16_at(bytes, entry + 8, little_endian)?;
                return Some((5..=8).contains(&orientation));
            }
        }
        Some(false)
    };
    scan().unwrap_or(false)
}

#[cfg(test)]
pub(crate) mod test_images {
    /// A PNG header declaring `width`x`height`, enough for dimension reads.
    pub fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dims(width: u32, height: u32) -> Option<ImageDimensions> {
        Some(ImageDimensions { width, height })
    }

    fn tiff(orientation: u16) -> Vec<u8> {
        let mut tiff = b"II*\0".to_vec();
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff
    }

    fn jpeg(width: u16, height: u16, orientation: Option<u16>) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8];
        if let Some(orientation) = orientation {
            let mut payload = b"Exif\0\0".to_vec();
            payload.extend_from_slice(&tiff(orientation));
            bytes.extend_from_slice(&[0xff, 0xe1]);
            bytes.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            bytes.extend_from_slice(&payload);
        }
        bytes.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        bytes.extend_from_slice(&[0xff, 0xd9]);
        bytes
    }

    #[test]
    fn reads_png() {
        assert_eq!(
            read_image_dimensions(&test_images::png(640, 480)),
            dims(640, 480)
        );
        assert_eq!(read_image_dimensions(&test_images::png(0, 480)), None);
    }

    #[test]
    fn png_exif_rotation_swaps_axes() {
        let mut bytes = test_images::png(640, 480);
        let exif = tiff(6);
        bytes.extend_from_slice(&(exif.len() as u32).to_be_bytes());
        bytes.extend_from_slice(b"eXIf");
        bytes.extend_from_slice(&exif);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(read_image_dimensions(&bytes), dims(480, 640));
    }

    #[test]
    fn reads_gif() {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&[0x40, 0x01, 0xf0, 0x00]);
        assert_eq!(read_image_dimensions(&bytes), dims(320, 240));
    }

    #[test]
    fn reads_webp_variants() {
        let mut vp8x = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        vp8x.extend_from_slice(&[0; 8]);
        vp8x.extend_from_slice(&[0x1f, 0x03, 0x00, 0x57, 0x02, 0x00]);
        assert_eq!(read_image_dimensions(&vp8x), dims(800, 600));

        let mut vp8l = b"RIFF\0\0\0\0WEBPVP8L".to_vec();
        vp8l.extend_from_slice(&[0; 5]);
        let packed: u32 = 99 | (49 << 14);
        vp8l.extend_from_slice(&packed.to_le_bytes());
        assert_eq!(read_image_dimensions(&vp8l), dims(100, 50));

        let mut vp8 = b"RIFF\0\0\0\0WEBPVP8 ".to_vec();
        vp8.extend_from_slice(&[0; 10]);
        vp8.extend_from_slice(&[0x80, 0x02, 0xe0, 0x01]);
        assert_eq!(read_image_dimensions(&vp8), dims(640, 480));
    }

    #[test]
    fn reads_jpeg_with_and_without_rotation() {
        assert_eq!(
            read_image_dimensions(&jpeg(1024, 768, None)),
            dims(1024, 768)
        );
        assert_eq!(
            read_image_dimensions(&jpeg(1024, 768, Some(1))),
            dims(1024, 768)
        );
        assert_eq!(
            read_image_dimensions(&jpeg(1024, 768, Some(8))),
            dims(768, 1024)
        );
    }

    #[test]
    fn rejects_unknown_and_truncated_input() {
        assert_eq!(read_image_dimensions(b""), None);
        assert_eq!(read_image_dimensions(b"not an image at all, promise"), None);
        assert_eq!(
            read_image_dimensions(&[0xff, 0xd8, 0xff, 0xe1, 0xff, 0xff]),
            None
        );
    }
}
