//! Pictures: decoding, and drawing any part of one at any size.
use fast_image_resize::{self as fir, images::Image as FirImage, images::ImageRef};
use image::{AnimationDecoder, ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use resvg::{tiny_skia, usvg};
use std::io::{BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub enum Picture {
    Pixels(RgbaImage),
    /// Drawn afresh at every size, so always sharp.
    Drawing(Box<usvg::Tree>),
}

pub enum Loaded {
    Picture(Picture),
    /// Plays by itself; see `frames`.
    Animation(Animation),
    /// Not a format known here.
    Unknown,
}

pub struct Animation {
    path: PathBuf,
    format: ImageFormat,
    pub size: (u32, u32),
}

const MAX_PIXELS: u64 = 1 << 28;

pub fn load(path: &Path) -> Result<Loaded, String> {
    let e = |e: &dyn std::fmt::Display| format!("{}: {e}", crate::clean(&path.to_string_lossy()));
    let mut head = vec![];
    std::fs::File::open(path).and_then(|f| f.take(4096).read_to_end(&mut head)).map_err(|x| e(&x))?;
    let svg = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("svg") || x.eq_ignore_ascii_case("svgz"));
    if svg || head.windows(4).any(|w| w == b"<svg") && head.trim_ascii_start().starts_with(b"<") {
        let data = std::fs::read(path).map_err(|x| e(&x))?;
        return drawing(&data).map(Loaded::Picture).map_err(|x| e(&x));
    }
    let reader = ImageReader::open(path).and_then(|r| r.with_guessed_format()).map_err(|x| e(&x))?;
    let Some(format) = image::guess_format(&head).ok().or(reader.format()) else { return Ok(Loaded::Unknown) };
    if !format.reading_enabled() {
        return Ok(Loaded::Unknown);
    }
    let animation = Animation { path: path.into(), format, size: (0, 0) };
    if matches!(format, ImageFormat::Gif | ImageFormat::WebP | ImageFormat::Png)
        && let Ok(mut frames) = animation.frames()
        && let (Some(Ok(first)), Some(Ok(_))) = (frames.next(), frames.next())
    {
        return Ok(Loaded::Animation(Animation { size: first.0.dimensions(), ..animation }));
    }
    let mut decoder = reader.into_decoder().map_err(|x| e(&x))?;
    let (w, h) = decoder.dimensions();
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err(e(&"too large"));
    }
    let turned = decoder.orientation().ok(); // how the camera was held
    let mut i = image::DynamicImage::from_decoder(decoder).map_err(|x| e(&x))?;
    if let Some(o) = turned {
        i.apply_orientation(o);
    }
    Ok(Loaded::Picture(Picture::Pixels(i.into_rgba8())))
}

fn drawing(data: &[u8]) -> Result<Picture, String> {
    // Looks for fonts, which takes a while, only once there is text.
    let fonts = usvg::FontdbResolver::system();
    let mut r = usvg::Resolvers { font: &fonts, ..Default::default() };
    // A drawing has no business reading other files.
    r.image_href.resolve_string = Box::new(|_, _, _| None);
    usvg::Tree::from_data(data, &usvg::Options::default(), &r).map(|t| Picture::Drawing(Box::new(t))).map_err(|e| e.to_string())
}

impl Animation {
    /// The frames from the start, each with how long it stays.
    pub fn frames(&self) -> Result<Box<dyn Iterator<Item = Result<(RgbaImage, Duration), String>>>, String> {
        let s = |e: image::ImageError| e.to_string();
        let f = BufReader::new(std::fs::File::open(&self.path).map_err(|e| e.to_string())?);
        let frames = match self.format {
            ImageFormat::Gif => image::codecs::gif::GifDecoder::new(f).map_err(s)?.into_frames(),
            ImageFormat::WebP => {
                let d = image::codecs::webp::WebPDecoder::new(f).map_err(s)?;
                if !d.has_animation() {
                    return Err("one picture".into());
                }
                d.into_frames()
            }
            _ => {
                let d = image::codecs::png::PngDecoder::new(f).map_err(s)?;
                if !d.is_apng().map_err(s)? {
                    return Err("one picture".into());
                }
                d.apng().map_err(s)?.into_frames()
            }
        };
        Ok(Box::new(frames.map(|f| {
            let f = f.map_err(|e| e.to_string())?;
            let stay = Duration::from(f.delay());
            // As browsers do: next to nothing means the author did not say.
            let stay = if stay < Duration::from_millis(11) { Duration::from_millis(100) } else { stay };
            Ok((f.into_buffer(), stay))
        })))
    }
}

