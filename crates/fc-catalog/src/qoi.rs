//! QOI ("Quite OK Image") encoding for cached thumbnails: lossless, about half the size of
//! raw pixels on video frames, fast in both directions and readable by common image tools.
//! Specification: <https://qoiformat.org/qoi-specification.pdf>.

const MAGIC: &[u8; 4] = b"qoif";
const HEADER_LEN: usize = 14;
const END: [u8; 8] = [0, 0, 0, 0, 0, 0, 0, 1];
const OP_INDEX: u8 = 0x00;
const OP_DIFF: u8 = 0x40;
const OP_LUMA: u8 = 0x80;
const OP_RUN: u8 = 0xc0;
const OP_RGB: u8 = 0xfe;
const OP_RGBA: u8 = 0xff;
const MASK: u8 = 0xc0;
/// Largest image accepted when decoding, to bound memory on a corrupt file.
const MAX_PIXELS: u64 = 1 << 26;

fn slot(p: [u8; 4]) -> usize {
    (usize::from(p[0]) * 3 + usize::from(p[1]) * 5 + usize::from(p[2]) * 7 + usize::from(p[3]) * 11)
        % 64
}

/// Encodes RGBA8 pixels (`width * height * 4` bytes, rows top to bottom). The color space byte
/// says "sRGB with linear alpha", which is how display-referred thumbnails are shown.
pub fn encode_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    assert_eq!(
        rgba.len() as u64,
        u64::from(width) * u64::from(height) * 4,
        "RGBA buffer does not match the image size"
    );
    let mut out = Vec::with_capacity(HEADER_LEN + rgba.len() / 2 + END.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[4, 0]);

    let mut index = [[0u8; 4]; 64];
    let mut prev = [0u8, 0, 0, 255];
    let mut run = 0u8;
    let count = rgba.len() / 4;
    for (i, &px) in rgba.as_chunks::<4>().0.iter().enumerate() {
        if px == prev {
            run += 1;
            if run == 62 || i + 1 == count {
                out.push(OP_RUN | (run - 1));
                run = 0;
            }
            continue;
        }
        if run > 0 {
            out.push(OP_RUN | (run - 1));
            run = 0;
        }
        let s = slot(px);
        if index[s] == px {
            out.push(OP_INDEX | s as u8);
        } else {
            index[s] = px;
            if px[3] == prev[3] {
                let d = |c: usize| i16::from(px[c].wrapping_sub(prev[c]) as i8);
                let (dr, dg, db) = (d(0), d(1), d(2));
                let (dr_dg, db_dg) = (dr - dg, db - dg);
                if (-2..=1).contains(&dr) && (-2..=1).contains(&dg) && (-2..=1).contains(&db) {
                    out.push(
                        OP_DIFF | ((dr + 2) as u8) << 4 | ((dg + 2) as u8) << 2 | (db + 2) as u8,
                    );
                } else if (-32..=31).contains(&dg)
                    && (-8..=7).contains(&dr_dg)
                    && (-8..=7).contains(&db_dg)
                {
                    out.push(OP_LUMA | (dg + 32) as u8);
                    out.push(((dr_dg + 8) as u8) << 4 | (db_dg + 8) as u8);
                } else {
                    out.extend_from_slice(&[OP_RGB, px[0], px[1], px[2]]);
                }
            } else {
                out.extend_from_slice(&[OP_RGBA, px[0], px[1], px[2], px[3]]);
            }
        }
        prev = px;
    }
    out.extend_from_slice(&END);
    out
}

