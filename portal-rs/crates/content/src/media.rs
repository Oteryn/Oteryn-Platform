//! Private editorial images. Multipart callers send the browser CSRF token in
//! X-CSRF-Token. Untrusted names and MIME headers never select stored paths.
use axum::{
    Extension, Form, Router,
    body::{Body, Bytes},
    extract::{
        DefaultBodyLimit, FromRequest, Path, Query, Request, State, rejection::FormRejection,
    },
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use axum_extra::extract::Multipart;
use fluent_bundle::{FluentBundle, FluentResource};
use futures_util::StreamExt;
use image::{GenericImageView, ImageFormat, ImageReader};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{CheckContext, MutationAuthorization, MutationCheck, Permission},
    web::{EDITORIAL_MEDIA_UPLOAD_QUOTA, MediaUploadPreflight, UploadBodyAccess},
};
use oteryn_web::ratelimit::{PublicGameData, RateLimit};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::{io::Cursor, time::Duration};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const UPLOAD_BODY_LIMIT: usize = MAX_BYTES + 16384;
const SHORT_UPLOAD_TIMEOUT: Duration = Duration::from_secs(3);
const HEADER_UPLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const STAFF_FORM_UPLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DECODE_BYTES: usize = 160_000_000;
const JPEG_MAX_COMPONENTS: u8 = 4;
pub(crate) const THUMBNAIL_EDGE: u32 = 320;
const REFERENCE_PREVIEW: i64 = 5;
static DECODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
fn unavailable(_: impl std::fmt::Display) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}
fn invalid(_: impl std::fmt::Display) -> StatusCode {
    StatusCode::UNPROCESSABLE_ENTITY
}
/// Normalized image and optional same-format thumbnail for downstream consumers.
#[derive(Debug)]
pub struct ProcessedImage {
    pub content: Vec<u8>,
    pub thumbnail: Option<Vec<u8>>,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
}
/// Decode only verified containers with bounded dimensions and allocation.
/// Decode only verified containers with bounded dimensions and allocation.
pub fn process(name: &str, bytes: &[u8]) -> Result<ProcessedImage, StatusCode> {
    let (format, mime) = file_format(name)?;
    process_image(format, mime, bytes)
}

fn process_image(
    format: ImageFormat,
    mime: &'static str,
    bytes: &[u8],
) -> Result<ProcessedImage, StatusCode> {
    let bad = StatusCode::UNPROCESSABLE_ENTITY;
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err(bad);
    }
    if image::guess_format(bytes).map_err(invalid)? != format {
        return Err(bad);
    }
    let boundary = match format {
        ImageFormat::Jpeg => verify_jpeg_structure(bytes).is_some(),
        ImageFormat::Png => verify_png_end(bytes).is_some(),
        ImageFormat::WebP => verify_webp_chunks(bytes).is_some(),
        _ => false,
    };
    if !boundary {
        return Err(bad);
    }
    let (width, height) = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(invalid)?;
    if width == 0
        || height == 0
        || width > 6000
        || height > 6000
        || u64::from(width) * u64::from(height) > 20_000_000
    {
        return Err(bad);
    }
    let (decoded, preview) = if format == ImageFormat::Jpeg {
        decode_jpeg(bytes, width, height)?
    } else {
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(6000);
        limits.max_image_height = Some(6000);
        limits.max_alloc = Some(MAX_DECODE_BYTES as u64);
        reader.limits(limits);
        (reader.decode().map_err(invalid)?, None)
    };
    if decoded.dimensions() != (width, height) {
        return Err(bad);
    }
    let encode = |image: &image::DynamicImage| -> Result<Vec<u8>, StatusCode> {
        let mut output = Cursor::new(Vec::new());
        if format == ImageFormat::Jpeg {
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 88)
                .encode_image(image)
                .map_err(invalid)?;
        } else {
            image.write_to(&mut output, format).map_err(invalid)?;
        }
        let bytes = output.into_inner();
        if bytes.len() > MAX_BYTES {
            return Err(bad);
        }
        Ok(bytes)
    };
    let content = encode(&decoded)?;
    let thumbnail = if width.max(height) > THUMBNAIL_EDGE {
        let thumb = if let Some(preview) = preview {
            let scale = f64::from(THUMBNAIL_EDGE) / f64::from(width.max(height));
            let edge = |length| ((f64::from(length) * scale).round() as u32).max(1);
            preview.thumbnail_exact(edge(width), edge(height))
        } else {
            decoded.thumbnail(THUMBNAIL_EDGE, THUMBNAIL_EDGE)
        };
        Some(encode(&thumb)?)
    } else {
        None
    };
    Ok(ProcessedImage {
        content,
        thumbnail,
        mime,
        width,
        height,
    })
}
/// Validate every chunk, including ancillary chunks the decoder can ignore.
fn verify_png_end(bytes: &[u8]) -> Option<()> {
    let mut rest = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    loop {
        let (length, chunks) = rest.split_first_chunk::<4>()?;
        let crc_offset = usize::try_from(u32::from_be_bytes(*length))
            .ok()?
            .checked_add(4)?;
        let (chunk, checksum) = chunks.split_at_checked(crc_offset)?;
        let (checksum, next) = checksum.split_first_chunk::<4>()?;
        if crc32fast::hash(chunk) != u32::from_be_bytes(*checksum) {
            return None;
        }
        if matches!(chunk.get(..4)?, b"acTL" | b"fcTL" | b"fdAT") {
            return None;
        }
        if chunk.starts_with(b"IEND") {
            return (chunk.len() == 4 && next.is_empty()).then_some(());
        }
        rest = next;
    }
}

fn verify_webp_chunks(bytes: &[u8]) -> Option<()> {
    let riff = bytes.strip_prefix(b"RIFF")?;
    let (size, data) = riff.split_first_chunk::<4>()?;
    if u64::from(u32::from_le_bytes(*size)) != data.len() as u64 {
        return None;
    }
    let mut rest = data.strip_prefix(b"WEBP")?;
    while !rest.is_empty() {
        let (kind, body) = rest.split_first_chunk::<4>()?;
        let (size, data) = body.split_first_chunk::<4>()?;
        let length = usize::try_from(u32::from_le_bytes(*size)).ok()?;
        let (payload, next) = data.split_at_checked(length)?;
        rest = next;
        if !length.is_multiple_of(2) {
            rest = rest.strip_prefix(&[0])?;
        }
        if matches!(kind, b"ANIM" | b"ANMF") || (kind == b"VP8X" && payload.first()? & 0x02 != 0) {
            return None;
        }
    }
    Some(())
}

