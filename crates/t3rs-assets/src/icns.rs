//! Apple icon containers: browsers cannot draw `.icns`, so the embedded PNG is served instead.

use crate::image_dimensions::read_image_dimensions;

const ICNS_MAGIC: &[u8; 4] = b"icns";
const PNG_MAGIC: &[u8; 4] = b"\x89PNG";
const ICNS_HEADER_BYTES: usize = 8;

fn u32_be(bytes: &[u8], offset: usize) -> usize {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]) as usize
}

/// The embedded PNG closest to `min_size`: the smallest one at least that wide, else the widest.
pub fn extract_icns_png(bytes: &[u8], min_size: u32) -> Option<Vec<u8>> {
    if bytes.len() < ICNS_HEADER_BYTES || &bytes[..4] != ICNS_MAGIC {
        return None;
    }
    let end = u32_be(bytes, 4).min(bytes.len());
    let mut best: Option<(&[u8], u32)> = None;
    let mut offset = ICNS_HEADER_BYTES;
    while offset + ICNS_HEADER_BYTES <= end {
        let length = u32_be(bytes, offset + 4);
        if length < ICNS_HEADER_BYTES || offset + length > end {
            break;
        }
        let entry = &bytes[offset + ICNS_HEADER_BYTES..offset + length];
        offset += length;
        if !entry.starts_with(PNG_MAGIC) {
            continue;
        }
        let Some(width) = read_image_dimensions(entry).map(|dimensions| dimensions.width) else {
            continue;
        };
        let is_better = match best {
            None => true,
            Some((_, best_width)) if best_width < min_size => width > best_width,
            Some((_, best_width)) => width >= min_size && width < best_width,
        };
        if is_better {
            best = Some((entry, width));
        }
    }
    best.map(|(png, _)| png.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_dimensions::test_images::png;

    fn icns(entries: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (kind, data) in entries {
            body.extend_from_slice(*kind);
            body.extend_from_slice(&((data.len() + 8) as u32).to_be_bytes());
            body.extend_from_slice(data);
        }
        let mut bytes = b"icns".to_vec();
        bytes.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    #[test]
    fn picks_the_smallest_png_at_least_min_size() {
        let bytes = icns(&[
            (b"ic07", png(128, 128)),
            (b"ic10", png(1024, 1024)),
            (b"icp5", png(32, 32)),
            (b"ic08", png(256, 256)),
        ]);
        assert_eq!(extract_icns_png(&bytes, 96), Some(png(128, 128)));
        assert_eq!(extract_icns_png(&bytes, 200), Some(png(256, 256)));
    }

    #[test]
    fn falls_back_to_the_widest_png_below_min_size() {
        let bytes = icns(&[(b"icp4", png(16, 16)), (b"icp5", png(32, 32))]);
        assert_eq!(extract_icns_png(&bytes, 96), Some(png(32, 32)));
    }

    #[test]
    fn skips_non_png_entries_and_rejects_bad_containers() {
        let bytes = icns(&[(b"il32", vec![1, 2, 3, 4, 5]), (b"ic07", png(128, 128))]);
        assert_eq!(extract_icns_png(&bytes, 96), Some(png(128, 128)));
        assert_eq!(extract_icns_png(&icns(&[(b"il32", vec![1; 9])]), 96), None);
        assert_eq!(extract_icns_png(b"nope", 96), None);
        assert_eq!(extract_icns_png(&png(1, 1), 96), None);

        let mut truncated = icns(&[(b"ic07", png(128, 128))]);
        truncated.truncate(truncated.len() - 4);
        assert_eq!(extract_icns_png(&truncated, 96), None);
    }
}
