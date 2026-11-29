//! Screenshot image validation shared by graphical and terminal clients. PNG/JPEG only;
//! byte-size, dimension, and allocation caps are enforced before and during
//! a full decode. Returns the validated *original* bytes (never a
//! re-encoded thumbnail) so a GUI can render the real image.

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value;
use std::io::Cursor;

/// Decoded image byte cap (8 MiB).
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Base64 inflates ~4/3; bound the encoded text before decoding.
pub const MAX_BASE64_LEN: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;
/// Largest accepted width/height.
pub const MAX_DIMENSION: u32 = 4096;
/// Total decoder allocation cap.
pub const MAX_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

/// The only image formats the preview pipeline accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageMime {
    Png,
    Jpeg,
}

impl ImageMime {
    /// Canonical MIME string sent to frontends and stored on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

/// Validation failures are reported without echoing payloads; callers map
/// them to their own user-facing messages.
#[derive(Debug)]
pub enum ImageError {
    /// MIME type is not PNG or JPEG.
    UnsupportedMime,
    /// Empty payload, encoded text over `MAX_BASE64_LEN`, or decoded bytes over `MAX_IMAGE_BYTES`.
    TooLarge,
    /// Payload is not valid standard base64.
    InvalidBase64,
    /// Bytes are not a decodable PNG/JPEG or violate dimension/allocation caps.
    DecodeFailed,
    /// The MCP tool-result envelope is malformed (isError, missing/duplicate image, missing fields).
    InvalidEnvelope,
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnsupportedMime => "unsupported image MIME",
            Self::TooLarge => "image exceeds size limit",
            Self::InvalidBase64 => "invalid image base64",
            Self::DecodeFailed => "cannot decode image",
            Self::InvalidEnvelope => "invalid MCP image envelope",
        })
    }
}
impl std::error::Error for ImageError {}

/// An image that survived every cap and a full decode; `bytes` are the
/// caller's original encoded PNG/JPEG, untouched.
#[derive(Clone, Debug)]
pub struct ValidatedImage {
    pub mime: ImageMime,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl ValidatedImage {
    /// Canonical base64 of the validated original bytes.
    pub fn to_base64(&self) -> String {
        STANDARD.encode(&self.bytes)
    }
}

/// A validated MCP screenshot with pixels retained for direct rendering —
/// the decode happens exactly once, inside `decode_mcp_image_pixels`.
#[derive(Debug)]
pub struct DecodedImage {
    pub mime: ImageMime,
    pub width: u32,
    pub height: u32,
    pub pixels: ::image::DynamicImage,
}

fn mime_kind(mime: &str) -> Result<ImageMime, ImageError> {
    match mime {
        "image/png" => Ok(ImageMime::Png),
        "image/jpeg" => Ok(ImageMime::Jpeg),
        _ => Err(ImageError::UnsupportedMime),
    }
}

fn format_for(mime: ImageMime) -> ::image::ImageFormat {
    match mime {
        ImageMime::Png => ::image::ImageFormat::Png,
        ImageMime::Jpeg => ::image::ImageFormat::Jpeg,
    }
}

/// Decode with the byte, dimension, and allocation caps. The size cap
/// applies before decode; dimension and allocation limits apply during it.
fn decode_limited(mime: ImageMime, bytes: &[u8]) -> Result<::image::DynamicImage, ImageError> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge);
    }
    let mut reader = ::image::ImageReader::with_format(Cursor::new(bytes), format_for(mime));
    let mut limits = ::image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_ALLOC_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|_| ImageError::DecodeFailed)?;
    if decoded.width() == 0 || decoded.height() == 0 {
        return Err(ImageError::DecodeFailed);
    }
    Ok(decoded)
}

fn validated_from(kind: ImageMime, bytes: &[u8]) -> Result<ValidatedImage, ImageError> {
    let decoded = decode_limited(kind, bytes)?;
    Ok(ValidatedImage {
        mime: kind,
        bytes: bytes.to_vec(),
        width: decoded.width(),
        height: decoded.height(),
    })
}

/// Validate raw PNG/JPEG bytes against the declared MIME type.
pub fn validate_bytes(mime: &str, bytes: &[u8]) -> Result<ValidatedImage, ImageError> {
    let kind = mime_kind(mime)?;
    validated_from(kind, bytes)
}

