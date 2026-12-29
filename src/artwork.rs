/// prepares album art, in the same way as the BPM Analyser.
///
/// an image becomes an 800x800 JPEG at quality 85. images that are not square are cropped
/// around the centre, not stretched. smaller images are enlarged.
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader, RgbaImage};

use std::error::Error;
use std::io::{BufRead, Cursor, Seek};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub const ARTWORK_SIZE: u32 = 800;
pub const JPEG_QUALITY: u8 = 85;

// large enough to stay sharp on a high resolution screen
const THUMBNAIL_SIZE: u32 = 256;

/// Turns an image into the JPEG that is stored in each track.
pub fn prepare(bytes: &[u8]) -> Result<Vec<u8>> {
    let (image, colour_profile) = decode(ImageReader::new(Cursor::new(bytes)))?;

    let side = image.width().min(image.height());
    let left = (image.width() - side) / 2;
    let top = (image.height() - side) / 2;

    // crop first, because enlarging a long thin image could use up the memory
    let square = flatten(image.crop_imm(left, top, side, side));
    let resized = square
        .resize_exact(ARTWORK_SIZE, ARTWORK_SIZE, FilterType::Lanczos3)
        .into_rgb8();

    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY);
    if let Some(profile) = colour_profile {
        encoder.set_icc_profile(profile)?;
    }
    encoder.encode_image(&resized)?;

    Ok(jpeg)
}

/// Makes a small preview that keeps the proportions of the image.
pub fn thumbnail(bytes: &[u8]) -> Result<RgbaImage> {
    let (image, _) = decode(ImageReader::new(Cursor::new(bytes)))?;

    Ok(image.thumbnail(THUMBNAIL_SIZE, THUMBNAIL_SIZE).into_rgba8())
}

// returns the image the right way up, and its colour profile if the JPEG can use it
fn decode<R: BufRead + Seek>(reader: ImageReader<R>) -> Result<(DynamicImage, Option<Vec<u8>>)> {
    // go by the content, because the file name can be wrong
    let mut decoder = reader.with_guessed_format()?.into_decoder()?;

    // damaged extra data should not stop the image from being used
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let colour_profile = decoder
        .icc_profile()
        .unwrap_or_default()
        .filter(|profile| profile.get(16..20) == Some(b"RGB ".as_slice()));

    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);

    Ok((image, colour_profile))
}

// JPEG has no transparency, so put transparent images on white
fn flatten(image: DynamicImage) -> DynamicImage {
    if !image.color().has_alpha() {
        return image;
    }

    let mut image = image.into_rgba8();
    for pixel in image.pixels_mut() {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel.0[..3] {
            *channel = ((u32::from(*channel) * alpha + 255 * (255 - alpha)) / 255) as u8;
        }
        pixel[3] = 255;
    }

    image.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgb, RgbImage, Rgba};

    fn prepared(image: impl Into<DynamicImage>) -> image::RgbImage {
        let mut png = Cursor::new(Vec::new());
        image.into().write_to(&mut png, ImageFormat::Png).unwrap();
        let jpeg = prepare(png.get_ref()).unwrap();

        assert_eq!(image::guess_format(&jpeg).unwrap(), ImageFormat::Jpeg);
        let image = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        assert_eq!(image.dimensions(), (800, 800));
        image
    }

    fn assert_near(pixel: &Rgb<u8>, expected: [u8; 3]) {
        for (actual, expected) in pixel.0.iter().zip(expected) {
            assert!(actual.abs_diff(expected) < 12, "{pixel:?} is not {expected:?}");
        }
    }

    #[test]
    fn a_wide_image_is_cropped_around_the_centre() {
        let image = prepared(RgbImage::from_fn(900, 300, |x, _| match x {
            0..300 => Rgb([255, 0, 0]),
            300..600 => Rgb([0, 255, 0]),
            _ => Rgb([0, 0, 255]),
        }));

        for x in [5, 400, 795] {
            assert_near(image.get_pixel(x, 400), [0, 255, 0]);
        }
    }

    #[test]
    fn transparent_areas_become_white() {
        let image = prepared(RgbaImage::from_pixel(50, 50, Rgba([10, 200, 10, 0])));
        assert_near(image.get_pixel(400, 400), [255, 255, 255]);
    }

    #[test]
    fn a_file_that_is_not_an_image_is_refused() {
        assert!(prepare(b"not an image").is_err());
    }
}
