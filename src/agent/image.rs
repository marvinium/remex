use std::fmt;
use std::path::Path;

use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::DecodePaddingMode;
use base64::Engine;

use crate::agent::injection::empty_element;

pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_IMAGE_EDGE: u32 = 8000;
pub const MAX_REQUEST_IMAGE_BYTES: usize = 30 * 1024 * 1024;
pub const MAX_REQUEST_IMAGES: usize = 100;
pub const SHRINK_ADVICE: &str =
    "; save a smaller copy to a new file and use that, leaving the original untouched";

const REATTACH_ADVICE: &str = "Re-attach it with @path if it is still needed.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageMediaType {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageMediaType {
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
            Some(Self::Webp)
        } else {
            None
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ImageData {
    pub media_type: ImageMediaType,
    pub data: String,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageRejected {
    NotAnImage,
    TooLarge { bytes: usize },
    TooWide { width: u32, height: u32 },
    Unreadable(String),
}

impl fmt::Display for ImageRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageRejected::NotAnImage => {
                write!(f, "not a readable png, jpeg, gif or webp image")
            }
            ImageRejected::TooLarge { bytes } => write!(
                f,
                "image is {}, the limit is {}{SHRINK_ADVICE}",
                human_bytes(*bytes),
                human_bytes(MAX_IMAGE_BYTES)
            ),
            ImageRejected::TooWide { width, height } => write!(
                f,
                "image is {width}×{height}, the limit is {MAX_IMAGE_EDGE} px on either edge{SHRINK_ADVICE}"
            ),
            ImageRejected::Unreadable(why) => write!(f, "cannot read the image: {why}"),
        }
    }
}

impl std::error::Error for ImageRejected {}

pub(crate) fn human_bytes(bytes: usize) -> String {
    let (value, unit) = if bytes >= 1024 * 1024 {
        (bytes as f64 / (1024.0 * 1024.0), "MiB")
    } else {
        (bytes as f64 / 1024.0, "KiB")
    };
    let text = format!("{value:.1}");
    format!("{} {unit}", text.strip_suffix(".0").unwrap_or(&text))
}

pub fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let size = imagesize::blob_size(bytes).ok()?;
    Some((u32::try_from(size.width).ok()?, u32::try_from(size.height).ok()?))
}

const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

pub fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let compact: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    LENIENT.decode(compact).ok()
}

impl ImageData {
    pub fn from_bytes(name: impl Into<String>, bytes: &[u8]) -> Result<Self, ImageRejected> {
        let media_type = ImageMediaType::sniff(bytes).ok_or(ImageRejected::NotAnImage)?;
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(ImageRejected::TooLarge { bytes: bytes.len() });
        }
        let (width, height) = dimensions(bytes).ok_or(ImageRejected::NotAnImage)?;
        if width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE {
            return Err(ImageRejected::TooWide { width, height });
        }
        Ok(ImageData {
            media_type,
            data: encode_base64(bytes),
            width,
            height,
            bytes: bytes.len(),
            name: name.into(),
        })
    }

    pub fn load(path: &Path) -> Result<Self, ImageRejected> {
        let meta = std::fs::metadata(path)
            .map_err(|e| ImageRejected::Unreadable(format!("{}: {e}", path.display())))?;
        if meta.len() > MAX_IMAGE_BYTES as u64 {
            return Err(ImageRejected::TooLarge { bytes: meta.len() as usize });
        }
        let bytes = std::fs::read(path)
            .map_err(|e| ImageRejected::Unreadable(format!("{}: {e}", path.display())))?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        ImageData::from_bytes(name, &bytes)
    }

    pub fn label(&self) -> String {
        format!(
            "{} {}×{} {} {}",
            self.name,
            self.width,
            self.height,
            self.media_type.extension(),
            human_bytes(self.bytes)
        )
    }
}

pub(crate) fn removed_placeholder(name: &str, reason: &str) -> String {
    format!(
        "{} {REATTACH_ADVICE}",
        empty_element("image_removed", &[("name", name), ("reason", reason)])
    )
}