/// Validate a base64-encoded PNG/JPEG. The encoded-length bound is checked
/// before any decoding work.
pub fn validate_base64(mime: &str, encoded: &str) -> Result<ValidatedImage, ImageError> {
    let kind = mime_kind(mime)?;
    if encoded.len() > MAX_BASE64_LEN {
        return Err(ImageError::TooLarge);
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| ImageError::InvalidBase64)?;
    validated_from(kind, &bytes)
}

/// Envelope extraction for MCP `call` tool results: `result` must be the
/// tool result itself (the transport already unwraps the JSON-RPC `result`
/// envelope), rejects tool errors, and requires exactly one
/// `type: "image"` entry in its own `content[]`. A nested `result` field is
/// never consulted, so a payload cannot smuggle images past the count check.
/// Returns the MIME kind and the raw base64 payload.
fn decode_mcp_envelope(result: &Value) -> Result<(ImageMime, &str), ImageError> {
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(ImageError::InvalidEnvelope);
    }
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .ok_or(ImageError::InvalidEnvelope)?;
    let images: Vec<_> = content
        .iter()
        .filter(|c| c.get("type").and_then(Value::as_str) == Some("image"))
        .collect();
    if images.len() != 1 {
        return Err(ImageError::InvalidEnvelope);
    }
    let image = images[0];
    let mime = image
        .get("mimeType")
        .and_then(Value::as_str)
        .ok_or(ImageError::InvalidEnvelope)?;
    let kind = mime_kind(mime)?;
    let encoded = image
        .get("data")
        .and_then(Value::as_str)
        .ok_or(ImageError::InvalidEnvelope)?;
    Ok((kind, encoded))
}

fn decode_payload(encoded: &str) -> Result<Vec<u8>, ImageError> {
    if encoded.len() > MAX_BASE64_LEN {
        return Err(ImageError::TooLarge);
    }
    STANDARD
        .decode(encoded)
        .map_err(|_| ImageError::InvalidBase64)
}

/// Extract and validate the single image inside an MCP `call` tool result,
/// returning the original encoded bytes for an `<img>`-style frontend.
pub fn decode_mcp_image(result: &Value) -> Result<ValidatedImage, ImageError> {
    let (kind, encoded) = decode_mcp_envelope(result)?;
    let bytes = decode_payload(encoded)?;
    validated_from(kind, &bytes)
}

