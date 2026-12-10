//! Project cover images.
//!
//! A cover is stored as a small JPEG `data:` URL. Adding one fits the image inside the
//! project card (800×200, the card at 2×) without upscaling, so a portrait stays a portrait
//! and the file stays small enough to load beside the page instead of inside it.
//! `GET /projects` does not send the bytes; `GET /projects/{id}/cover` does.

use std::io::Cursor;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, Limits, RgbImage,
};
use sha2::{Digest, Sha256};

use pdm_core::PdmError;

use crate::error::AppError;

/// Card frame at 2×. Project cards are about 400×100 CSS pixels.
pub(crate) const COVER_MAX_W: u32 = 800;
pub(crate) const COVER_MAX_H: u32 = 200;

/// Longest `data:` URL we store. Above this, the next read fits the image and saves it back.
pub(crate) const MAX_STORED_URL: usize = 80_000;

/// Largest upload we will decode. A fitted cover is far smaller; this only bounds the request.
const MAX_INPUT_CHARS: usize = 6_000_000;

/// Longest side we will decode. Past this the upload is refused before it is expanded.
const MAX_SOURCE_EDGE: u32 = 8_192;

const MAX_SOURCE_ALLOC: u64 = 80 * 1024 * 1024;

const DATA_PREFIX: &str = "data:image/jpeg;base64,";

fn bad(msg: &str) -> PdmError {
    PdmError::BadRequest(msg.to_string())
}

/// Width and height that fit inside the card frame. Never scales up.
pub(crate) fn cover_fit_size(width: u32, height: u32) -> (u32, u32) {
    let width = width.max(1);
    let height = height.max(1);
    let scale = (COVER_MAX_W as f64 / width as f64)
        .min(COVER_MAX_H as f64 / height as f64)
        .min(1.0);
    let w = ((width as f64) * scale).round().max(1.0) as u32;
    let h = ((height as f64) * scale).round().max(1.0) as u32;
    (w.min(COVER_MAX_W), h.min(COVER_MAX_H))
}

/// A stored cover that is not yet a small JPEG should be fitted on the next read.
pub(crate) fn should_refit(data_url: &str) -> bool {
    data_url.len() > MAX_STORED_URL || !data_url.starts_with("data:image/jpeg;")
}

/// Fit `data_url` (a `data:image/...;base64,...` payload) to the card and return a JPEG `data:` URL.
pub(crate) fn fit_project_image(data_url: &str) -> Result<String, PdmError> {
    if data_url.len() > MAX_INPUT_CHARS {
        return Err(bad("that image is too large to resize"));
    }
    let bytes = decode_payload(data_url)?;
    let img = decode_image(&bytes)?;
    let (width, height) = cover_fit_size(img.width(), img.height());
    let img = if width < img.width() || height < img.height() {
        img.resize(width, height, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgb = on_white(&img);
    for quality in [75_u8, 60, 45, 30] {
        let jpeg = encode_jpeg(&rgb, quality)?;
        if stored_len(jpeg.len()) <= MAX_STORED_URL {
            return Ok(data_url_from(&jpeg));
        }
    }
    let shrunk = DynamicImage::ImageRgb8(rgb).resize(
        (width * 3 / 5).max(1),
        (height * 3 / 5).max(1),
        image::imageops::FilterType::Triangle,
    );
    let jpeg = encode_jpeg(&shrunk.to_rgb8(), 40)?;
    if stored_len(jpeg.len()) <= MAX_STORED_URL {
        return Ok(data_url_from(&jpeg));
    }
    Err(bad("image is too large"))
}

/// Bytes and media type of a cover we are willing to send to the browser.
pub(crate) fn decode_stored_cover(data_url: &str) -> Result<(&'static str, Vec<u8>), PdmError> {
    let (mime, payload) = split_data_url(data_url)?;
    let mime = match mime.as_str() {
        "image/jpeg" => "image/jpeg",
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        "image/gif" => "image/gif",
        _ => return Err(bad("use a PNG, JPEG, WebP or GIF")),
    };
    let bytes = b64_decode(&payload)?;
    if bytes.is_empty() {
        return Err(bad("could not read that image"));
    }
    Ok((mime, bytes))
}

fn stored_len(jpeg_len: usize) -> usize {
    DATA_PREFIX.len() + jpeg_len.div_ceil(3) * 4
}

fn data_url_from(jpeg: &[u8]) -> String {
    let mut url = String::with_capacity(stored_len(jpeg.len()));
    url.push_str(DATA_PREFIX);
    url.push_str(&STANDARD.encode(jpeg));
    url
}

fn split_data_url(url: &str) -> Result<(String, String), PdmError> {
    let rest = url
        .strip_prefix("data:")
        .ok_or_else(|| bad("image_data must be a data:image URL"))?;
    let (meta, payload) = rest
        .split_once(',')
        .ok_or_else(|| bad("image data is missing its payload"))?;
    if !meta.to_ascii_lowercase().contains(";base64") {
        return Err(bad("image data must be base64"));
    }
    let mime = meta
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !mime.starts_with("image/") || mime == "image/svg+xml" {
        return Err(bad("use a PNG, JPEG, WebP or GIF"));
    }
    let payload: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    Ok((mime, payload))
}

fn decode_payload(url: &str) -> Result<Vec<u8>, PdmError> {
    let (_mime, payload) = split_data_url(url)?;
    let bytes = b64_decode(&payload)?;
    if bytes.is_empty() {
        return Err(bad("could not read that image"));
    }
    Ok(bytes)
}

fn b64_decode(payload: &str) -> Result<Vec<u8>, PdmError> {
    if let Ok(bytes) = STANDARD.decode(payload.as_bytes()) {
        return Ok(bytes);
    }
    let mut padded = payload.to_string();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    STANDARD
        .decode(padded.as_bytes())
        .map_err(|_| bad("image data is not valid base64"))
}

fn decode_image(bytes: &[u8]) -> Result<DynamicImage, PdmError> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_EDGE);
    limits.max_image_height = Some(MAX_SOURCE_EDGE);
    limits.max_alloc = Some(MAX_SOURCE_ALLOC);
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| bad("could not read that image"))?;
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| bad("could not read that image"))?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img =
        DynamicImage::from_decoder(decoder).map_err(|_| bad("could not read that image"))?;
    if orientation != image::metadata::Orientation::NoTransforms {
        img.apply_orientation(orientation);
    }
    if img.width() == 0 || img.height() == 0 {
        return Err(bad("could not read that image"));
    }
    Ok(img)
}

