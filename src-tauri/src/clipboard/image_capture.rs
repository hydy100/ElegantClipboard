use clipboard_rs::common::{RustImage, RustImageBuffer};
use std::{ops::Deref, sync::Arc};

/// Own the encoder's buffer instead of copying the complete PNG into another Vec.
#[derive(Clone)]
pub struct CapturedImage {
    png: Arc<RustImageBuffer>,
    pub dimensions: (i64, i64),
}

impl CapturedImage {
    pub fn encode(image: &impl RustImage) -> Result<Self, String> {
        let (width, height) = image.get_size();
        Ok(Self {
            png: Arc::new(image.to_png().map_err(|e| e.to_string())?),
            dimensions: (width.into(), height.into()),
        })
    }
}

impl Deref for CapturedImage {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.png.get_bytes()
    }
}

impl AsRef<[u8]> for CapturedImage {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl std::fmt::Debug for CapturedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedImage")
            .field("bytes", &self.len())
            .field("dimensions", &self.dimensions)
            .finish()
    }
}

#[cfg(windows)]
pub(super) fn read_windows_dib() -> Option<CapturedImage> {
    read_dib_formats(|format| {
        if !clipboard_win::is_format_avail(format) {
            return None;
        }
        clipboard_win::get_clipboard(clipboard_win::formats::RawData(format)).ok()
    })
}

#[cfg(windows)]
fn read_dib_formats(mut read: impl FnMut(u32) -> Option<Vec<u8>>) -> Option<CapturedImage> {
    use clipboard_rs::common::RustImageData;
    use clipboard_win::formats::{CF_DIB, CF_DIBV5};
    use image::{DynamicImage, codecs::bmp::BmpDecoder};

    [CF_DIBV5, CF_DIB].into_iter().find_map(|format| {
        let bytes = read(format)?;
        // A clipboard DIB has a bitmap info header, not a BMP file header.
        let decoder = BmpDecoder::new_without_file_header(std::io::Cursor::new(bytes)).ok()?;
        let pixels = DynamicImage::from_decoder(decoder).ok()?;
        CapturedImage::encode(&RustImageData::from_dynamic_image(pixels)).ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipboard_rs::common::RustImageData;

    #[cfg(windows)]
    #[test]
    fn malformed_dibv5_does_not_mask_valid_screenshot_dib() {
        use clipboard_win::formats::{CF_DIB, CF_DIBV5};
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]); // BGR + row padding
        let mut attempted = Vec::new();
        let captured = read_dib_formats(|format| {
            attempted.push(format);
            Some(if format == CF_DIBV5 {
                vec![0; 4]
            } else {
                dib.clone()
            })
        })
        .unwrap();
        assert_eq!(attempted, [CF_DIBV5, CF_DIB]);
        assert_eq!(captured.dimensions, (2, 1));
        let pixels = image::load_from_memory(&captured).unwrap().to_rgba8();
        assert_eq!(pixels.into_raw(), [255, 0, 0, 255, 0, 255, 0, 255]);
        assert!(read_dib_formats(|_| Some(vec![0; 4])).is_none());
    }
    #[test]
    fn png_bytes_and_hash_are_unchanged_and_clones_share_storage() {
        let image = RustImageData::from_dynamic_image(image::DynamicImage::new_rgba8(32, 17));
        let old = image.to_png().unwrap().get_bytes().to_vec();
        let captured = CapturedImage::encode(&image).unwrap();
        assert_eq!(&*captured, old);
        assert_eq!(captured.dimensions, (32, 17));
        assert_eq!(captured.as_ptr(), captured.clone().as_ptr());
        assert_eq!(blake3::hash(&old), blake3::hash(&captured));
    }
}
