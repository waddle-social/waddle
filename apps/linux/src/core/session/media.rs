//! XEP-0448 encrypted attachments, XEP-0363 slot PUT, hardened `image` decoding
//! (25 MP cap checked before pixel allocation, PNG/JPEG/GIF/WebP only, bounded
//! animated GIF frame budget), GIPHY proxy, XEP-0449 stickers, and link previews.

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::Arc;

use aws_lc_rs::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::digest::{digest, SHA256};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, ImageFormat, ImageReader, Limits};
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::Semaphore;
use url::Url;
use waddle_client_session::Attachment;
use waddle_xmpp_client_ffi::{WaddleLinkPreview, WaddleStickerRef, WaddleUploadHeader};

use crate::core::auth::ServerUrl;
use crate::core::http::{fetch_bytes_limited, validate_transfer_url, HttpError};

pub const MAX_UPLOAD_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_DOWNLOAD_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_IMAGE_PIXELS: u64 = 25_000_000;
const MAX_IMAGE_DIM: u32 = 10_000;
const MAX_GIF_FRAMES: usize = 120;
const MAX_GIF_DECODED_BYTES: usize = 64 * 1024 * 1024;

pub const AES_256_GCM: &str = "urn:xmpp:ciphers:aes-256-gcm-nopadding:0";
pub const AES_128_GCM: &str = "urn:xmpp:ciphers:aes-128-gcm-nopadding:0";
const IV_BYTES: usize = 12;
const SLOT_HEADERS: [&str; 3] = ["authorization", "cookie", "expires"];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AttachmentError {
    #[error("the file is larger than 10 MB")]
    TooLarge,
    #[error("the file is empty")]
    Empty,
    #[error("the attachment uses an unsupported cipher")]
    UnsupportedCipher,
    #[error("the attachment's key or IV is malformed")]
    MalformedKey,
    #[error("the attachment failed its integrity check")]
    Integrity,
    #[error("the attachment could not be decrypted")]
    Decrypt,
    #[error("no secure randomness is available")]
    Random,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub ciphertext: Vec<u8>,
    pub key_b64: String,
    pub iv_b64: String,
    pub ciphertext_sha256_b64: String,
    pub plaintext_sha256_b64: String,
}

pub fn sha256_b64(bytes: &[u8]) -> String {
    BASE64.encode(digest(&SHA256, bytes).as_ref())
}

pub fn seal(plaintext: &[u8]) -> Result<Sealed, AttachmentError> {
    if plaintext.is_empty() {
        return Err(AttachmentError::Empty);
    }
    if u64::try_from(plaintext.len())
        .ok()
        .is_none_or(|len| len > MAX_UPLOAD_BYTES)
    {
        return Err(AttachmentError::TooLarge);
    }
    let random = SystemRandom::new();
    let mut key = [0u8; 32];
    let mut iv = [0u8; IV_BYTES];
    random.fill(&mut key).map_err(|_| AttachmentError::Random)?;
    random.fill(&mut iv).map_err(|_| AttachmentError::Random)?;

    let sealing = LessSafeKey::new(
        UnboundKey::new(&aead::AES_256_GCM, &key).map_err(|_| AttachmentError::MalformedKey)?,
    );
    let mut ciphertext = plaintext.to_vec();
    sealing
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(iv),
            Aad::empty(),
            &mut ciphertext,
        )
        .map_err(|_| AttachmentError::Decrypt)?;

    Ok(Sealed {
        ciphertext_sha256_b64: sha256_b64(&ciphertext),
        plaintext_sha256_b64: sha256_b64(plaintext),
        key_b64: BASE64.encode(key),
        iv_b64: BASE64.encode(iv),
        ciphertext,
    })
}