/// JPEG has no alpha. Transparent pixels are painted white so a logo does not turn black.
fn on_white(img: &DynamicImage) -> RgbImage {
    let rgba = img.to_rgba8();
    let mut out = RgbImage::new(rgba.width(), rgba.height());
    for (dest, src) in out.pixels_mut().zip(rgba.pixels()) {
        let alpha = u32::from(src[3]);
        let mix = |channel: u8| -> u8 {
            ((u32::from(channel) * alpha + 255 * (255 - alpha)) / 255) as u8
        };
        *dest = image::Rgb([mix(src[0]), mix(src[1]), mix(src[2])]);
    }
    out
}

fn encode_jpeg(rgb: &RgbImage, quality: u8) -> Result<Vec<u8>, PdmError> {
    let mut buf = Vec::new();
    JpegEncoder::new_with_quality(&mut buf, quality)
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|_| bad("could not encode the cover"))?;
    Ok(buf)
}

fn quoted_etag(bytes: &[u8]) -> String {
    format!("\"{}\"", hex::encode(Sha256::digest(bytes)))
}

fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == etag)
}

fn header_value(v: &str) -> Result<HeaderValue, AppError> {
    HeaderValue::from_str(v).map_err(|e| AppError(PdmError::Internal(format!("header: {e}"))))
}