/// Require the first parsed EOI to terminate the upload and every frame
/// component to have initial scan data before that marker.
fn verify_jpeg_structure(bytes: &[u8]) -> Option<()> {
    use oxiarc_jpeg::Marker;

    let mut rest = bytes.strip_prefix(b"\xff\xd8")?;
    let mut in_scan = false;
    let mut frame: Option<(&[u8], bool)> = None;
    let mut initial_components = 0u8;
    let mut approximation = [[None; 64]; JPEG_MAX_COMPONENTS as usize];
    loop {
        if in_scan {
            rest = &rest[memchr::memchr(0xff, rest)?..];
        }
        rest = rest.strip_prefix(&[0xff])?;
        let code_index = rest.iter().position(|&byte| byte != 0xff)?;
        let (&code, tail) = rest[code_index..].split_first()?;
        rest = tail;
        match Marker::from_code(code) {
            None | Some(Marker::Rst(_)) if in_scan => continue,
            Some(Marker::Eoi) => {
                let (components, _) = frame?;
                let all_components = (1 << (components.len() / 3)) - 1;
                return (rest.is_empty() && initial_components == all_components).then_some(());
            }
            None | Some(Marker::Soi | Marker::Rst(_)) => return None,
            Some(Marker::Tem) => continue,
            Some(marker) => {
                let length = usize::from(u16::from_be_bytes(rest.get(..2)?.try_into().ok()?));
                if length < 2 {
                    return None;
                }
                let payload = rest.get(2..length)?;
                match marker {
                    Marker::Sof(code) => {
                        let count = *payload.get(5)?;
                        if frame.is_some() || !(1..=JPEG_MAX_COMPONENTS).contains(&count) {
                            return None;
                        }
                        let components = payload.get(6..6 + usize::from(count) * 3)?;
                        frame = Some((components, matches!(code, 0xc2 | 0xca)));
                    }
                    Marker::Sos => {
                        let (components, progressive) = frame?;
                        let count = *payload.first()?;
                        if !(1..=JPEG_MAX_COMPONENTS).contains(&count) {
                            return None;
                        }
                        let selectors_end = 1 + usize::from(count) * 2;
                        let selectors = payload.get(1..selectors_end)?;
                        let spectral = payload
                            .get(selectors_end..selectors_end + 3)?
                            .try_into()
                            .ok()?;
                        let mut seen = 0u8;
                        for selector in selectors.as_chunks::<2>().0 {
                            let index = components
                                .as_chunks::<3>()
                                .0
                                .iter()
                                .position(|component| component[0] == selector[0])?;
                            let mask = 1 << index;
                            if seen & mask != 0 {
                                return None;
                            }
                            seen |= mask;
                            if progressive {
                                verify_progressive_scan(
                                    &mut approximation[index],
                                    spectral,
                                    count,
                                )?;
                            }
                            if !progressive || approximation[index][0].is_some() {
                                initial_components |= 1 << index;
                            }
                        }
                    }
                    _ => {}
                }
                rest = rest.get(length..)?;
                in_scan = marker == Marker::Sos;
            }
        }
    }
}

fn verify_progressive_scan(
    coefficients: &mut [Option<u8>; 64],
    [start, end, approximation]: [u8; 3],
    components: u8,
) -> Option<()> {
    let high = approximation >> 4;
    let low = approximation & 15;
    if start > end || high > 13 || low > 13 || (high != 0 && high != low + 1) {
        return None;
    }
    if (start == 0 && end != 0) || (start != 0 && (components != 1 || coefficients[0].is_none())) {
        return None;
    }
    let band = coefficients.get_mut(usize::from(start)..=usize::from(end))?;
    let previous = (high != 0).then_some(high);
    if band.iter().any(|&value| value != previous) {
        return None;
    }
    band.fill(Some(low));
    Some(())
}

fn decode_jpeg(
    bytes: &[u8],
    width: u32,
    height: u32,
) -> Result<(image::DynamicImage, Option<image::DynamicImage>), StatusCode> {
    use zune_jpeg::{
        JpegDecoder,
        zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
    };

    // Zune can synthesize entropy bits after a premature EOI even in strict
    // mode. Require a complete scan decode through EOI before using its pixels.
    // OxiArc stores full-resolution i32 coefficients even at 1/8 output
    // scale. Each of the four supported components can occupy a full frame
    // with up to 31 padding samples per axis (8 samples × a factor of 4).
    const MAX_MCU_PADDING: u64 = 8 * 4 - 1;
    let max_coefficient_bytes = (u64::from(width) + MAX_MCU_PADDING)
        * (u64::from(height) + MAX_MCU_PADDING)
        * u64::from(JPEG_MAX_COMPONENTS)
        * size_of::<i32>() as u64;
    let verification = oxiarc_jpeg::DecodeOptions {
        limits: oxiarc_jpeg::DecodeLimits {
            max_width: width,
            max_height: height,
            max_pixels: u64::from(width) * u64::from(height),
            max_input_bytes: MAX_BYTES as u64,
            max_output_bytes: MAX_DECODE_BYTES as u64,
            max_components: JPEG_MAX_COMPONENTS,
            max_coefficient_bytes,
            ..oxiarc_jpeg::DecodeLimits::strict()
        },
        // At 1/8 scale the validator still entropy-decodes every MCU.
        scale: oxiarc_jpeg::Scale::ONE_EIGHTH,
        ..oxiarc_jpeg::DecodeOptions::strict()
    };
    let mut verifier = oxiarc_jpeg::Decoder::with_options(bytes, verification);
    let scaled_pixels = verifier.decode().map_err(invalid)?;
    // The strict scan verification already produces a downsampled image.
    // Reuse it when it has enough pixels for the thumbnail at the same aspect ratio.
    let preview =
        verifier.info().and_then(|info| {
            let (w, h) = (info.scaled_width, info.scaled_height);
            if w.max(h) < THUMBNAIL_EDGE || (w, h) == (width, height) {
                return None;
            }
            match info.pixel_format() {
                oxiarc_jpeg::PixelFormat::L8 => image::GrayImage::from_raw(w, h, scaled_pixels)
                    .map(image::DynamicImage::ImageLuma8),
                oxiarc_jpeg::PixelFormat::Rgb8 => image::RgbImage::from_raw(w, h, scaled_pixels)
                    .map(image::DynamicImage::ImageRgb8),
                _ => None,
            }
        });
    drop(verifier);

    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(width as usize)
        .set_max_height(height as usize);
    let bad = StatusCode::UNPROCESSABLE_ENTITY;
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().map_err(invalid)?;
    if decoder.dimensions() != Some((width as usize, height as usize)) {
        return Err(bad);
    }
    let color = match decoder.input_colorspace().ok_or(bad)? {
        color @ (ColorSpace::Luma | ColorSpace::LumaA | ColorSpace::RGBA) => color,
        _ => ColorSpace::RGB,
    };
    decoder.set_options(decoder.options().jpeg_set_out_colorspace(color));
    let pixels = decoder.decode().map_err(invalid)?;
    let decoded = match color {
        ColorSpace::Luma => {
            image::GrayImage::from_raw(width, height, pixels).map(image::DynamicImage::ImageLuma8)
        }
        ColorSpace::LumaA => image::GrayAlphaImage::from_raw(width, height, pixels)
            .map(image::DynamicImage::ImageLumaA8),
        ColorSpace::RGBA => {
            image::RgbaImage::from_raw(width, height, pixels).map(image::DynamicImage::ImageRgba8)
        }
        _ => image::RgbImage::from_raw(width, height, pixels).map(image::DynamicImage::ImageRgb8),
    }
    .ok_or(bad)?;
    Ok((decoded, preview))
}