pub fn open(
    ciphertext: &[u8],
    cipher: &str,
    key_b64: &str,
    iv_b64: &str,
    hashes: &[String],
) -> Result<Vec<u8>, AttachmentError> {
    let algorithm = match cipher {
        AES_256_GCM => &aead::AES_256_GCM,
        AES_128_GCM => &aead::AES_128_GCM,
        _ => return Err(AttachmentError::UnsupportedCipher),
    };
    if !hashes.is_empty() {
        let actual = sha256_b64(ciphertext);
        if !hashes.contains(&actual) {
            return Err(AttachmentError::Integrity);
        }
    }
    let key = BASE64
        .decode(key_b64.trim())
        .map_err(|_| AttachmentError::MalformedKey)?;
    let iv = BASE64
        .decode(iv_b64.trim())
        .map_err(|_| AttachmentError::MalformedKey)?;
    let nonce_bytes: [u8; IV_BYTES] = iv.try_into().map_err(|_| AttachmentError::MalformedKey)?;
    let unbound = UnboundKey::new(algorithm, &key).map_err(|_| AttachmentError::MalformedKey)?;
    let opening = LessSafeKey::new(unbound);
    let mut buf = ciphertext.to_vec();
    let plaintext = opening
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::empty(),
            &mut buf,
        )
        .map_err(|_| AttachmentError::Decrypt)?;
    Ok(plaintext.to_vec())
}

pub fn filter_slot_headers(headers: &[WaddleUploadHeader]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|h| {
            SLOT_HEADERS
                .iter()
                .any(|allowed| h.name.eq_ignore_ascii_case(allowed))
        })
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect()
}

pub async fn upload_to_slot(
    client: &reqwest::Client,
    put_url: &str,
    headers: &[WaddleUploadHeader],
    bytes: Vec<u8>,
    content_type: Option<&str>,
) -> Result<(), HttpError> {
    let url = Url::parse(put_url).map_err(|_| crate::core::http::UrlError::InvalidUrl)?;
    validate_transfer_url(&url)?;
    let mut req = client.put(url);
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    for (name, val) in filter_slot_headers(headers) {
        req = req.header(name, val);
    }
    let resp = req
        .body(bytes)
        .send()
        .await
        .map_err(|_| HttpError::Transport)?;
    if !resp.status().is_success() {
        return Err(HttpError::Status(resp.status().as_u16()));
    }
    Ok(())
}

pub async fn download_attachment(
    client: &reqwest::Client,
    attachment: &Attachment,
) -> Result<Vec<u8>, String> {
    let raw_url = attachment
        .encryption
        .as_ref()
        .and_then(|enc| enc.sources.first())
        .map(String::as_str)
        .unwrap_or(&attachment.url);
    let url = Url::parse(raw_url).map_err(|_| "invalid attachment URL".to_string())?;
    let bytes = fetch_bytes_limited(client, &url, MAX_DOWNLOAD_BYTES)
        .await
        .map_err(|err| err.to_string())?;
    if let Some(enc) = &attachment.encryption {
        open(
            &bytes,
            &enc.cipher,
            &enc.key_b64,
            &enc.iv_b64,
            &enc.sha256_b64,
        )
        .map_err(|err| err.to_string())
    } else {
        Ok(bytes)
    }
}

// ── Hardened Image & Animated GIF Decoding ───────────────────────────────────

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ImageDecodeError {
    #[error("unsupported image format")]
    UnsupportedFormat,
    #[error("image dimensions exceed 25 megapixel limit")]
    TooManyPixels,
    #[error("image could not be decoded")]
    Decode,
}

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<image::RgbaImage>,
    pub delays_ms: Vec<u32>,
}