/// The cover response: image bytes only, never executed, revalidated when the file changes.
pub(crate) fn cover_response(
    request: &HeaderMap,
    mime: &str,
    bytes: Vec<u8>,
) -> Result<Response, AppError> {
    let etag = quoted_etag(&bytes);
    let filename = match mime {
        "image/png" => "cover.png",
        "image/webp" => "cover.webp",
        "image/gif" => "cover.gif",
        _ => "cover.jpg",
    };
    let not_modified = etag_matches(request, &etag);
    let mut response = if not_modified {
        Response::new(Body::empty())
    } else {
        Response::new(Body::from(bytes))
    };
    if not_modified {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
    }
    let headers = response.headers_mut();
    headers.insert(header::ETAG, header_value(&etag)?);
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        header_value(&format!("inline; filename=\"{filename}\""))?,
    );
    if !not_modified {
        headers.insert(header::CONTENT_TYPE, header_value(mime)?);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn png_url(img: &DynamicImage) -> Result<String, PdmError> {
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
            .map_err(|e| PdmError::Internal(e.to_string()))?;
        Ok(format!("data:image/png;base64,{}", STANDARD.encode(buf)))
    }

    fn decode_jpeg(url: &str) -> Result<DynamicImage, PdmError> {
        let (_mime, bytes) = decode_stored_cover(url)?;
        image::load_from_memory(&bytes).map_err(|_| bad("could not read that image"))
    }

    #[test]
    fn sizes_fit_inside_the_card_and_do_not_grow() {
        assert_eq!(cover_fit_size(2000, 100), (800, 40));
        assert_eq!(cover_fit_size(1000, 1000), (200, 200));
        assert_eq!(cover_fit_size(40, 20), (40, 20));
        assert_eq!(cover_fit_size(0, 0), (1, 1));
    }

    #[test]
    fn a_wide_photo_is_fitted_to_the_card() -> Result<(), PdmError> {
        let img =
            DynamicImage::ImageRgb8(RgbImage::from_pixel(2000, 100, image::Rgb([10, 20, 30])));
        let fitted = fit_project_image(&png_url(&img)?)?;
        assert!(fitted.starts_with(DATA_PREFIX));
        assert!(fitted.len() <= MAX_STORED_URL);
        let back = decode_jpeg(&fitted)?;
        assert_eq!((back.width(), back.height()), (800, 40));
        Ok(())
    }

    #[test]
    fn a_small_image_is_not_upscaled() -> Result<(), PdmError> {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(40, 20, image::Rgb([1, 2, 3])));
        let back = decode_jpeg(&fit_project_image(&png_url(&img)?)?)?;
        assert_eq!((back.width(), back.height()), (40, 20));
        Ok(())
    }

    #[test]
    fn transparent_pixels_are_white_not_black() -> Result<(), PdmError> {
        let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([0, 0, 0, 0])));
        let back = decode_jpeg(&fit_project_image(&png_url(&img)?)?)?.to_rgb8();
        let pixel = back.get_pixel(8, 8);
        assert!(pixel[0] > 250 && pixel[1] > 250 && pixel[2] > 250);
        Ok(())
    }

    #[test]
    fn a_noisy_photo_stays_under_the_stored_cap() -> Result<(), PdmError> {
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(1200, 900, |x, y| {
            image::Rgb([
                (x % 256) as u8,
                (y % 256) as u8,
                ((x.wrapping_mul(y)) % 256) as u8,
            ])
        }));
        let fitted = fit_project_image(&png_url(&img)?)?;
        assert!(fitted.len() <= MAX_STORED_URL, "len {}", fitted.len());
        let back = decode_jpeg(&fitted)?;
        assert!(back.width() <= COVER_MAX_W && back.height() <= COVER_MAX_H);
        assert_eq!(back.height(), COVER_MAX_H);
        Ok(())
    }

    #[test]
    fn svg_and_garbage_are_refused() {
        assert!(fit_project_image("data:image/svg+xml;base64,PHN2Zy8+").is_err());
        assert!(fit_project_image("not an image").is_err());
        assert!(fit_project_image("data:image/png,AAAA").is_err());
        let huge = format!("data:image/jpeg;base64,{}", "A".repeat(MAX_INPUT_CHARS));
        assert!(fit_project_image(&huge).is_err());
    }

    #[test]
    fn project_json_names_the_cover_and_omits_the_bytes() -> Result<(), serde_json::Error> {
        let project = pdm_core::Project {
            id: uuid::Uuid::nil(),
            org_id: uuid::Uuid::nil(),
            name: "Frames".into(),
            description: String::new(),
            created_at: chrono::Utc::now(),
            archived_at: None,
            image_data: Some("data:image/jpeg;base64,aaaa".into()),
            has_image: true,
            main_assembly_id: None,
            cover_item_ids: Vec::new(),
        };
        let value = serde_json::to_value(&project)?;
        assert!(value.get("image_data").is_none());
        assert_eq!(value.get("has_image").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            value
                .get("cover_item_ids")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn cover_response_is_an_image_and_honors_the_etag() -> Result<(), AppError> {
        let bytes = vec![1_u8, 2, 3, 4];
        let response = cover_response(&HeaderMap::new(), "image/jpeg", bytes.clone())?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/jpeg")
        );
        assert_eq!(
            response
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, header_value(&etag)?);
        let again = cover_response(&headers, "image/jpeg", bytes)?;
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        Ok(())
    }
}