/// Routes must be wrapped in the staff guard before mounting.
pub fn admin_router(pool: PgPool) -> Router {
    Router::new()
        .route(
            "/admin/media",
            get(index).merge(
                axum::routing::post(upload)
                    .route_layer(axum::middleware::from_fn(complete_upload_body)),
            ),
        )
        .route("/admin/media/{id}/content", get(content))
        .route("/admin/media/{id}/thumbnail", get(thumbnail))
        .route(
            "/admin/media/{id}",
            axum::routing::delete(delete).post(update_alt),
        )
        .route("/admin/media/{id}/delete", axum::routing::post(delete))
        .with_state(pool)
        .layer(axum::middleware::from_fn(
            crate::editorial::localized_validation,
        ))
        .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT))
}
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    configured_router_from(pool, &|key| std::env::var(key).ok())
}
fn configured_router_from(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let preflight = MediaUploadPreflight::configured_from(pool.clone(), lookup)?;
    oteryn_admin::web::configured_host_boundary_from(
        oteryn_admin::web::configured_guard_from(
            admin_router(pool.clone()),
            pool,
            Permission::ManageMedia,
            lookup,
        )?
        .layer(axum::middleware::from_fn_with_state(
            Some(preflight),
            multipart_csrf,
        ))
        .layer(axum::middleware::from_fn(
            crate::editorial::localized_validation,
        ))
        .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT))
        .layer(axum::middleware::from_fn(headers)),
        lookup,
    )
}

// Multer inserts headers into a HeaderMap, losing repeated declarations. Check
// the same multipart boundaries and raw header syntax before either parser runs.
fn validate_part_headers(body: &[u8], boundary: &str) -> Result<(), StatusCode> {
    use memchr::memmem::find;
    let bad = StatusCode::UNPROCESSABLE_ENTITY;
    let delimiter = format!("--{boundary}");
    let next_delimiter = format!("\r\n{delimiter}");
    let first = find(body, delimiter.as_bytes()).ok_or(bad)?;
    let mut rest = &body[first + delimiter.len()..];
    loop {
        if rest.starts_with(b"--") {
            return Ok(());
        }
        let padding = rest
            .iter()
            .take_while(|b| matches!(b, b' ' | b'\t'))
            .count();
        let part = rest[padding..].strip_prefix(b"\r\n").ok_or(bad)?;
        let headers_end = find(part, b"\r\n\r\n").ok_or(bad)? + 4;
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let httparse::Status::Complete((_, headers)) =
            httparse::parse_headers(&part[..headers_end], &mut headers).map_err(invalid)?
        else {
            return Err(bad);
        };
        if headers
            .iter()
            .filter(|header| header.name.eq_ignore_ascii_case("content-type"))
            .nth(1)
            .is_some()
        {
            return Err(bad);
        }
        let data = &part[headers_end..];
        let next = find(data, next_delimiter.as_bytes()).ok_or(bad)?;
        rest = &data[next + next_delimiter.len()..];
    }
}

async fn read_upload_body(
    request: &mut Request,
    mut deadline: Instant,
) -> Result<Bytes, StatusCode> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let boundary = multer::parse_boundary(content_type).map_err(invalid)?;
    let closing = format!("\r\n--{boundary}--");
    let mut stream = std::mem::take(request.body_mut()).into_data_stream();
    let mut bytes = Vec::new();
    let mut search_from = 0;
    while let Some(chunk) = timeout_at(deadline, stream.next())
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
    {
        let chunk = chunk.map_err(invalid)?;
        if chunk.len() > UPLOAD_BODY_LIMIT.saturating_sub(bytes.len()) {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        bytes.extend_from_slice(&chunk);
        // A complete multipart payload still requires HTTP EOF. Give the
        // remaining HTTP framing the short deadline once the closing part arrives.
        if memchr::memmem::find(&bytes[search_from..], closing.as_bytes()).is_some() {
            deadline = deadline.min(Instant::now() + SHORT_UPLOAD_TIMEOUT);
        }
        search_from = bytes.len().saturating_sub(closing.len() - 1);
    }
    validate_part_headers(&bytes, &boundary)?;
    Ok(Bytes::from(bytes))
}

#[derive(Clone)]
struct CompleteUpload;