/// Decode only `png`, `jpeg`, `gif`, and `webp`, inspecting dimensions **before**
/// allocating pixel buffers and bounding animated GIF memory.
pub fn decode_image_safe(bytes: &[u8]) -> Result<DecodedImage, ImageDecodeError> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| ImageDecodeError::UnsupportedFormat)?;
    let format = reader.format().ok_or(ImageDecodeError::UnsupportedFormat)?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
    ) {
        return Err(ImageDecodeError::UnsupportedFormat);
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_GIF_DECODED_BYTES as u64);
    reader.limits(limits.clone());

    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| ImageDecodeError::Decode)?;
    let pixels = u64::from(w).saturating_mul(u64::from(h));
    if pixels == 0 || pixels > MAX_IMAGE_PIXELS {
        return Err(ImageDecodeError::TooManyPixels);
    }

    if format == ImageFormat::Gif {
        if let Ok(decoder) = GifDecoder::new(Cursor::new(bytes)) {
            let mut frames = Vec::new();
            let mut delays_ms = Vec::new();
            let mut total_bytes = 0usize;
            for frame_res in decoder.into_frames() {
                if frames.len() >= MAX_GIF_FRAMES {
                    break;
                }
                let Ok(frame) = frame_res else { break };
                let (num, den) = frame.delay().numer_denom_ms();
                let delay = num.checked_div(den).unwrap_or(100).max(20);
                let rgba = frame.into_buffer();
                let byte_len = rgba.as_raw().len();
                if total_bytes.saturating_add(byte_len) > MAX_GIF_DECODED_BYTES {
                    break;
                }
                total_bytes += byte_len;
                frames.push(rgba);
                delays_ms.push(delay);
            }
            if !frames.is_empty() {
                return Ok(DecodedImage {
                    width: w,
                    height: h,
                    frames,
                    delays_ms,
                });
            }
        }
    }

    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| ImageDecodeError::UnsupportedFormat)?;
    reader.limits(limits);
    let dyn_img = reader.decode().map_err(|_| ImageDecodeError::Decode)?;
    let rgba = dyn_img.to_rgba8();
    Ok(DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        frames: vec![rgba],
        delays_ms: vec![0],
    })
}

/// Bounded per-account decoded image cache + decode concurrency semaphore(2).
#[derive(Debug)]
pub struct ImageCache {
    decode_permits: Arc<Semaphore>,
    max_entries: usize,
    order: VecDeque<String>,
    entries: HashMap<String, Arc<DecodedImage>>,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self {
            decode_permits: Arc::new(Semaphore::new(2)),
            max_entries: 96,
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }
}

impl ImageCache {
    pub fn get(&self, key: &str) -> Option<Arc<DecodedImage>> {
        self.entries.get(key).cloned()
    }

    pub fn insert(&mut self, key: String, img: Arc<DecodedImage>) {
        if !self.entries.contains_key(&key) {
            if self.order.len() >= self.max_entries {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                }
            }
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, img);
    }

    pub fn permits(&self) -> Arc<Semaphore> {
        Arc::clone(&self.decode_permits)
    }
}

// ── GIPHY Proxy & Per-Account Media Index ────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GifResult {
    pub id: String,
    pub title: String,
    pub preview_url: Url,
    pub send_url: Url,
}

#[derive(Deserialize)]
struct SessionOriginResponse {
    #[serde(default)]
    gif_proxy_origin: Option<String>,
}

#[derive(Deserialize)]
struct GiphyProxyResponse {
    #[serde(default)]
    data: Vec<GiphyItem>,
}

#[derive(Deserialize)]
struct GiphyItem {
    id: String,
    #[serde(default)]
    title: String,
    images: GiphyImages,
}

#[derive(Deserialize)]
struct GiphyImages {
    original: GiphyImageVariant,
    #[serde(default)]
    fixed_width_small: Option<GiphyImageVariant>,
}

#[derive(Deserialize)]
struct GiphyImageVariant {
    url: String,
}

/// Discover `gif_proxy_origin` from `/api/auth/session` using `Authorization: Bearer`.
pub async fn fetch_gif_proxy_origin(
    client: &reqwest::Client,
    account_server: &ServerUrl,
    session_token: &str,
) -> ServerUrl {
    let endpoint = account_server.endpoint("/api/auth/session");
    let resp = client.get(endpoint).bearer_auth(session_token).send().await;
    if let Ok(resp) = resp {
        if resp.status().is_success() {
            if let Ok(parsed) = resp.json::<SessionOriginResponse>().await {
                if let Some(origin) = parsed.gif_proxy_origin {
                    if let Ok(server) = ServerUrl::parse(&origin) {
                        return server;
                    }
                }
            }
        }
    }
    account_server.clone()
}