/// Decodes a QOI image to `(width, height, rgba)`, or `None` if it is malformed.
pub fn decode_rgba(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if data.len() < HEADER_LEN + END.len() || &data[..4] != MAGIC {
        return None;
    }
    let width = u32::from_be_bytes(data[4..8].try_into().ok()?);
    let height = u32::from_be_bytes(data[8..12].try_into().ok()?);
    let (channels, colorspace) = (data[12], data[13]);
    let pixels = u64::from(width) * u64::from(height);
    if !(3..=4).contains(&channels) || colorspace > 1 || pixels == 0 || pixels > MAX_PIXELS {
        return None;
    }
    let body = &data[HEADER_LEN..data.len() - END.len()];
    // One byte encodes at most a run of 62 pixels; a header promising more than the body can
    // hold is corrupt, and must not reserve memory for it.
    if pixels > body.len() as u64 * 62 {
        return None;
    }
    let mut out = Vec::with_capacity(pixels as usize * 4);
    let mut index = [[0u8; 4]; 64];
    let mut px = [0u8, 0, 0, 255];
    let mut p = 0usize;
    let mut run = 0u8;
    for _ in 0..pixels {
        if run > 0 {
            run -= 1;
        } else {
            let b1 = *body.get(p)?;
            p += 1;
            match b1 {
                OP_RGB => {
                    px[..3].copy_from_slice(body.get(p..p + 3)?);
                    p += 3;
                }
                OP_RGBA => {
                    px.copy_from_slice(body.get(p..p + 4)?);
                    p += 4;
                }
                _ => match b1 & MASK {
                    OP_INDEX => px = index[usize::from(b1)],
                    OP_DIFF => {
                        px[0] = px[0].wrapping_add((b1 >> 4) & 3).wrapping_sub(2);
                        px[1] = px[1].wrapping_add((b1 >> 2) & 3).wrapping_sub(2);
                        px[2] = px[2].wrapping_add(b1 & 3).wrapping_sub(2);
                    }
                    OP_LUMA => {
                        let b2 = *body.get(p)?;
                        p += 1;
                        let dg = (b1 & 0x3f).wrapping_sub(32);
                        px[0] = px[0].wrapping_add(dg.wrapping_sub(8).wrapping_add(b2 >> 4));
                        px[1] = px[1].wrapping_add(dg);
                        px[2] = px[2].wrapping_add(dg.wrapping_sub(8).wrapping_add(b2 & 0x0f));
                    }
                    _ => run = b1 & 0x3f,
                },
            }
            index[slot(px)] = px;
        }
        out.extend_from_slice(&px);
    }
    Some((width, height, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
        let enc = encode_rgba(w, h, rgba);
        let (dw, dh, dec) = decode_rgba(&enc).expect("decodes");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(dec, rgba);
        enc
    }

    #[test]
    fn round_trips_every_op() {
        let mut rgba = Vec::new();
        // Runs (including longer than 62), small diffs, luma diffs, full RGB, alpha changes
        // and index hits.
        rgba.extend([10, 20, 30, 255].repeat(70));
        rgba.extend([11, 19, 31, 255]);
        rgba.extend([30, 40, 50, 255]);
        rgba.extend([200, 0, 100, 255]);
        rgba.extend([200, 0, 100, 128]);
        rgba.extend([10, 20, 30, 255]);
        rgba.extend([0, 0, 0, 0]);
        let n = (rgba.len() / 4) as u32;
        round_trip(n, 1, &rgba);
    }

    #[test]
    fn round_trips_a_gradient_and_compresses_it() {
        let (w, h) = (64u32, 48u32);
        let mut rgba = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgba.extend([x as u8, y as u8, ((x + y) / 2) as u8, 255]);
            }
        }
        let enc = round_trip(w, h, &rgba);
        assert!(
            enc.len() < rgba.len() / 2,
            "{} vs {}",
            enc.len(),
            rgba.len()
        );
    }

    #[test]
    fn rejects_garbage_and_truncation() {
        assert_eq!(decode_rgba(b"not an image at all"), None);
        let enc = encode_rgba(
            2,
            2,
            &[1, 2, 3, 255, 200, 100, 50, 255, 9, 9, 9, 9, 0, 0, 0, 255],
        );
        assert_eq!(decode_rgba(&enc[..enc.len() - 10]), None);
        let mut huge = enc.clone();
        huge[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(decode_rgba(&huge), None);
        // Within the pixel limit, but far more pixels than the body can encode.
        let mut big = enc.clone();
        big[4..8].copy_from_slice(&4096u32.to_be_bytes());
        big[8..12].copy_from_slice(&4096u32.to_be_bytes());
        assert_eq!(decode_rgba(&big), None);
    }

    #[test]
    fn never_panics_on_arbitrary_bytes() {
        // Every op byte after a valid header, with every possible truncation.
        let mut data = Vec::from(*MAGIC);
        data.extend_from_slice(&3u32.to_be_bytes());
        data.extend_from_slice(&3u32.to_be_bytes());
        data.extend_from_slice(&[4, 0]);
        data.extend(0..=255u8);
        data.extend_from_slice(&END);
        for len in 0..=data.len() {
            let _ = decode_rgba(&data[..len]);
        }
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..2000 {
            let mut d = data[..HEADER_LEN].to_vec();
            for _ in 0..64 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                d.push(state as u8);
            }
            if let Some((w, h, rgba)) = decode_rgba(&d) {
                assert_eq!(rgba.len() as u64, u64::from(w) * u64::from(h) * 4);
            }
        }
    }
}
