//! Thumbnails: the small preview a camera stores inside each photo, and decoding images
//! into pixels with Windows Imaging Component (WIC), which already knows JPEG, PNG, GIF,
//! BMP, and WebP/HEIC where Windows has those codecs installed.
//!
//! Reading the first [`HEAD_BYTES`] of a photo is enough to find its EXIF preview and
//! orientation, so a thumbnail costs a small read rather than the whole file.

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

/// How much of a photo to read to find its EXIF preview.
pub const HEAD_BYTES: usize = 128 * 1024;

/// Images with no preview of their own are read whole up to this size.
pub const WHOLE_MAX: u64 = 4 * 1024 * 1024;

/// Longest side of the thumbnails the app shows.
pub const SIDE: u32 = 192;

/// An encoded image (JPEG, PNG, BMP...) and how it must be turned to stand upright.
pub struct Encoded {
    pub bytes: Vec<u8>,
    /// EXIF orientation, 1 to 8 (1: as stored).
    pub orientation: u16,
}

/// Decoded pixels, RGBA, rows top to bottom.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn extension(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

pub fn is_image(name: &str) -> bool {
    matches!(extension(name).as_str(), "jpg" | "jpeg" | "png" | "webp" | "heic" | "heif" | "gif" | "bmp")
}

pub fn is_video(name: &str) -> bool {
    matches!(extension(name).as_str(), "mp4" | "mov" | "3gp" | "mkv" | "webm" | "avi" | "m4v")
}

/// A thumbnail from the start of a file: its EXIF preview, or the whole thing when the start
/// is all there is (`complete`) and it is an image.
pub fn from_head(name: &str, head: Vec<u8>, complete: bool) -> Option<Encoded> {
    if let Some((preview, orientation)) = exif_preview(&head) {
        return Some(Encoded { bytes: preview.to_vec(), orientation });
    }
    (complete && is_image(name)).then(|| {
        let orientation = exif_orientation(&head);
        Encoded { bytes: head, orientation }
    })
}

// ---------------------------------------------------------------------------
// EXIF

/// The TIFF block of a JPEG's EXIF segment, as far as `head` reaches.
fn exif_tiff(head: &[u8]) -> Option<&[u8]> {
    if head.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= head.len() {
        if head[i] != 0xFF {
            return None;
        }
        let marker = head[i + 1];
        // Start of the image data: no metadata after this.
        if marker == 0xDA {
            return None;
        }
        let len = u16::from_be_bytes([head[i + 2], head[i + 3]]) as usize;
        let body = &head[(i + 4).min(head.len())..(i + 2 + len).min(head.len())];
        if marker == 0xE1 && body.starts_with(b"Exif\0\0") {
            return Some(&body[6..]);
        }
        i += 2 + len;
    }
    None
}

struct Tiff<'a> {
    data: &'a [u8],
    little: bool,
}

impl Tiff<'_> {
    fn u16(&self, at: usize) -> Option<u16> {
        let b: [u8; 2] = self.data.get(at..at + 2)?.try_into().ok()?;
        Some(if self.little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let b: [u8; 4] = self.data.get(at..at + 4)?.try_into().ok()?;
        Some(if self.little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }

    /// The entries of the IFD at `at` as (tag, value) for single SHORT/LONG values, and the
    /// offset of the next IFD.
    fn ifd(&self, at: usize) -> Option<(Vec<(u16, u32)>, u32)> {
        let count = self.u16(at)? as usize;
        let mut out = Vec::with_capacity(count);
        for k in 0..count {
            let e = at + 2 + k * 12;
            let tag = self.u16(e)?;
            let kind = self.u16(e + 2)?;
            let value = match kind {
                3 => self.u16(e + 8)? as u32,
                4 => self.u32(e + 8)?,
                _ => continue,
            };
            out.push((tag, value));
        }
        let next = self.u32(at + 2 + count * 12).unwrap_or(0);
        Some((out, next))
    }
}

fn parse_tiff(tiff: &[u8]) -> Option<Tiff<'_>> {
    let little = match tiff.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let t = Tiff { data: tiff, little };
    (t.u16(2)? == 42).then_some(t)
}

