use std::sync::Arc;

use anyhow::Result;
use base64::Engine as _;
use gpui::{
    App, AppContext as _, DevicePixels, Image, ImageFormat, ObjectFit, Task, point, px, size,
};
use image::GenericImageView as _;
use image::codecs::png::PngEncoder;
use util::ResultExt as _;

/// Image mentions are always sent to agents as PNG.
pub(crate) const MENTION_IMAGE_FORMAT: ImageFormat = ImageFormat::Png;

/// Anthropic wants uploaded images to be smaller than this in both dimensions.
const ANTHROPIC_SIZE_LIMIT: f32 = 1568.;

/// Per-image limit on the encoded PNG bytes, before base64 encoding.
const DEFAULT_IMAGE_MAX_BYTES: usize = 5 * 1024 * 1024;

/// Conservative cap on how many times we'll attempt to shrink/re-encode an image to fit
/// `DEFAULT_IMAGE_MAX_BYTES`.
const MAX_IMAGE_DOWNSCALE_PASSES: usize = 8;

/// Encodes an image as base64 PNG for an image mention, downscaling it to fit the size limits.
/// Returns `None` for images that can't be decoded or made small enough.
pub(crate) fn encode_mention_image(data: Arc<Image>, cx: &mut App) -> Task<Option<String>> {
    cx.background_spawn(async move {
        let format = match data.format() {
            ImageFormat::Png => image::ImageFormat::Png,
            ImageFormat::Jpeg => image::ImageFormat::Jpeg,
            ImageFormat::Webp => image::ImageFormat::WebP,
            ImageFormat::Gif => image::ImageFormat::Gif,
            ImageFormat::Bmp => image::ImageFormat::Bmp,
            ImageFormat::Tiff => image::ImageFormat::Tiff,
            ImageFormat::Ico => image::ImageFormat::Ico,
            ImageFormat::Pnm => image::ImageFormat::Pnm,
            ImageFormat::Svg => return None,
        };
        let dynamic_image = image::load_from_memory_with_format(data.bytes(), format).log_err()?;
        encode_dynamic_image(dynamic_image).log_err().flatten()
    })
}

fn encode_dynamic_image(dynamic_image: image::DynamicImage) -> Result<Option<String>> {
    let width = dynamic_image.width();
    let height = dynamic_image.height();
    let image_size = size(DevicePixels(width as i32), DevicePixels(height as i32));

    let mut processed_image = if image_size.width.0 > ANTHROPIC_SIZE_LIMIT as i32
        || image_size.height.0 > ANTHROPIC_SIZE_LIMIT as i32
    {
        let new_bounds = ObjectFit::ScaleDown.get_bounds(
            gpui::Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(ANTHROPIC_SIZE_LIMIT), px(ANTHROPIC_SIZE_LIMIT)),
            },
            image_size,
        );
        dynamic_image.resize(
            new_bounds.size.width.into(),
            new_bounds.size.height.into(),
            image::imageops::FilterType::Triangle,
        )
    } else {
        dynamic_image
    };

    // The size cap applies to the PNG bytes, so we shrink until the encoding fits. The PNG
    // size isn't a simple function of the pixel count, hence the repeated passes.
    let mut encoded_png = encode_png_bytes(&processed_image)?;
    for _pass in 0..MAX_IMAGE_DOWNSCALE_PASSES {
        if encoded_png.len() <= DEFAULT_IMAGE_MAX_BYTES {
            break;
        }

        let (width, height) = processed_image.dimensions();
        if width <= 1 || height <= 1 {
            break;
        }

        // Shrink by ~15% each pass (0.85). This is a compromise between speed and
        // preserving image detail.
        let new_width = ((width as f32) * 0.85).round().max(1.0) as u32;
        let new_height = ((height as f32) * 0.85).round().max(1.0) as u32;

        processed_image =
            processed_image.resize(new_width, new_height, image::imageops::FilterType::Triangle);
        encoded_png = encode_png_bytes(&processed_image)?;
    }

    if encoded_png.len() > DEFAULT_IMAGE_MAX_BYTES {
        return Ok(None);
    }

    Ok(Some(
        base64::engine::general_purpose::STANDARD.encode(encoded_png),
    ))
}

fn encode_png_bytes(image: &image::DynamicImage) -> Result<Vec<u8>> {
    let mut png = Vec::new();
    image.write_with_encoder(PngEncoder::new(&mut png))?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::io::Cursor;

    fn base64_to_png_bytes(base64: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(base64)
            .expect("valid base64")
    }

    fn png_dimensions(png_bytes: &[u8]) -> (u32, u32) {
        let image = image::load_from_memory(png_bytes).expect("valid png");
        (image.width(), image.height())
    }

    fn make_noisy_png_bytes(width: u32, height: u32) -> Vec<u8> {
        use image::{ImageBuffer, Rgba};
        use std::hash::{Hash, Hasher};

        let image = ImageBuffer::from_fn(width, height, |x, y| {
            let mut hasher = std::hash::DefaultHasher::new();
            (x, y, width, height).hash(&mut hasher);
            let hash = hasher.finish();
            Rgba([hash as u8, (hash >> 8) as u8, (hash >> 16) as u8, 255])
        });

        let mut buffer = Cursor::new(Vec::new());
        image
            .write_with_encoder(PngEncoder::new(&mut buffer))
            .expect("encode");
        buffer.into_inner()
    }

    #[gpui::test]
    async fn test_mention_image_downscales_to_default_5mb_limit(cx: &mut TestAppContext) {
        let raw_png = make_noisy_png_bytes(4096, 4096);
        assert!(
            raw_png.len() > DEFAULT_IMAGE_MAX_BYTES,
            "Test image should exceed the 5 MB limit (actual: {} bytes)",
            raw_png.len()
        );

        let image = Arc::new(Image::from_bytes(ImageFormat::Png, raw_png));
        let encoded = cx
            .update(|cx| encode_mention_image(image, cx))
            .await
            .expect("encoding should succeed");

        let decoded_png = base64_to_png_bytes(&encoded);
        assert!(
            decoded_png.len() <= DEFAULT_IMAGE_MAX_BYTES,
            "Encoded PNG should be ≤ {} bytes after downscale, but was {} bytes",
            DEFAULT_IMAGE_MAX_BYTES,
            decoded_png.len()
        );
        let (downsized_width, downsized_height) = png_dimensions(&decoded_png);
        assert!(
            downsized_width < 4096 && downsized_height < 4096,
            "Dimensions should have shrunk: got {}×{}",
            downsized_width,
            downsized_height
        );
    }

    #[gpui::test]
    async fn test_mention_image_converts_jpeg_to_png(cx: &mut TestAppContext) {
        use image::ImageEncoder as _;

        let mut jpeg_bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg_bytes)
            .write_image(&[255, 0, 0], 1, 1, image::ExtendedColorType::Rgb8)
            .expect("encode jpeg");

        let image = Arc::new(Image::from_bytes(ImageFormat::Jpeg, jpeg_bytes));
        let encoded = cx
            .update(|cx| encode_mention_image(image, cx))
            .await
            .expect("encoding should succeed");
        let png_bytes = base64_to_png_bytes(&encoded);

        assert_eq!(
            image::guess_format(&png_bytes).expect("guess image format"),
            image::ImageFormat::Png
        );
        assert_eq!(png_dimensions(&png_bytes), (1, 1));
    }
}