async fn complete_upload_body(mut request: Request, next: Next) -> Result<Response, StatusCode> {
    if request.extensions().get::<CompleteUpload>().is_none() {
        *request.body_mut() = Body::from(
            read_upload_body(&mut request, Instant::now() + HEADER_UPLOAD_TIMEOUT).await?,
        );
    }
    Ok(next.run(request).await)
}

/// Adapt native multipart form tokens to the shared synchronizer-token verifier.
async fn multipart_csrf(
    State(preflight): State<Option<MediaUploadPreflight>>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if request.method() != Method::POST
        || request.uri().path() != "/admin/media"
        || request.headers().contains_key("x-csrf-token")
    {
        return Ok(next.run(request).await);
    }
    let started = Instant::now();
    let short_deadline = started + SHORT_UPLOAD_TIMEOUT;
    let access = match preflight {
        Some(preflight) => timeout_at(short_deadline, preflight.access(request.headers()))
            .await
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)??,
        None => UploadBodyAccess::Short,
    };
    let deadline = match access {
        UploadBodyAccess::Authorized => started + STAFF_FORM_UPLOAD_TIMEOUT,
        UploadBodyAccess::MfaRequired => {
            return if accepts_html(&request) {
                Ok(oteryn_admin::web::staff_mfa_refusal(&request))
            } else {
                Err(StatusCode::FORBIDDEN)
            };
        }
        UploadBodyAccess::Short | UploadBodyAccess::Denied => short_deadline,
    };
    let bytes = read_upload_body(&mut request, deadline)
        .await
        .map_err(|status| {
            if access == UploadBodyAccess::Denied && status == StatusCode::REQUEST_TIMEOUT {
                StatusCode::FORBIDDEN
            } else {
                status
            }
        })?;
    let mut copy = Request::new(Body::from(bytes.clone()));
    copy.extensions_mut().extend(request.extensions().clone());
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    copy.headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    let mut multipart = Multipart::from_request(copy, &()).await.map_err(invalid)?;
    let mut token = None;
    while let Some(field) = multipart.next_field().await.map_err(invalid)? {
        if field.name() == Some("_csrf") {
            if token.is_some() {
                return Err(StatusCode::FORBIDDEN);
            }
            token = Some(field.text().await.map_err(invalid)?);
        }
    }
    if let Some(token) = token {
        request.headers_mut().insert(
            "x-csrf-token",
            token.parse().map_err(|_| StatusCode::FORBIDDEN)?,
        );
    }
    *request.body_mut() = Body::from(bytes);
    request.extensions_mut().insert(CompleteUpload);
    Ok(next.run(request).await)
}

#[derive(serde::Deserialize, Default)]
struct Options {
    #[serde(default)]
    page: u32,
    lang: Option<String>,
    #[serde(default)]
    q: String,
}

struct Asset {
    id: Uuid,
    alt: String,
    alt_pl: String,
    decorative_en: bool,
    decorative_pl: bool,
    name: Option<String>,
    references: Vec<Reference>,
    news_references: i64,
    other_references: i64,
    revision: String,
}

struct Reference {
    id: Uuid,
    title: String,
}

#[derive(askama::Template)]
#[template(path = "content/media.html")]
struct MediaPage {
    next: u64,
    previous: Option<u32>,
    more: bool,
    lang: &'static str,
    query: String,
    messages: FluentBundle<FluentResource>,
    csrf: String,
    upload_key: Uuid,
    items: Vec<Asset>,
    can_manage_news: bool,
}

impl MediaPage {
    fn text(&self, key: &str) -> String {
        label(&self.messages, key)
    }

    fn has_more_references(&self, asset: &Asset) -> bool {
        asset.news_references > REFERENCE_PREVIEW
    }
}

pub(crate) fn messages(lang: &str) -> Result<FluentBundle<FluentResource>, StatusCode> {
    let source = if lang == "en" {
        include_str!("../locales/en.ftl")
    } else {
        include_str!("../locales/pl.ftl")
    };
    let locale = lang.parse().map_err(unavailable)?;
    let mut bundle = FluentBundle::new(vec![locale]);
    let resource =
        FluentResource::try_new(source.to_owned()).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    bundle
        .add_resource(resource)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(bundle)
}

pub(crate) fn label(bundle: &FluentBundle<FluentResource>, key: &str) -> String {
    bundle
        .get_message(key)
        .and_then(|message| message.value())
        .map(|pattern| {
            bundle
                .format_pattern(pattern, None, &mut vec![])
                .into_owned()
        })
        .unwrap_or_default()
}

fn locale(lang: Option<&str>) -> &'static str {
    if lang == Some("en") { "en" } else { "pl" }
}