/// Same envelope as [`decode_mcp_image`] but keeps the decoded pixels so a
/// terminal client can render without a second decode pass.
pub fn decode_mcp_image_pixels(result: &Value) -> Result<DecodedImage, ImageError> {
    let (kind, encoded) = decode_mcp_envelope(result)?;
    let bytes = decode_payload(encoded)?;
    let pixels = decode_limited(kind, &bytes)?;
    Ok(DecodedImage {
        mime: kind,
        width: pixels.width(),
        height: pixels.height(),
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        ::image::RgbImage::new(width, height)
            .write_to(&mut bytes, ::image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn envelope(data: &str) -> Value {
        serde_json::json!({"content":[{"type":"image","mimeType":"image/png","data":data}]})
    }

    #[test]
    fn valid_png_and_jpeg_return_original_bytes() {
        let bytes = png(2, 2);
        let image = validate_bytes("image/png", &bytes).unwrap();
        assert_eq!(image.mime, ImageMime::Png);
        assert_eq!(image.bytes, bytes, "validated bytes must be the original");
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.to_base64(), STANDARD.encode(&bytes));
        let mut jpeg = Cursor::new(Vec::new());
        ::image::RgbImage::new(3, 1)
            .write_to(&mut jpeg, ::image::ImageFormat::Jpeg)
            .unwrap();
        assert!(validate_bytes("image/jpeg", &jpeg.into_inner()).is_ok());
        assert!(matches!(
            validate_bytes("image/jpeg", &bytes),
            Err(ImageError::DecodeFailed)
        ));
    }

    #[test]
    fn rejects_mime_empty_oversized_dim_and_corruption() {
        assert!(matches!(
            validate_bytes("image/gif", &png(1, 1)),
            Err(ImageError::UnsupportedMime)
        ));
        assert!(matches!(
            validate_bytes("image/webp", &png(1, 1)),
            Err(ImageError::UnsupportedMime)
        ));
        assert!(matches!(
            validate_bytes("image/png", &[]),
            Err(ImageError::TooLarge)
        ));
        assert!(matches!(
            validate_bytes("image/png", b"not an image"),
            Err(ImageError::DecodeFailed)
        ));
        assert!(validate_bytes("image/png", &png(MAX_DIMENSION + 1, 1)).is_err());
        assert!(validate_bytes("image/png", &png(1, MAX_DIMENSION + 1)).is_err());
        let mut oversized = png(1, 1);
        oversized.resize(MAX_IMAGE_BYTES + 1, 0);
        assert!(matches!(
            validate_bytes("image/png", &oversized),
            Err(ImageError::TooLarge)
        ));
    }

    #[test]
    fn base64_bound_is_checked_before_decode() {
        let encoded = STANDARD.encode(png(2, 2));
        assert_eq!(validate_base64("image/png", &encoded).unwrap().width, 2);
        assert!(matches!(
            validate_base64("image/png", "!!!"),
            Err(ImageError::InvalidBase64)
        ));
        let huge = STANDARD.encode(vec![0u8; MAX_IMAGE_BYTES + 3]);
        assert!(huge.len() > MAX_BASE64_LEN);
        assert!(matches!(
            validate_base64("image/png", &huge),
            Err(ImageError::TooLarge)
        ));
    }

    #[test]
    fn mcp_envelope_requires_exactly_one_image() {
        let encoded = STANDARD.encode(png(2, 2));
        let ok = envelope(&encoded);
        assert_eq!(decode_mcp_image(&ok).unwrap().mime, ImageMime::Png);
        let pixels = decode_mcp_image_pixels(&ok).unwrap();
        assert_eq!((pixels.width, pixels.height), (2, 2));
        assert_eq!(pixels.pixels.width(), 2);

        let two_images = serde_json::json!({"content":[
            {"type":"image","mimeType":"image/png","data":encoded},
            {"type":"image","mimeType":"image/png","data":encoded},
        ]});
        assert!(matches!(
            decode_mcp_image(&two_images),
            Err(ImageError::InvalidEnvelope)
        ));
        assert!(matches!(
            decode_mcp_image_pixels(&two_images),
            Err(ImageError::InvalidEnvelope)
        ));

        for bad in [
            serde_json::json!({"isError": true, "content": [{"type":"image","mimeType":"image/png","data":encoded}]}),
            serde_json::json!({"content": []}),
            serde_json::json!({"content": [{"type": "text", "text": "hi"}]}),
            serde_json::json!({"content": [{"type": "image", "mimeType": "image/gif", "data": encoded}]}),
            serde_json::json!({"content": [{"type": "image", "mimeType": "image/png", "data": "invalid"}]}),
            serde_json::json!({"content": [{"type": "image", "mimeType": "image/png"}]}),
            serde_json::json!({}),
        ] {
            assert!(decode_mcp_image(&bad).is_err(), "must reject {bad}");
            assert!(decode_mcp_image_pixels(&bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn mcp_envelope_rejects_result_wrapper_and_nested_result_fields() {
        let encoded = STANDARD.encode(png(1, 1));
        // A bare `{result: {...}}` JSON-RPC envelope is not a tool result:
        // the transport unwraps it before calling, so there is no `content`
        // at this level.
        let wrapped = serde_json::json!({"result": envelope(&encoded)});
        assert!(matches!(
            decode_mcp_image(&wrapped),
            Err(ImageError::InvalidEnvelope)
        ));
        // A nested `result` field inside the tool result must not shadow
        // the result's own `content`: 0 or 2 top-level images still fail
        // even when the nested object carries exactly one.
        for content in [
            serde_json::json!([]),
            serde_json::json!([
                {"type":"image","mimeType":"image/png","data":encoded},
                {"type":"image","mimeType":"image/png","data":encoded},
            ]),
        ] {
            let shadowed = serde_json::json!({
                "content": content,
                "result": envelope(&encoded),
            });
            assert!(matches!(
                decode_mcp_image(&shadowed),
                Err(ImageError::InvalidEnvelope)
            ));
        }
        // The tool result's own single image still decodes when a `result`
        // field is also present.
        let own = serde_json::json!({
            "content": [{"type":"image","mimeType":"image/png","data":encoded}],
            "result": {"ignored": true},
        });
        assert_eq!(decode_mcp_image(&own).unwrap().mime, ImageMime::Png);
    }
}