pub async fn search_gifs(
    client: &reqwest::Client,
    proxy_origin: &ServerUrl,
    session_token: &str,
    query: &str,
) -> Result<Vec<GifResult>, String> {
    let mut url = proxy_origin.endpoint("/api/giphy");
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("limit", "24");
        let trimmed = query.trim();
        if trimmed.is_empty() {
            pairs.append_pair("endpoint", "trending");
        } else {
            pairs.append_pair("endpoint", "search");
            pairs.append_pair("q", trimmed);
        }
    }
    let resp = client
        .get(url)
        .bearer_auth(session_token)
        .send()
        .await
        .map_err(|_| "GIF search failed".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("GIF proxy HTTP {}", resp.status().as_u16()));
    }
    let body: GiphyProxyResponse = resp
        .json()
        .await
        .map_err(|_| "invalid GIF proxy payload".to_string())?;
    Ok(body
        .data
        .into_iter()
        .filter_map(|item| {
            let send_url = Url::parse(&item.images.original.url).ok()?;
            validate_transfer_url(&send_url).ok()?;
            let preview_url = item
                .images
                .fixed_width_small
                .as_ref()
                .and_then(|v| Url::parse(&v.url).ok())
                .filter(|u| validate_transfer_url(u).is_ok())
                .unwrap_or_else(|| send_url.clone());
            Some(GifResult {
                id: item.id,
                title: item.title,
                preview_url,
                send_url,
            })
        })
        .collect())
}

#[derive(Clone)]
pub struct MessageMediaMeta {
    pub link_previews: Vec<WaddleLinkPreview>,
    pub is_sticker: bool,
    pub sticker_pack: Option<WaddleStickerRef>,
    pub sender_bare_jid: Option<String>,
}

/// Per-account bounded index of link previews and XEP-0449 sticker metadata
/// keyed by `(conversation_key, message_ref_id)`.
#[derive(Default)]
pub struct MediaIndex {
    order: VecDeque<(String, String)>,
    entries: HashMap<(String, String), MessageMediaMeta>,
}

impl MediaIndex {
    const MAX_ENTRIES: usize = 4096;

    pub fn insert(&mut self, conversation_key: &str, message_id: &str, meta: MessageMediaMeta) {
        let key = (conversation_key.to_owned(), message_id.to_owned());
        if !self.entries.contains_key(&key) {
            if self.order.len() >= Self::MAX_ENTRIES {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                }
            }
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, meta);
    }

    pub fn get(&self, conversation_key: &str, message_id: &str) -> Option<&MessageMediaMeta> {
        self.entries
            .get(&(conversation_key.to_owned(), message_id.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        decode_image_safe, open, seal, AttachmentError, ImageDecodeError, MediaIndex,
        MessageMediaMeta, AES_256_GCM,
    };
    use image::{ImageFormat, RgbaImage};
    use std::io::Cursor;

    #[test]
    fn xep0448_seal_and_open_round_trip_and_check_integrity() {
        let sealed = seal(b"hello encrypted world").unwrap();
        let plain = open(
            &sealed.ciphertext,
            AES_256_GCM,
            &sealed.key_b64,
            &sealed.iv_b64,
            std::slice::from_ref(&sealed.ciphertext_sha256_b64),
        )
        .unwrap();
        assert_eq!(plain, b"hello encrypted world");

        assert_eq!(
            open(
                &sealed.ciphertext,
                AES_256_GCM,
                &sealed.key_b64,
                &sealed.iv_b64,
                &["wrong-hash".into()],
            ),
            Err(AttachmentError::Integrity)
        );
    }

    #[test]
    fn image_decoder_rejects_svg_and_decodes_png() {
        assert_eq!(
            decode_image_safe(b"<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap_err(),
            ImageDecodeError::UnsupportedFormat
        );

        let img = RgbaImage::new(4, 4);
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();
        let decoded = decode_image_safe(&png_bytes).unwrap();
        assert_eq!((decoded.width, decoded.height), (4, 4));
    }

    #[test]
    fn media_index_is_bounded_and_scoped() {
        let mut idx = MediaIndex::default();
        idx.insert(
            "conv-a",
            "id1",
            MessageMediaMeta {
                link_previews: vec![],
                is_sticker: true,
                sticker_pack: None,
                sender_bare_jid: None,
            },
        );
        assert!(idx.get("conv-a", "id1").unwrap().is_sticker);
        assert!(idx.get("conv-b", "id1").is_none());
    }
}