async fn index(
    State(pool): State<PgPool>,
    Extension(context): Extension<CheckContext>,
    Extension(auth): Extension<MutationAuthorization>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    Query(options): Query<Options>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    use askama::Template;
    let lang = match options.lang.as_deref() {
        Some("en") => "en",
        Some("pl") => "pl",
        _ => oteryn_ui::preferred_language(&headers),
    };
    let pagination = crate::Pagination { page: options.page };
    let query = options.q.trim();
    if query.chars().count() > 255
        || query.chars().any(char::is_control)
        || pagination.page > 100_000
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let can_manage_news = can_manage(&pool, &auth, context, Permission::ManageNews).await?;
    let rows = sqlx::query(
        "SELECT m.id, m.alt_text, m.alt_text_pl, m.decorative_en, m.decorative_pl, m.original_name, m.updated_at::text AS revision,
                (SELECT count(*) FROM news WHERE media_id=m.id) AS news_references,
                (SELECT count(*) FROM media_references WHERE media_id=m.id) AS other_references
         FROM media m
         WHERE $1='' OR strpos(lower(m.alt_text),lower($1))>0
            OR strpos(lower(m.alt_text_pl),lower($1))>0
            OR strpos(lower(m.original_name),lower($1))>0 OR m.id::text=lower($1)
         ORDER BY m.created_at DESC, m.id DESC LIMIT 101 OFFSET $2",
    )
    .bind(query)
    .bind(pagination.offset(100))
    .fetch_all(&pool)
    .await
    .map_err(unavailable)?;
    let mut items: Vec<_> = rows
        .iter()
        .take(100)
        .map(|row| Asset {
            id: row.get("id"),
            alt: row.get("alt_text"),
            alt_pl: row
                .get::<Option<String>, _>("alt_text_pl")
                .unwrap_or_default(),
            decorative_en: row.get("decorative_en"),
            decorative_pl: row.get("decorative_pl"),
            name: row.get("original_name"),
            references: Vec::new(),
            news_references: row.get("news_references"),
            other_references: row.get("other_references"),
            revision: row.get("revision"),
        })
        .collect();
    if can_manage_news {
        let ids: Vec<_> = items.iter().map(|item| item.id).collect();
        let references = sqlx::query(
            "SELECT asset.id AS media_id, post.id, post.title
             FROM unnest($1::uuid[]) AS asset(id)
             CROSS JOIN LATERAL (
                 SELECT id, CASE WHEN $2='pl' THEN coalesce(title_pl,title) ELSE title END AS title
                 FROM news WHERE media_id=asset.id ORDER BY updated_at DESC,id DESC LIMIT $3
             ) AS post",
        )
        .bind(&ids)
        .bind(lang)
        .bind(REFERENCE_PREVIEW)
        .fetch_all(&pool)
        .await
        .map_err(unavailable)?;
        let mut by_asset = std::collections::HashMap::<Uuid, Vec<Reference>>::new();
        for row in references {
            by_asset
                .entry(row.get("media_id"))
                .or_default()
                .push(Reference {
                    id: row.get("id"),
                    title: row.get("title"),
                });
        }
        for item in &mut items {
            item.references = by_asset.remove(&item.id).unwrap_or_default();
        }
    }
    let csrf = session.csrf_token().await.map_err(unavailable)?;
    let page = MediaPage {
        next: pagination.next(),
        previous: pagination.page.checked_sub(1),
        more: rows.len() > 100 && pagination.page < 100_000,
        lang,
        query: query.to_owned(),
        messages: messages(lang)?,
        csrf,
        upload_key: Uuid::now_v7(),
        items,
        can_manage_news,
    };
    Ok((
        [
            (header::CONTENT_LANGUAGE, lang),
            (header::VARY, "Accept-Language, Cookie"),
        ],
        Html(page.render().map_err(unavailable)?),
    )
        .into_response())
}

pub(crate) async fn can_manage(
    pool: &PgPool,
    auth: &MutationAuthorization,
    context: CheckContext,
    permission: Permission,
) -> Result<bool, StatusCode> {
    let mut connection = pool.acquire().await.map_err(unavailable)?;
    match auth.check(&mut connection, context, permission).await {
        Ok(()) => Ok(true),
        Err(oteryn_admin::rbac::Error::Denied) => Ok(false),
        Err(error) => Err(authorization_status(error)),
    }
}
async fn record(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    context: CheckContext,
    entry: (&str, Uuid),
    before: serde_json::Value,
    after: serde_json::Value,
) -> Result<(), StatusCode> {
    let (action, id) = entry;
    audit::append(
        tx,
        Entry {
            context: AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action,
            target: &id.to_string(),
            before,
            after,
        },
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn media_snapshot(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<serde_json::Value, StatusCode> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('mime_type', mime_type, 'width', width, 'height', height,
                                   'revision', updated_at, 'has_thumbnail', thumbnail IS NOT NULL)
         FROM media WHERE id=$1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?
    .ok_or(StatusCode::NOT_FOUND)
}

async fn upload(
    State(pool): State<PgPool>,
    Extension(context): Extension<CheckContext>,
    Extension(auth): Extension<MutationAuthorization>,
    headers: HeaderMap,
    Query(options): Query<Options>,
    mut multipart: Multipart,
) -> Result<Response, StatusCode> {
    let mut upload_key = None;
    for key in headers.get_all("idempotency-key") {
        set_upload_key(&mut upload_key, key.to_str().map_err(invalid)?)?;
    }
    let mut image = None;
    let mut alt = None;
    let mut reason = None;
    let mut lang = None;
    while let Some(field) = multipart.next_field().await.map_err(invalid)? {
        match field.name() {
            Some("image") if image.is_none() => {
                let name = field
                    .file_name()
                    .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?
                    .to_owned();
                let mime = field.content_type().map(str::to_owned);
                validate_upload_metadata(&name, mime.as_deref())?;
                let bytes = field.bytes().await.map_err(invalid)?;
                image = Some((name, bytes));
            }
            Some("_csrf") => {
                let _ = field.text().await.map_err(invalid)?;
            }
            Some("upload_key") => {
                set_upload_key(&mut upload_key, &field.text().await.map_err(invalid)?)?;
            }
            Some("lang") if lang.is_none() => {
                let value = field.text().await.map_err(invalid)?;
                if !matches!(value.as_str(), "en" | "pl") {
                    return Err(StatusCode::UNPROCESSABLE_ENTITY);
                }
                lang = Some(value);
            }
            Some("reason") if reason.is_none() => {
                reason = Some(field.text().await.map_err(invalid)?);
            }
            Some("alt_text") if alt.is_none() => {
                alt = Some(field.text().await.map_err(invalid)?);
            }
            _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        }
    }
    let lang = lang.or(options.lang);
    let alt = validated_alt(alt.as_deref().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?)?;
    let (name, bytes) = image.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let fingerprint = upload_key.map(|key| {
        let mut hash = Sha256::new();
        for value in [name.as_bytes(), alt.as_bytes(), bytes.as_ref()] {
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value);
        }
        (key, hash.finalize())
    });
    let processed = process_upload(name.clone(), bytes.to_vec()).await?;
    // Persist only after processing, with fresh transactional authorization.
    let mut tx = pool.begin().await.map_err(unavailable)?;
    oteryn_admin::rbac::authorize_mutation_with_resources(
        &mut tx,
        &[context.account],
        move |connection| {
            Box::pin(async move {
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,12))")
                    .bind(context.account.to_string())
                    .execute(connection)
                    .await?;
                Ok(())
            })
        },
        &auth,
        context,
        &[Permission::Access, Permission::ManageMedia],
    )
    .await
    .map_err(|error| match error {
        oteryn_admin::rbac::Error::Denied => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    })?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,12))")
        .bind(context.account.to_string())
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    auth.check_in(&mut tx, context, Permission::ManageMedia)
        .await
        .map_err(|e| {
            if matches!(e, oteryn_admin::rbac::Error::Denied) {
                StatusCode::FORBIDDEN
            } else {
                unavailable(e)
            }
        })?;
    let reason = crate::editorial::reason(reason.as_deref().unwrap_or_default())?;
    if let Some((key, fingerprint)) = &fingerprint
        && let Some(previous) = upload_receipt(&mut *tx, context.account, *key).await?
    {
        if previous[..] != fingerprint[..] {
            return Err(StatusCode::CONFLICT);
        }
        tx.commit().await.map_err(unavailable)?;
        return Ok(library_redirect(lang.as_deref(), None));
    }
    let (policy, limit) = EDITORIAL_MEDIA_UPLOAD_QUOTA;
    let recent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
         WHERE actor=$1 AND action='editorial_media.uploaded'
           AND created_at > now()-interval '1 minute'",
    )
    .bind(context.account)
    .fetch_one(&mut *tx)
    .await
    .map_err(unavailable)?;
    if recent >= limit {
        // Fixed minutes group denials for the inventory. Enforcement uses the
        // rolling window of successful uploads above.
        sqlx::query(
            "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count,limit_threshold,denied)
             VALUES($1,sha256(uuid_send($2)),date_trunc('minute',statement_timestamp()),$3+1,$3,true)
             ON CONFLICT(limiter_name,key_hash,window_start) DO NOTHING",
        )
        .bind(policy)
        .bind(context.account)
        .bind(limit)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO media(id,alt_text,mime_type,width,height,content,sha256,thumbnail,thumbnail_sha256,original_name) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
        .bind(id).bind(alt).bind(processed.mime).bind(processed.width as i32).bind(processed.height as i32)
        .bind(&processed.content).bind(Sha256::digest(&processed.content).to_vec()).bind(&processed.thumbnail)
        .bind(processed.thumbnail.as_ref().map(|b| Sha256::digest(b).to_vec())).bind(name).execute(&mut *tx).await.map_err(unavailable)?;
    if let Some((key, fingerprint)) = fingerprint {
        sqlx::query("INSERT INTO editorial_media_upload_receipts(account_id, upload_key, fingerprint) VALUES($1,$2,$3)")
            .bind(context.account).bind(key).bind(&fingerprint[..])
            .execute(&mut *tx).await.map_err(unavailable)?;
    }
    let mut after = media_snapshot(&mut tx, id).await?;
    after["reason"] = json!(reason);
    record(
        &mut tx,
        context,
        ("editorial_media.uploaded", id),
        json!(null),
        after,
    )
    .await?;
    crate::revalidate(
        &auth,
        &mut tx,
        context,
        &[Permission::Access, Permission::ManageMedia],
    )
    .await
    .map_err(|error| match error {
        oteryn_admin::rbac::Error::Denied => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    })?;
    tx.commit().await.map_err(unavailable)?;
    Ok(library_redirect(lang.as_deref(), None))
}
#[derive(serde::Deserialize)]
struct AltForm {
    #[serde(default)]
    reason: String,
    alt_text: String,
    #[serde(default)]
    alt_text_pl: String,
    #[serde(default)]
    decorative_en: bool,
    #[serde(default)]
    decorative_pl: bool,
    revision: String,
    lang: String,
}

