use std::io::Cursor;

use image::{GrayAlphaImage, ImageBuffer, ImageFormat, LumaA, Rgb, RgbImage, Rgba, RgbaImage};

use super::*;

fn file(image: impl Into<DynamicImage>, format: ImageFormat) -> Vec<u8> {
    let mut bytes = Vec::new();
    image
        .into()
        .write_to(&mut Cursor::new(&mut bytes), format)
        .unwrap();
    bytes
}

fn converted(bytes: &[u8]) -> RgbImage {
    let made = convert(Cursor::new(bytes)).unwrap();
    assert_eq!(image::guess_format(&made).unwrap(), ImageFormat::Jpeg);
    image::load_from_memory(&made).unwrap().into_rgb8()
}

/// JPEG changes a color a little.
fn assert_color(found: &Rgb<u8>, wanted: [u8; 3]) {
    let near = std::iter::zip(found.0, wanted).all(|(a, b)| a.abs_diff(b) < 8);
    assert!(near, "{found:?} is not {wanted:?}");
}

const COLOR: [u8; 3] = [200, 100, 40];

#[test]
fn all_three_formats_are_read_by_content() {
    for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
        let picture = converted(&file(RgbImage::from_pixel(40, 30, Rgb(COLOR)), format));
        assert_eq!(picture.dimensions(), (40, 30), "{format:?}");
        assert_color(picture.get_pixel(20, 15), COLOR);
    }
}

#[test]
fn what_is_see_through_becomes_black() {
    let half = RgbaImage::from_pixel(20, 20, Rgba([200, 100, 40, 128]));
    let gray = GrayAlphaImage::from_pixel(20, 20, LumaA([200, 128]));
    let deep: ImageBuffer<Rgba<u16>, _> =
        ImageBuffer::from_pixel(20, 20, Rgba([200 * 257, 100 * 257, 40 * 257, 128 * 257]));
    let none = RgbaImage::from_pixel(20, 20, Rgba([255, 255, 255, 0]));
    for (image, wanted) in [
        (DynamicImage::from(half), [100, 50, 20]),
        (gray.into(), [100; 3]),
        (deep.into(), [100, 50, 20]),
        (none.into(), [0; 3]),
    ] {
        assert_color(
            converted(&file(image, ImageFormat::Png)).get_pixel(9, 9),
            wanted,
        );
    }
}

#[test]
fn a_large_picture_gets_smaller_and_keeps_its_shape() {
    for ((width, height), wanted) in [
        ((3840, 20), (3840, 20)),
        ((3841, 200), (3840, 200)),
        ((5000, 250), (3840, 192)),
        ((40, 9600), (16, 3840)),
        ((20_000, 1), (3840, 1)),
    ] {
        let image = RgbImage::from_pixel(width, height, Rgb(COLOR));
        let picture = converted(&file(image, ImageFormat::Png));
        assert_eq!(picture.dimensions(), wanted);
        assert_color(picture.get_pixel(0, wanted.1 - 1), COLOR);
    }
}

#[test]
fn what_is_not_an_image_of_these_formats_says_so() {
    for bytes in [&b""[..], b"hello", b"GIF89a\x01\0\x01\0\0\0\0;"] {
        let why = convert(Cursor::new(bytes)).unwrap_err();
        assert!(why.contains("not a JPEG, PNG or WebP"), "{why}");
    }
}

/// In the program itself a panic would end only the process that converts. But
/// an error must come back as one, and no damage may make the test run away.
#[test]
fn damaged_files_give_a_picture_or_an_error() {
    let image = RgbImage::from_fn(48, 48, |x, y| Rgb([x as u8 * 5, y as u8 * 5, 90]));
    // A simple generator, so that every run damages the same bytes.
    let mut state = 1_u32;
    let mut random = move |below: usize| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as usize % below
    };
    let (mut pictures, mut errors) = (0, 0);
    for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
        let good = file(image.clone(), format);
        for _ in 0..100 {
            let mut bad = good.clone();
            // Not the dimensions: a huge one is another test, and slow here.
            for _ in 0..3 {
                let at = good.len() / 3 + random(good.len() - good.len() / 3);
                bad[at] = random(256) as u8;
            }
            bad.truncate(good.len() - random(good.len() / 3));
            match convert(Cursor::new(bad)) {
                Ok(_) => pictures += 1,
                Err(_) => errors += 1,
            }
        }
    }
    assert!(pictures > 0 && errors > 0, "{pictures} and {errors}");
}