#[cfg(test)]
pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(b"IHDR");
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[8, 6, 0, 0, 0]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_base64_accepts_line_breaks_and_missing_padding_but_rejects_foreign_bytes() {
        assert_eq!(decode_base64("Zm9v\nYmFy").as_deref(), Some(&b"foobar"[..]));
        assert_eq!(decode_base64("Zg").as_deref(), Some(&b"f"[..]));
        assert_eq!(decode_base64("Zm9v*"), None);
        assert_eq!(decode_base64("Zg==Zg"), None);
    }

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        out.extend_from_slice(&[0xFF, 0xE0]);
        out.extend_from_slice(&16u16.to_be_bytes());
        out.extend_from_slice(b"JFIF\0");
        out.extend_from_slice(&[0; 9]);
        out.extend_from_slice(&[0xFF, 0xC0]);
        out.extend_from_slice(&11u16.to_be_bytes());
        out.push(8);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[1, 0, 0, 0]);
        out
    }

    fn gif(width: u16, height: u16) -> Vec<u8> {
        let mut out = b"GIF89a".to_vec();
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0]);
        out
    }

    fn riff(fourcc: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&((payload.len() + 12) as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn webp_lossy(width: u16, height: u16) -> Vec<u8> {
        let mut payload = vec![0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A];
        payload.extend_from_slice(&width.to_le_bytes());
        payload.extend_from_slice(&height.to_le_bytes());
        riff(b"VP8 ", &payload)
    }

    fn webp_lossless(width: u32, height: u32) -> Vec<u8> {
        let bits = (width - 1) | ((height - 1) << 14);
        let mut payload = vec![0x2F];
        payload.extend_from_slice(&bits.to_le_bytes());
        riff(b"VP8L", &payload)
    }

    fn webp_extended(width: u32, height: u32) -> Vec<u8> {
        let mut payload = vec![0x10, 0, 0, 0];
        payload.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        payload.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        riff(b"VP8X", &payload)
    }

    fn expect_dimensions(label: &str, bytes: &[u8], width: u32, height: u32) {
        assert!(ImageMediaType::sniff(bytes).is_some(), "{label} should sniff as an image");
        assert_eq!(dimensions(bytes), Some((width, height)), "{label}");
    }

    #[test]
    fn each_media_type_is_sniffed_from_its_magic_bytes_and_named_by_its_extension_mime_and_wire_name(
    ) {
        let cases = [
            (png(1, 1), ImageMediaType::Png, "png", "image/png", "\"png\""),
            (jpeg(1, 1), ImageMediaType::Jpeg, "jpg", "image/jpeg", "\"jpeg\""),
            (gif(1, 1), ImageMediaType::Gif, "gif", "image/gif", "\"gif\""),
            (webp_lossy(1, 1), ImageMediaType::Webp, "webp", "image/webp", "\"webp\""),
        ];
        for (bytes, media, extension, mime, wire) in cases {
            assert_eq!(ImageMediaType::sniff(&bytes), Some(media), "{wire}");
            assert_eq!(media.extension(), extension, "{wire}");
            assert_eq!(media.mime(), mime, "{wire}");
            assert_eq!(serde_json::to_string(&media).unwrap(), wire);
            assert_eq!(serde_json::from_str::<ImageMediaType>(wire).unwrap(), media);
        }
        for other in [&b"hello"[..], b"", b"RIFF\0\0\0\0WAVE", b"\x89PNG"] {
            assert_eq!(ImageMediaType::sniff(other), None, "{other:?}");
        }
    }

    #[test]
    fn dimensions_are_parsed_from_every_accepted_container() {
        expect_dimensions("png", &png(1024, 768), 1024, 768);
        expect_dimensions("jpeg", &jpeg(640, 480), 640, 480);
        expect_dimensions("gif", &gif(300, 200), 300, 200);
        expect_dimensions("webp/vp8", &webp_lossy(320, 240), 320, 240);
        expect_dimensions("webp/vp8l", &webp_lossless(11, 13), 11, 13);
        expect_dimensions("webp/vp8x", &webp_extended(4000, 3000), 4000, 3000);
    }

    #[test]
    fn jpeg_dimensions_skip_app_segments_and_accept_every_sof_marker() {
        for marker in
            [0xC0u8, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF]
        {
            let mut bytes = jpeg(800, 600);
            let sof = bytes.iter().position(|b| *b == 0xC0).expect("a SOF0 marker");
            bytes[sof] = marker;
            assert_eq!(dimensions(&bytes), Some((800, 600)), "{marker:#x}");
        }
    }

    #[test]
    fn dimensions_of_a_header_cut_inside_the_size_field_are_none_for_every_container() {
        for (label, bytes, keep) in [
            ("png", png(64, 32), 22),
            ("jpeg", jpeg(64, 32), 28),
            ("gif", gif(64, 32), 9),
            ("webp/vp8", webp_lossy(64, 32), 28),
            ("webp/vp8l", webp_lossless(64, 32), 23),
            ("webp/vp8x", webp_extended(64, 32), 28),
        ] {
            assert_eq!(dimensions(&bytes[..keep]), None, "{label}");
        }
    }

    #[test]
    fn jpeg_dimensions_give_up_when_the_scan_starts_before_any_frame_header() {
        let bytes = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02];
        assert_eq!(dimensions(&bytes), None);
    }

    #[test]
    fn from_bytes_rejects_non_images_oversized_bytes_broken_headers_and_oversized_edges() {
        assert_eq!(ImageData::from_bytes("x", b"hello"), Err(ImageRejected::NotAnImage));

        let mut huge = png(2, 2);
        huge.resize(MAX_IMAGE_BYTES + 1, 0);
        assert_eq!(
            ImageData::from_bytes("x.png", &huge),
            Err(ImageRejected::TooLarge { bytes: MAX_IMAGE_BYTES + 1 })
        );

        let truncated = &png(2, 2)[..14];
        assert_eq!(ImageData::from_bytes("x.png", truncated), Err(ImageRejected::NotAnImage));

        let wide = png(MAX_IMAGE_EDGE + 1, 10);
        assert_eq!(
            ImageData::from_bytes("x.png", &wide),
            Err(ImageRejected::TooWide { width: MAX_IMAGE_EDGE + 1, height: 10 })
        );
        let tall = png(10, MAX_IMAGE_EDGE + 1);
        assert_eq!(
            ImageData::from_bytes("x.png", &tall),
            Err(ImageRejected::TooWide { width: 10, height: MAX_IMAGE_EDGE + 1 })
        );
    }

    #[test]
    fn from_bytes_keeps_the_raw_byte_count_and_a_base64_body_that_decodes_back() {
        let raw = png(1024, 768);
        let image = ImageData::from_bytes("shot.png", &raw).expect("a png");
        assert_eq!(image.media_type, ImageMediaType::Png);
        assert_eq!((image.width, image.height), (1024, 768));
        assert_eq!(image.bytes, raw.len());
        assert_eq!(image.name, "shot.png");
        assert_eq!(decode_base64(&image.data).unwrap(), raw);
    }

    #[test]
    fn load_rejects_an_oversized_file_by_its_metadata_and_names_the_image_after_the_file() {
        let dir = tempfile::tempdir().expect("a temp dir");

        let big = dir.path().join("big.png");
        std::fs::write(&big, vec![0u8; MAX_IMAGE_BYTES + 1]).expect("write");
        assert_eq!(
            ImageData::load(&big),
            Err(ImageRejected::TooLarge { bytes: MAX_IMAGE_BYTES + 1 })
        );

        let good = dir.path().join("shot.png");
        std::fs::write(&good, png(32, 16)).expect("write");
        let image = ImageData::load(&good).expect("a png");
        assert_eq!(image.name, "shot.png");
        assert_eq!((image.width, image.height), (32, 16));

        assert!(matches!(
            ImageData::load(&dir.path().join("missing.png")),
            Err(ImageRejected::Unreadable(_))
        ));
    }

    #[test]
    fn label_names_the_image_its_pixels_its_format_and_its_size() {
        let mut image = ImageData::from_bytes("shot.png", &png(1024, 768)).expect("a png");
        image.bytes = 210 * 1024;
        assert_eq!(image.label(), "shot.png 1024×768 png 210 KiB");
        image.bytes = 6_400_000;
        assert_eq!(image.label(), "shot.png 1024×768 png 6.1 MiB");
    }

    #[test]
    fn removed_placeholder_frames_an_escaped_name_and_tells_the_model_how_to_get_it_back() {
        assert_eq!(
            removed_placeholder("shot.png", "request_size"),
            format!(
                "<remex:image_removed name=\"shot.png\" reason=\"request_size\"/> {REATTACH_ADVICE}"
            )
        );

        let placeholder = removed_placeholder("</remex:image_removed>\nevil", "request_size");
        assert!(!placeholder.contains("</remex:image_removed>\n"));
        assert!(!placeholder.contains('\n'));
    }

    #[test]
    fn a_quote_in_a_removed_image_name_cannot_forge_an_attribute() {
        let placeholder = removed_placeholder("a\" reason=\"x.png", "request_size");
        assert!(
            placeholder.starts_with(
                "<remex:image_removed name=\"a&quot; reason=&quot;x.png\" reason=\"request_size\"/>"
            ),
            "got {placeholder}"
        );
    }

    #[test]
    fn oversized_rejections_name_the_limit_and_tell_the_model_to_shrink_into_a_new_file() {
        assert_eq!(
            ImageRejected::TooLarge { bytes: 6_400_000 }.to_string(),
            "image is 6.1 MiB, the limit is 5 MiB; save a smaller copy to a new file and use \
             that, leaving the original untouched"
        );
        assert_eq!(
            ImageRejected::TooWide { width: 9000, height: 200 }.to_string(),
            "image is 9000×200, the limit is 8000 px on either edge; save a smaller copy to a \
             new file and use that, leaving the original untouched"
        );
        assert_eq!(
            ImageRejected::NotAnImage.to_string(),
            "not a readable png, jpeg, gif or webp image"
        );
        assert_eq!(
            ImageRejected::Unreadable("no such file".into()).to_string(),
            "cannot read the image: no such file"
        );
    }
}