/// The photo's EXIF orientation (1 to 8), or 1 when it has none.
pub fn exif_orientation(head: &[u8]) -> u16 {
    (|| {
        let t = parse_tiff(exif_tiff(head)?)?;
        let (ifd0, _) = t.ifd(t.u32(4)? as usize)?;
        ifd0.iter().find(|(tag, _)| *tag == 0x0112).map(|(_, v)| *v as u16)
    })()
    .filter(|o| (1..=8).contains(o))
    .unwrap_or(1)
}

/// The JPEG preview stored in a JPEG's EXIF data, with the photo's orientation.
pub fn exif_preview(head: &[u8]) -> Option<(&[u8], u16)> {
    let t = parse_tiff(exif_tiff(head)?)?;
    let (ifd0, next) = t.ifd(t.u32(4)? as usize)?;
    let orientation = ifd0.iter().find(|(tag, _)| *tag == 0x0112).map(|(_, v)| *v as u16).filter(|o| (1..=8).contains(o)).unwrap_or(1);
    if next == 0 {
        return None;
    }
    let (ifd1, _) = t.ifd(next as usize)?;
    let offset = ifd1.iter().find(|(tag, _)| *tag == 0x0201)?.1 as usize;
    let len = ifd1.iter().find(|(tag, _)| *tag == 0x0202)?.1 as usize;
    let preview = t.data.get(offset..offset.checked_add(len)?)?;
    (preview.starts_with(&[0xFF, 0xD8])).then_some((preview, orientation))
}

// ---------------------------------------------------------------------------
// Pixels

/// Turn an image upright according to its EXIF orientation.
pub fn orient(img: Image, orientation: u16) -> Image {
    if !(2..=8).contains(&orientation) {
        return img;
    }
    let (w, h) = (img.width as usize, img.height as usize);
    let swap = orientation >= 5;
    let (nw, nh) = if swap { (h, w) } else { (w, h) };
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        for x in 0..nw {
            let (sx, sy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                _ => (w - 1 - y, x),
            };
            let (d, s) = ((y * nw + x) * 4, (sy * w + sx) * 4);
            out[d..d + 4].copy_from_slice(&img.rgba[s..s + 4]);
        }
    }
    Image { width: nw as u32, height: nh as u32, rgba: out }
}

/// Decode an image and shrink it to fit `max_side`. COM must be initialised on this thread.
pub fn decode(bytes: &[u8], max_side: u32) -> Result<Image> {
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(bytes)?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .context("not an image Windows can read")?;
        let frame = decoder.GetFrame(0)?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h)?;
        if w == 0 || h == 0 {
            bail!("empty image");
        }
        let scale = (max_side as f64 / w.max(h) as f64).min(1.0);
        let (nw, nh) = (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1));
        let mut source: IWICBitmapSource = frame.cast()?;
        if (nw, nh) != (w, h) {
            let scaler = factory.CreateBitmapScaler()?;
            scaler.Initialize(&source, nw, nh, WICBitmapInterpolationModeFant)?;
            source = scaler.cast()?;
        }
        let converter = factory.CreateFormatConverter()?;
        converter.Initialize(&source, &GUID_WICPixelFormat32bppRGBA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let mut rgba = vec![0u8; (nw * nh * 4) as usize];
        converter.CopyPixels(std::ptr::null(), nw * 4, &mut rgba)?;
        Ok(Image { width: nw, height: nh, rgba })
    }
}