impl Picture {
    pub fn size(&self) -> (f64, f64) {
        match self {
            Picture::Pixels(i) => (i.width() as f64, i.height() as f64),
            Picture::Drawing(t) => (t.size().width() as f64, t.size().height() as f64),
        }
    }

    /// Scale at which all of it fits. Only drawings are enlarged for that.
    pub fn fit(&self, area: (f64, f64)) -> f64 {
        let fit = fit(self.size(), area);
        if matches!(self, Picture::Pixels(_)) { fit.min(1.0) } else { fit }
    }

    /// RGBA of the part `[x, y, w, h]`, `out` pixels large.
    pub fn render(&self, part: [f64; 4], out: (u32, u32)) -> Result<Vec<u8>, String> {
        let [x, y, w, h] = part;
        match self {
            Picture::Pixels(i) => {
                if (x, y) == (0.0, 0.0) && out == i.dimensions() && (w, h) == self.size() {
                    return Ok(i.as_raw().clone());
                }
                let src = ImageRef::new(i.width(), i.height(), i.as_raw(), fir::PixelType::U8x4).map_err(|e| e.to_string())?;
                let mut dst = FirImage::new(out.0, out.1, fir::PixelType::U8x4);
                let enlarged = out.0 as f64 > w * 3.0;
                // Far in, show the pixels as they are.
                let how = if enlarged { fir::ResizeAlg::Nearest } else { fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3) };
                let o = fir::ResizeOptions::new().crop(x, y, w, h).resize_alg(how);
                fir::Resizer::new().resize(&src, &mut dst, &o).map_err(|e| e.to_string())?;
                Ok(dst.into_vec())
            }
            Picture::Drawing(t) => {
                let mut p = tiny_skia::Pixmap::new(out.0, out.1).ok_or("too large")?;
                let (sx, sy) = (out.0 as f64 / w, out.1 as f64 / h);
                let at = tiny_skia::Transform::from_row(sx as f32, 0.0, 0.0, sy as f32, (-x * sx) as f32, (-y * sy) as f32);
                resvg::render(t, at, &mut p.as_mut());
                Ok(p.take_demultiplied())
            }
        }
    }
}

/// Largest scale at which `size` fits in `area`.
pub fn fit(size: (f64, f64), area: (f64, f64)) -> f64 {
    (area.0 / size.0).min(area.1 / size.1)
}

pub fn scaled(size: (f64, f64), scale: f64) -> (u32, u32) {
    (((size.0 * scale).round() as u32).max(1), ((size.1 * scale).round() as u32).max(1))
}

/// Decode a PNG and such from memory; for one picture made by ffmpeg.
pub fn from_png(data: &[u8]) -> Result<Picture, String> {
    let i = image::load(Cursor::new(data), ImageFormat::Png).map_err(|e| e.to_string())?;
    Ok(Picture::Pixels(i.into_rgba8()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawings_keep_colour_shape_and_transparency() {
        let p = drawing(br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 10"><rect width="10" height="10" fill="#f00"/><rect x="10" width="10" height="10" fill="#0f0" fill-opacity=".5"/></svg>"##).unwrap();
        assert_eq!(p.size(), (20.0, 10.0));
        assert_eq!(p.fit((200.0, 200.0)), 10.0);
        let b = p.render([0.0, 0.0, 20.0, 10.0], (200, 100)).unwrap();
        assert_eq!(b[..4], [255, 0, 0, 255]);
        assert_eq!(b[199 * 4..200 * 4], [0, 255, 0, 128]);
        // zoomed in on the right half
        assert_eq!(p.render([10.0, 0.0, 10.0, 10.0], (50, 50)).unwrap()[..4], [0, 255, 0, 128]);
    }

    #[test]
    fn pixels_crop_and_scale() {
        let i = RgbaImage::from_fn(40, 20, |x, _| image::Rgba(if x < 20 { [9, 9, 9, 255] } else { [200, 100, 50, 255] }));
        let p = Picture::Pixels(i);
        assert_eq!(p.fit((400.0, 400.0)), 1.0); // photos are not blown up
        assert_eq!(p.fit((20.0, 400.0)), 0.5);
        let b = p.render([20.0, 0.0, 20.0, 20.0], (10, 10)).unwrap();
        assert!(b.chunks(4).skip(3).step_by(10).all(|c| c == [200, 100, 50, 255]));
        assert_eq!(scaled((40.0, 20.0), 0.001), (1, 1));
    }
}