async fn update_alt(
    State(pool): State<PgPool>,
    Extension(context): Extension<CheckContext>,
    Extension(auth): Extension<MutationAuthorization>,
    Path(id): Path<Uuid>,
    Form(form): Form<AltForm>,
) -> Result<Response, StatusCode> {
    let alt = validated_alt(&form.alt_text)?;
    let alt_pl = (!form.alt_text_pl.is_empty())
        .then(|| validated_alt(&form.alt_text_pl))
        .transpose()?;
    let reason = crate::editorial::reason(&form.reason)?;
    if !matches!(form.lang.as_str(), "en" | "pl") || form.revision.len() > 64 {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let permissions = [Permission::Access, Permission::ManageMedia];
    let mut tx = pool.begin().await.map_err(unavailable)?;
    oteryn_admin::rbac::authorize_mutation_with_resources(
        &mut tx,
        &[context.account],
        move |connection| {
            Box::pin(async move {
                sqlx::query("SELECT id FROM media WHERE id=$1 FOR UPDATE")
                    .bind(id)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        },
        &auth,
        context,
        &permissions,
    )
    .await
    .map_err(authorization_status)?;
    let before = media_snapshot(&mut tx, id).await?;
    let revision: String = sqlx::query_scalar("SELECT updated_at::text FROM media WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
    if revision != form.revision {
        return Err(StatusCode::CONFLICT);
    }
    sqlx::query(
        "UPDATE media SET alt_text=$2, alt_text_pl=$3, decorative_en=$4, decorative_pl=$5,
         updated_at=greatest(clock_timestamp(),updated_at+interval '1 microsecond')
         WHERE id=$1",
    )
    .bind(id)
    .bind(alt)
    .bind(alt_pl)
    .bind(form.decorative_en)
    .bind(form.decorative_pl)
    .execute(&mut *tx)
    .await
    .map_err(unavailable)?;
    let mut after = media_snapshot(&mut tx, id).await?;
    after["reason"] = json!(reason);
    record(
        &mut tx,
        context,
        ("editorial_media.alt_updated", id),
        before,
        after,
    )
    .await?;
    crate::revalidate(&auth, &mut tx, context, &permissions)
        .await
        .map_err(authorization_status)?;
    tx.commit().await.map_err(unavailable)?;
    Ok(library_redirect(Some(&form.lang), Some(id)))
}

fn validated_alt(alt: &str) -> Result<&str, StatusCode> {
    if alt.trim().is_empty() || alt.chars().count() > 500 || alt.contains('\0') {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    Ok(alt.trim())
}

fn library_redirect(lang: Option<&str>, asset: Option<Uuid>) -> Response {
    let target = match lang {
        Some("en") => "/admin/media?lang=en",
        Some("pl") => "/admin/media?lang=pl",
        _ => "/admin/media",
    };
    let target = match asset {
        Some(id) => format!("/admin/media?lang={}&q={id}", locale(lang)),
        None => target.to_owned(),
    };
    (StatusCode::FOUND, [(header::LOCATION, target)]).into_response()
}

fn validate_upload_metadata(name: &str, mime: Option<&str>) -> Result<(), StatusCode> {
    let error = StatusCode::UNPROCESSABLE_ENTITY;
    if name.chars().count() > 255
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(error);
    }
    let (stem, extension) = name.rsplit_once('.').ok_or(error)?;
    let expected = match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => return Err(error),
    };
    if stem.trim().is_empty()
        || mime.is_some_and(|mime| mime != "application/octet-stream" && mime != expected)
    {
        return Err(error);
    }
    Ok(())
}
/// Run the shared image pipeline outside the async runtime with bounded concurrency.
pub async fn process_upload(name: String, bytes: Vec<u8>) -> Result<ProcessedImage, StatusCode> {
    let permit = DECODERS
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        process(&name, &bytes)
    })
    .await
    .map_err(unavailable)?
}
async fn content(
    State(pool): State<PgPool>,
    Extension(_): Extension<CheckContext>,
    Path(id): Path<Uuid>,
) -> Result<Response, StatusCode> {
    read(&pool, id, false, false).await
}
async fn thumbnail(
    State(pool): State<PgPool>,
    Extension(_): Extension<CheckContext>,
    Path(id): Path<Uuid>,
) -> Result<Response, StatusCode> {
    read(&pool, id, true, false).await
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Variant {
    Full,
    Thumbnail,
}

#[derive(serde::Deserialize)]
pub(crate) struct ImageQuery {
    size: Option<Variant>,
}

pub(crate) async fn published_content(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    _: RateLimit<PublicGameData>,
    Query(query): Query<ImageQuery>,
) -> Result<Response, StatusCode> {
    read(&pool, id, !matches!(query.size, Some(Variant::Full)), true).await
}
async fn read(
    pool: &PgPool,
    id: Uuid,
    thumbnail: bool,
    published_only: bool,
) -> Result<Response, StatusCode> {
    let row = sqlx::query(
        "SELECT mime_type,
                CASE WHEN $3 AND thumbnail IS NOT NULL THEN thumbnail ELSE content END AS bytes,
                CASE WHEN $3 AND thumbnail IS NOT NULL THEN thumbnail_sha256 ELSE sha256 END AS hash
         FROM media
         WHERE id=$1 AND (NOT $2 OR EXISTS (
             SELECT 1 FROM news WHERE media_id=$1 AND published_at<=now()
               AND (expires_at IS NULL OR now() < expires_at)
         ))",
    )
    .bind(id)
    .bind(published_only)
    .bind(thumbnail)
    .fetch_optional(pool)
    .await
    .map_err(unavailable)?
    .ok_or(StatusCode::NOT_FOUND)?;
    let bytes: Vec<u8> = row.try_get("bytes").map_err(unavailable)?;
    let hash: Vec<u8> = row.try_get("hash").map_err(unavailable)?;
    if Sha256::digest(&bytes).to_vec() != hash {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok((
        [
            (header::CONTENT_TYPE, row.get::<String, _>("mime_type")),
            (header::CACHE_CONTROL, "private, no-store".into()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            (header::CONTENT_DISPOSITION, "inline".into()),
        ],
        bytes,
    )
        .into_response())
}
#[derive(Default, serde::Deserialize)]
struct DeleteForm {
    #[serde(default)]
    reason: String,
    replacement_id: Option<Uuid>,
    lang: Option<String>,
}

async fn delete(
    State(pool): State<PgPool>,
    Extension(context): Extension<CheckContext>,
    Extension(auth): Extension<MutationAuthorization>,
    Path(id): Path<Uuid>,
    (method, Query(options)): (Method, Query<Options>),
    form: Result<Form<DeleteForm>, FormRejection>,
) -> Result<Response, StatusCode> {
    let form = match form {
        Ok(Form(form)) => form,
        Err(FormRejection::InvalidFormContentType(_)) if method == Method::DELETE => {
            DeleteForm::default()
        }
        Err(error) => return Err(error.into_response().status()),
    };
    let replacement = form.replacement_id;
    if replacement == Some(id)
        || form
            .lang
            .as_deref()
            .is_some_and(|lang| !matches!(lang, "pl" | "en"))
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let mut permissions = vec![Permission::Access, Permission::ManageMedia];
    if replacement.is_some() {
        permissions.push(Permission::ManageNews);
    }
    let mut tx = pool.begin().await.map_err(unavailable)?;
    oteryn_admin::rbac::authorize_mutation_with_resources(
        &mut tx,
        &[context.account],
        move |connection| {
            Box::pin(async move {
                // News writes take the asset lock before the post lock.
                sqlx::query("SELECT id FROM media WHERE id=$1 OR id=$2 ORDER BY id FOR UPDATE")
                    .bind(id)
                    .bind(replacement)
                    .execute(&mut *connection)
                    .await?;
                sqlx::query("SELECT id FROM news WHERE media_id=$1 ORDER BY id FOR UPDATE")
                    .bind(id)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        },
        &auth,
        context,
        &permissions,
    )
    .await
    .map_err(authorization_status)?;
    let reason = crate::editorial::reason(&form.reason)?;
    let before = media_snapshot(&mut tx, id).await?;
    verify_asset(&mut tx, id).await?;
    if let Some(replacement) = replacement {
        verify_asset(&mut tx, replacement).await.map_err(|status| {
            if status == StatusCode::NOT_FOUND {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                status
            }
        })?;
        replace_in_news(&mut tx, context, id, replacement, reason).await?;
    }
    let result = sqlx::query("DELETE FROM media WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            if e.as_database_error().is_some_and(|e| {
                e.is_foreign_key_violation() || e.code().as_deref() == Some("23001")
            }) {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                unavailable(e)
            }
        })?;
    if result.rows_affected() != 1 {
        return Err(StatusCode::NOT_FOUND);
    }
    record(
        &mut tx,
        context,
        ("editorial_media.deleted", id),
        before,
        json!({"reason":reason,"replacement_id":replacement}),
    )
    .await?;
    crate::revalidate(&auth, &mut tx, context, &permissions)
        .await
        .map_err(authorization_status)?;
    tx.commit().await.map_err(unavailable)?;
    let mut response = library_redirect(form.lang.as_deref().or(options.lang.as_deref()), None);
    if method == Method::DELETE {
        *response.status_mut() = StatusCode::SEE_OTHER;
    }
    Ok(response)
}

pub(crate) async fn verify_asset(
    connection: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<(), StatusCode> {
    let row =
        sqlx::query("SELECT content,sha256,thumbnail,thumbnail_sha256 FROM media WHERE id=$1")
            .bind(id)
            .fetch_optional(connection)
            .await
            .map_err(unavailable)?
            .ok_or(StatusCode::NOT_FOUND)?;
    let content: Vec<u8> = row.get("content");
    let hash: Vec<u8> = row.get("sha256");
    let thumbnail: Option<Vec<u8>> = row.get("thumbnail");
    let thumbnail_hash: Option<Vec<u8>> = row.get("thumbnail_sha256");
    if Sha256::digest(&content).to_vec() != hash
        || thumbnail
            .as_ref()
            .map(|bytes| Sha256::digest(bytes).to_vec())
            != thumbnail_hash
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(())
}

pub(crate) fn authorization_status(error: oteryn_admin::rbac::Error) -> StatusCode {
    match error {
        oteryn_admin::rbac::Error::Denied => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn replace_in_news(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    context: CheckContext,
    old: Uuid,
    replacement: Uuid,
    reason: &str,
) -> Result<(), StatusCode> {
    // Match the news editor's full-row snapshot using the post-update values.
    let changed = sqlx::query(
        "WITH revisions AS MATERIALIZED (
             SELECT id, greatest(clock_timestamp(),updated_at+interval '1 microsecond') AS stamp
             FROM news WHERE media_id=$1
         ), changed AS (
             UPDATE news SET media_id=$2, updated_at=revisions.stamp,
                 translation_source_updated_at=CASE WHEN translation_source_updated_at>=updated_at
                     THEN revisions.stamp ELSE translation_source_updated_at END
             FROM revisions WHERE news.id=revisions.id
             RETURNING news.id, to_jsonb(news) AS snapshot
         ), snapshots AS (
             INSERT INTO editorial_revisions (kind, object_key, locale, actor, snapshot)
             SELECT 'news', id::text, '', $3, snapshot FROM changed
             RETURNING object_key
         )
         INSERT INTO audit_log (actor, action, target, before, after, request_id)
         SELECT $3, 'cms.news_media_replaced', object_key,
             jsonb_build_object('media_id', $1::uuid), jsonb_build_object('media_id', $2::uuid, 'reason', $4::text), uuidv7()
         FROM snapshots",
    )
    .bind(old)
    .bind(replacement)
    .bind(context.account)
    .bind(reason)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    if changed.rows_affected() == 0 {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    Ok(())
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod media_tests;

#[derive(askama::Template)]
#[template(path = "content/media-upload-error.html")]
struct UploadErrorPage {
    lang: &'static str,
    title: String,
    message: String,
    back: String,
}

fn accepts_html(request: &Request) -> bool {
    request
        .headers()
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"))
}

async fn headers(request: Request, next: Next) -> Response {
    let native_form = request.method() == Method::POST
        && request.uri().path() == "/admin/media"
        && !request.headers().contains_key("x-csrf-token")
        && accepts_html(&request);
    let lang = Query::<Options>::try_from_uri(request.uri())
        .ok()
        .and_then(|Query(options)| options.lang)
        .map_or_else(
            || oteryn_ui::preferred_language(request.headers()),
            |lang| locale(Some(&lang)),
        );
    let mut response = next.run(request).await;
    let error_keys = match response.status() {
        StatusCode::REQUEST_TIMEOUT => {
            Some(("media-upload-timeout", "media-upload-timeout-description"))
        }
        StatusCode::CONFLICT => {
            Some(("media-upload-conflict", "media-upload-conflict-description"))
        }
        _ => None,
    };
    if native_form
        && let Some((title, message)) = error_keys
        && let Ok(messages) = messages(lang)
    {
        let localized = oteryn_web::render(&UploadErrorPage {
            lang,
            title: label(&messages, title),
            message: label(&messages, message),
            back: label(&messages, "media-upload-back"),
        });
        if localized.status().is_success() {
            response.headers_mut().remove(header::CONTENT_LENGTH);
            response.headers_mut().extend(localized.headers().clone());
            response.headers_mut().insert(
                header::CONTENT_LANGUAGE,
                axum::http::HeaderValue::from_static(lang),
            );
            *response.body_mut() = localized.into_body();
        }
    }
    for (name, value) in [
        ("cache-control", "private, no-store"),
        ("x-content-type-options", "nosniff"),
        (
            "content-security-policy",
            "default-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'; form-action 'self'",
        ),
        ("referrer-policy", "same-origin"),
        ("strict-transport-security", "max-age=31536000"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
    ] {
        response
            .headers_mut()
            .insert(name, axum::http::HeaderValue::from_static(value));
    }
    response
}

fn set_upload_key(key: &mut Option<Uuid>, value: &str) -> Result<(), StatusCode> {
    let parsed = Uuid::parse_str(value).map_err(invalid)?;
    if parsed.is_nil() || key.is_some() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    *key = Some(parsed);
    Ok(())
}

async fn upload_receipt<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    actor: Uuid,
    key: Uuid,
) -> Result<Option<Vec<u8>>, StatusCode> {
    sqlx::query_scalar(
        "SELECT fingerprint FROM editorial_media_upload_receipts WHERE account_id=$1 AND upload_key=$2",
    )
    .bind(actor)
    .bind(key)
    .fetch_optional(executor)
    .await
    .map_err(unavailable)
}

fn file_format(name: &str) -> Result<(ImageFormat, &'static str), StatusCode> {
    let extension = name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "jpg" | "jpeg" => Ok((ImageFormat::Jpeg, "image/jpeg")),
        "png" => Ok((ImageFormat::Png, "image/png")),
        "webp" => Ok((ImageFormat::WebP, "image/webp")),
        _ => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}