/// A 32-bit BMP file of `img`, for previews made up on the spot (the demo phone).
pub fn bmp(img: &Image) -> Vec<u8> {
    let pixels = img.rgba.len() as u32;
    let mut out = Vec::with_capacity(54 + pixels as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(54 + pixels).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(img.width as i32).to_le_bytes());
    out.extend_from_slice(&(-(img.height as i32)).to_le_bytes()); // top-down rows
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]);
    for px in img.rgba.chunks_exact(4) {
        out.extend_from_slice(&[px[2], px[1], px[0], 255]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JPEG start with an EXIF segment: IFD0 holds the orientation, IFD1 points at `preview`.
    fn jpeg_with_exif(orientation: u16, preview: &[u8], little: bool) -> Vec<u8> {
        let u16b = |v: u16| if little { v.to_le_bytes() } else { v.to_be_bytes() };
        let u32b = |v: u32| if little { v.to_le_bytes() } else { v.to_be_bytes() };
        let mut tiff = Vec::new();
        tiff.extend_from_slice(if little { b"II" } else { b"MM" });
        tiff.extend_from_slice(&u16b(42));
        tiff.extend_from_slice(&u32b(8));
        // IFD0 at 8: one entry, then the offset of IFD1 (8 + 2 + 12 + 4 = 26).
        tiff.extend_from_slice(&u16b(1));
        tiff.extend_from_slice(&u16b(0x0112));
        tiff.extend_from_slice(&u16b(3));
        tiff.extend_from_slice(&u32b(1));
        tiff.extend_from_slice(&u16b(orientation));
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&u32b(26));
        // IFD1 at 26: offset and length of the preview, which follows (26 + 2 + 24 + 4 = 56).
        tiff.extend_from_slice(&u16b(2));
        for (tag, value) in [(0x0201u16, 56u32), (0x0202, preview.len() as u32)] {
            tiff.extend_from_slice(&u16b(tag));
            tiff.extend_from_slice(&u16b(4));
            tiff.extend_from_slice(&u32b(1));
            tiff.extend_from_slice(&u32b(value));
        }
        tiff.extend_from_slice(&u32b(0));
        tiff.extend_from_slice(preview);
        let mut body = b"Exif\0\0".to_vec();
        body.extend_from_slice(&tiff);
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0]; // an APP0 first, as cameras write
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(&body);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0, 2]);
        jpeg
    }

    #[test]
    fn finds_the_exif_preview_and_orientation() {
        let preview = [0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9];
        for little in [true, false] {
            let jpeg = jpeg_with_exif(6, &preview, little);
            let (found, orientation) = exif_preview(&jpeg).expect("preview");
            assert_eq!(found, preview);
            assert_eq!(orientation, 6);
            assert_eq!(exif_orientation(&jpeg), 6);
        }
    }

    #[test]
    fn a_cut_off_head_or_other_files_have_no_preview() {
        let jpeg = jpeg_with_exif(1, &[0xFF, 0xD8, 9, 9], true);
        assert!(exif_preview(&jpeg[..40]).is_none());
        assert!(exif_preview(b"\x89PNG\r\n\x1a\n").is_none());
        assert_eq!(exif_orientation(b"nothing"), 1);
    }

    #[test]
    fn orientation_turns_pixels_upright() {
        // 2 wide, 1 high: red then green.
        let img = Image { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 255, 0, 255] };
        let turned = orient(img.clone(), 6);
        assert_eq!((turned.width, turned.height), (1, 2));
        assert_eq!(turned.rgba, vec![255, 0, 0, 255, 0, 255, 0, 255], "rotated clockwise: red on top");
        let flipped = orient(img.clone(), 3);
        assert_eq!(flipped.rgba, vec![0, 255, 0, 255, 255, 0, 0, 255]);
        let left = orient(img.clone(), 8);
        assert_eq!(left.rgba, vec![0, 255, 0, 255, 255, 0, 0, 255], "rotated anticlockwise: green on top");
        assert_eq!(orient(img.clone(), 1), img);
    }

    #[test]
    fn decodes_and_shrinks_with_wic() {
        let _ = crate::mtp::init_com();
        let (w, h) = (40u32, 20u32);
        let mut rgba = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[if x < w / 2 { 200 } else { 10 }, (y * 10) as u8, 50, 255]);
            }
        }
        let img = decode(&bmp(&Image { width: w, height: h, rgba }), 10).unwrap();
        assert_eq!((img.width, img.height), (10, 5));
        assert!(img.rgba[0] > 150 && img.rgba[(9 * 4) as usize] < 60, "left half red, right half not");
        assert!(decode(b"not an image", 10).is_err());
    }
}
