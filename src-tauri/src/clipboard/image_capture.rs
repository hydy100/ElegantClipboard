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

#[cfg(test)]
mod tests {
    use super::*;
    use clipboard_rs::common::RustImageData;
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
